//! Capture-free CTE names for SQLite's mutually visible sibling bodies.

use alloc::{borrow::Cow, collections::BTreeSet};
use core::ops::ControlFlow;

use sql_traits::{
    structs::{ColumnScope, QueryOutput},
    utils::walk::{walk, walk_mut},
};
use sqlparser::ast::{
    Cte, CteAsMaterialized, Ident, ObjectName, ObjectNamePart, Query, SelectItem, SetExpr,
    Statement, TableAlias, TableAliasColumnDef, TableFactor, Visitor, VisitorMut,
    WildcardAdditionalOptions, With, helpers::attached_token::AttachedToken,
};

use crate::impls::{
    object_name::last_ident,
    query_builder::{make_query, make_simple_select, plain_table_with_joins},
    relation_scope::{RelationScopes, scope_visit_hooks},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Completes each CTE's column list with its source output names, so a
/// partial column list, which SQLite refuses, names every output as
/// PostgreSQL does.
pub(super) fn pin_output_names<DB: sql_traits::traits::DatabaseLike>(
    with: &mut With,
    source: &With,
    scope: &ColumnScope<'_, '_, DB>,
) {
    for (cte, written) in with.cte_tables.iter_mut().zip(&source.cte_tables) {
        let Some(outputs) = scope.scope_for_query(&written.query) else { continue };
        let declared = cte.alias.columns.len();
        let mut names: Vec<Ident> =
            cte.alias.columns.iter().map(|column| column.name.clone()).collect();
        let mut known = true;
        for output in outputs.outputs().skip(declared) {
            let QueryOutput::Column { name: Some((name, quoted)), .. } = output else {
                known = false;
                break;
            };
            names.push(crate::impls::object_name::written_ident(name, quoted));
        }
        let distinct = names.iter().enumerate().all(|(index, name)| {
            names[..index].iter().all(|earlier| !earlier.value.eq_ignore_ascii_case(&name.value))
        });
        if known && distinct && names.len() > declared {
            cte.alias.columns.extend(
                names.drain(declared..).map(|name| TableAliasColumnDef { name, data_type: None }),
            );
        }
    }
}

pub(super) fn preserve_bindings(query: &Query) -> Cow<'_, Query> {
    let Some(with) = &query.with else { return Cow::Borrowed(query) };
    let mut captures =
        Captures { scopes: RelationScopes::default(), aliases: vec![false; with.cte_tables.len()] };
    let _: ControlFlow<()> = walk(query, &mut captures);
    if !captures.aliases.iter().any(|&captured| captured) {
        return Cow::Borrowed(query);
    }

    let names = Names::of(query);
    let mut next = 0;
    let replacements = captures
        .aliases
        .into_iter()
        .map(|captured| captured.then(|| names.fresh(&mut next)))
        .collect();
    let mut rewritten = query.clone();
    let mut renamer = Renamer { scopes: RelationScopes::default(), replacements };
    let _: ControlFlow<()> = walk_mut(&mut rewritten, &mut renamer);
    Cow::Owned(rewritten)
}

/// A CTE name no relation or CTE inside `query` names, so a `WITH` wrapped
/// around `query` captures none of its references.
pub(crate) fn unused_cte_name(query: &Query) -> String {
    Names::of(query).fresh(&mut 0)
}

/// `query` behind a materialized CTE, the optimization fence SQLite neither
/// flattens into the query reading it nor pushes that query's conditions
/// into, so `query`'s own conditions reject a row before any condition around
/// it reads the row.
pub(super) fn fenced(query: Query) -> Query {
    let name = Ident::new(unused_cte_name(&query));
    named(name, query, Some(CteAsMaterialized::Materialized))
}

/// Every row of `query`, read through a CTE named `name`.
pub(super) fn named(name: Ident, query: Query, materialized: Option<CteAsMaterialized>) -> Query {
    let rows = make_simple_select(
        vec![SelectItem::Wildcard(WildcardAdditionalOptions::default())],
        vec![plain_table_with_joins(ObjectName::from(vec![name.clone()]))],
        None,
    );
    let with = With {
        with_token: AttachedToken::empty(),
        recursive: false,
        cte_tables: vec![Cte {
            alias: TableAlias { explicit: false, name, columns: Vec::new(), at: None },
            query: Box::new(query),
            from: None,
            materialized,
            closing_paren_token: AttachedToken::empty(),
        }],
    };
    make_query(Some(with), SetExpr::Select(Box::new(rows)))
}

struct Captures {
    scopes: RelationScopes,
    aliases: Vec<bool>,
}

impl Captures {
    fn reference(&mut self, name: &Ident, qualified: bool) {
        let source = if qualified { None } else { self.scopes.binding(name) };
        if source.is_some_and(|(depth, _)| depth > 0) {
            return;
        }
        for (index, alias) in self.scopes.root_aliases().iter().enumerate() {
            if alias.value.eq_ignore_ascii_case(&name.value) && source != Some((0, index)) {
                self.aliases[index] = true;
            }
        }
    }
}

impl Visitor for Captures {
    type Break = ();

    scope_visit_hooks!(&Statement, &Query);

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        self.scopes.enter(query);
        if let SetExpr::Table(table) = query.body.as_ref()
            && let Some(name) = &table.table_name
        {
            self.reference(name, table.schema_name.is_some());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        if let TableFactor::Table { name, args: None, .. } = factor
            && !self.scopes.is_target(name)
            && let Some(ident) = last_ident(name)
        {
            self.reference(ident, name.0.len() != 1);
        }
        ControlFlow::Continue(())
    }
}

#[derive(Default)]
struct Names(BTreeSet<String>);

impl Names {
    fn of(query: &Query) -> Self {
        let mut names = Self::default();
        let _: ControlFlow<()> = walk(query, &mut names);
        names
    }

    /// The first `__pg2sqlite_cte_{n}` from `next` on that no visited name
    /// takes, advancing `next` past it.
    fn fresh(&self, next: &mut usize) -> String {
        loop {
            let candidate = format!("__pg2sqlite_cte_{next}");
            *next += 1;
            if !self.0.contains(&candidate) {
                return candidate;
            }
        }
    }
}

impl Visitor for Names {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.0.insert(cte.alias.name.value.to_ascii_lowercase());
            }
        }
        if let SetExpr::Table(table) = query.body.as_ref()
            && let Some(name) = &table.table_name
        {
            self.0.insert(name.value.to_ascii_lowercase());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<Self::Break> {
        if let Some(ident) = last_ident(name) {
            self.0.insert(ident.value.to_ascii_lowercase());
        }
        ControlFlow::Continue(())
    }
}

struct Renamer {
    scopes: RelationScopes,
    replacements: Vec<Option<String>>,
}

impl Renamer {
    fn replacement(&self, name: &Ident) -> Option<&String> {
        let (0, index) = self.scopes.binding(name)? else { return None };
        self.replacements[index].as_ref()
    }
}

impl VisitorMut for Renamer {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &mut Statement) -> ControlFlow<Self::Break> {
        self.scopes.record_targets(statement);
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Self::Break> {
        self.scopes.enter(query);
        if let SetExpr::Table(table) = query.body.as_mut()
            && table.schema_name.is_none()
            && let Some(name) = &mut table.table_name
            && let Some(replacement) = self.replacement(name)
        {
            name.value.clone_from(replacement);
            name.quote_style = None;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<Self::Break> {
        if self.scopes.depth() == 1
            && let Some(with) = &mut query.with
        {
            for (cte, replacement) in with.cte_tables.iter_mut().zip(&self.replacements) {
                if let Some(replacement) = replacement {
                    cte.alias.name.value.clone_from(replacement);
                    cte.alias.name.quote_style = None;
                }
            }
        }
        self.scopes.exit();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Self::Break> {
        if let TableFactor::Table { name, alias, args: None, .. } = factor
            && name.0.len() == 1
            && !self.scopes.is_target(name)
            && let ObjectNamePart::Identifier(ident) = &mut name.0[0]
            && let Some(replacement) = self.replacement(ident)
        {
            let written = alias.is_none().then(|| ident.clone());
            ident.value.clone_from(replacement);
            ident.quote_style = None;
            if let Some(written) = written {
                *alias = Some(TableAlias {
                    explicit: true,
                    name: written,
                    columns: Vec::new(),
                    at: None,
                });
            }
        }
        ControlFlow::Continue(())
    }
}
