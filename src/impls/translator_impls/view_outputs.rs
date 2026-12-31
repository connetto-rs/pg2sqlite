//! A view's select lists written the way PostgreSQL stores them.
//!
//! PostgreSQL binds a view when it creates it, expanding every wildcard into
//! the columns it reached and fixing every output's name. SQLite keeps the
//! view's text and resolves it again on every read, and its column rename
//! rewrites that text, so an unaliased reference to a renamed column renames
//! the output, a wildcard reaches a column added later and an unqualified
//! reference reaches a column added later to a nearer relation. Every query of
//! the view therefore gets its leading select list spelled out, each wildcard
//! expanded and each output aliased with the name PostgreSQL gave it, and each
//! unqualified column reference qualified with the relation it reached.

use core::ops::ControlFlow;

use sql_traits::{
    errors::LookupError,
    structs::{
        ColumnBinding, ColumnDefinition, ColumnDefinitionScope, ColumnScope, IdentifierCase,
        QueryOutput,
    },
    utils::walk::{walk, walk_mut},
};
use sqlparser::ast::{
    Distinct, Expr, GroupByExpr, Ident, Query, Select, SelectItem, SetExpr, TableFactor, Visitor,
    VisitorMut,
};

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// `query`, the definition of a view written against `written`, with the
/// leading select list of every query whose output names are read pinned:
/// the view's own, each common table expression's and each derived table's.
/// A subquery inside an expression keeps its text, since nothing reads its
/// output names.
///
/// A select list keeps its text where a wildcard reaches a relation whose
/// columns cannot be listed, as a function's result, or a column of a
/// subquery without an alias, which no qualifier reaches.
///
/// Every unqualified column reference of a select is qualified with the
/// relation it reached, except where that qualifier names a nearer relation.
/// A query's `ORDER BY`, `LIMIT` and `OFFSET` keep their text.
///
/// # Errors
///
/// Returns the lookup errors resolving the definition against `written`
/// meets.
pub(super) fn pin_outputs<DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    written: &DB,
) -> Result<Query, Error> {
    let scope = ColumnScope::from_query(query, written, IdentifierCase::AsWritten)?;
    let mut planner = Planner {
        scope: &scope,
        named: vec![address(query)],
        pinned: Vec::new(),
        lists: Vec::new(),
        frames: Vec::new(),
        qualified: Vec::new(),
    };
    let _: ControlFlow<()> = walk(query, &mut planner);
    let mut pinned = query.clone();
    let _: ControlFlow<()> = walk_mut(
        &mut pinned,
        &mut Applier {
            lists: planner.lists.into_iter(),
            qualified: planner.qualified.into_iter(),
            open: Vec::new(),
        },
    );
    Ok(pinned)
}

/// One item of a pinned select list.
enum Pinned {
    /// The item at `position` of the select list, aliased with `alias` when
    /// given.
    Item { position: usize, alias: Option<Ident> },
    /// A column a wildcard expanded into.
    Column { expr: Box<Expr>, alias: Ident },
}

/// How a whole key of a select's clause binds a bare name.
#[derive(Clone, Copy)]
enum Key {
    /// A `GROUP BY` key, reaching an input column before an output.
    GroupBy,
    /// A `DISTINCT ON` key, reaching an output before an input column.
    DistinctOn,
}

/// The scope of a select whose column references are qualified, with the
/// addresses of its whole bare keys.
struct Frame<'s, 'q, 'd, DB: sql_traits::traits::DatabaseLike> {
    scope: ColumnDefinitionScope<'s, 'q, 'd, DB>,
    keys: Vec<(usize, Key)>,
}

type Binding<'s, 'q, 'd, DB> =
    Result<Option<(ColumnDefinition<'s, 'q, 'd, DB>, ColumnBinding<'s>)>, LookupError>;

struct Planner<'s, 'q, 'd, DB: sql_traits::traits::DatabaseLike> {
    scope: &'s ColumnScope<'q, 'd, DB>,
    /// The addresses of the queries met so far whose output names are read.
    named: Vec<usize>,
    /// The pinned select list of each leading select met, by address.
    pinned: Vec<(usize, Vec<Pinned>)>,
    /// The pinned select list of every select, in visiting order.
    lists: Vec<Option<Vec<Pinned>>>,
    /// The innermost queries and selects open, `None` for a query, whose own
    /// clauses keep their text, and for a select without a scope.
    frames: Vec<Option<Frame<'s, 'q, 'd, DB>>>,
    /// The qualified form of every bare identifier, in visiting order.
    qualified: Vec<Option<Expr>>,
}

impl<DB: sql_traits::traits::DatabaseLike> Visitor for Planner<'_, '_, '_, DB> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.named.extend(
            query.with.iter().flat_map(|with| &with.cte_tables).map(|cte| address(&*cte.query)),
        );
        if self.named.contains(&address(query))
            && let Some(select) = leading_select(query)
            && let Some(list) = self.pin(query, select)
        {
            self.pinned.push((address(select), list));
        }
        self.frames.push(None);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        self.frames.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Identifier(column) = expr {
            let qualified = self.qualify(expr, column);
            self.qualified.push(qualified);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Derived { subquery, .. } = factor {
            self.named.push(address(&**subquery));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let at = address(select);
        let list = self
            .pinned
            .iter()
            .position(|(pinned, _)| *pinned == at)
            .map(|index| self.pinned.swap_remove(index).1);
        self.lists.push(list);
        let frame =
            self.scope.scope_for_select(select).map(|scope| Frame { scope, keys: keys(select) });
        self.frames.push(frame);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _select: &Select) -> ControlFlow<()> {
        self.frames.pop();
        ControlFlow::Continue(())
    }
}

impl<'s, 'q, 'd, DB: sql_traits::traits::DatabaseLike> Planner<'s, 'q, 'd, DB> {
    /// `column`, the bare identifier `expr`, qualified with the relation it
    /// reaches in the innermost select, or `None` where it stays as written:
    /// outside a select's own clauses, naming a select-list output or a
    /// merged column, unresolved, or where the qualifier reaches another
    /// relation.
    fn qualify(&self, expr: &Expr, column: &Ident) -> Option<Expr> {
        let frame = self.frames.last()?.as_ref()?;
        let scope = frame.scope;
        let key = frame.keys.iter().find(|(at, _)| *at == address(expr)).map(|(_, key)| *key);
        let resolved: Binding<'s, 'q, 'd, DB> = match key {
            None => scope.resolve_column_binding(expr),
            Some(Key::GroupBy) => scope.resolve_group_by_binding(expr),
            Some(Key::DistinctOn) => scope.resolve_distinct_on_binding(expr),
        };
        let (_, binding) = resolved.ok()??;
        let entry = binding.entry()?;
        let (relation, quoted) = binding.relation()?;
        let qualified = Expr::CompoundIdentifier(vec![spelled(relation, quoted), column.clone()]);
        let (_, reached) = scope.resolve_column_binding(&qualified).ok()??;
        (reached.entry() == Some(entry)).then_some(qualified)
    }

    /// The pinned select list of `select`, the leading select of `query`,
    /// or `None` when it stays as written.
    fn pin(&self, query: &Query, select: &Select) -> Option<Vec<Pinned>> {
        let mut outputs = self.scope.scope_for_query(query)?.outputs().peekable();
        let mut list = Vec::with_capacity(select.projection.len());
        let mut changed = false;
        for (position, item) in select.projection.iter().enumerate() {
            let mut kept = false;
            let mut expanded = Vec::new();
            while let Some(output) = outputs.next_if(|output| item_of(output) == Some(position)) {
                match output {
                    QueryOutput::Column {
                        name: Some((name, quoted)),
                        wildcard: Some(binding),
                        ..
                    } => {
                        expanded.push(Pinned::Column {
                            expr: Box::new(reference(&binding)?),
                            alias: spelled(name, quoted),
                        });
                    }
                    QueryOutput::Column { name: Some((name, quoted)), wildcard: None, .. } => {
                        if let SelectItem::UnnamedExpr(_) = item {
                            expanded.push(Pinned::Item {
                                position,
                                alias: Some(spelled(name, quoted)),
                            });
                        } else {
                            kept = true;
                        }
                    }
                    QueryOutput::Column { name: None, .. } | QueryOutput::Unexpanded { .. } => {
                        kept = true;
                    }
                }
            }
            if kept || matches!(item, SelectItem::ExprWithAlias { .. }) {
                list.push(Pinned::Item { position, alias: None });
            } else {
                list.append(&mut expanded);
                changed = true;
            }
        }
        (changed && outputs.next().is_none() && !list.is_empty()).then_some(list)
    }
}

/// The addresses of the whole bare keys of `select`'s `GROUP BY` and
/// `DISTINCT ON`, whose names bind by those clauses' own rules.
fn keys(select: &Select) -> Vec<(usize, Key)> {
    let group_by = match &select.group_by {
        GroupByExpr::Expressions(keys, _) => keys.as_slice(),
        GroupByExpr::All(_) => &[],
    };
    let distinct_on = match &select.distinct {
        Some(Distinct::On(keys)) => keys.as_slice(),
        _ => &[],
    };
    group_by
        .iter()
        .map(|key| (key, Key::GroupBy))
        .chain(distinct_on.iter().map(|key| (key, Key::DistinctOn)))
        .filter(|(key, _)| matches!(key, Expr::Identifier(_)))
        .map(|(key, clause)| (address(key), clause))
        .collect()
}

/// The select-list position an output came from, `None` for the whole
/// output of a leading operand that is not modeled.
fn item_of<DB: sql_traits::traits::DatabaseLike>(
    output: &QueryOutput<'_, '_, '_, DB>,
) -> Option<usize> {
    match output {
        QueryOutput::Column { item, .. } => Some(*item),
        QueryOutput::Unexpanded { item } => *item,
    }
}

/// The reference reaching the column a wildcard expanded into, `None` for a
/// column of a subquery without an alias.
fn reference(binding: &ColumnBinding<'_>) -> Option<Expr> {
    let (exposed, exposed_quoted) = binding.exposed()?;
    let column = spelled(exposed, exposed_quoted);
    match binding.relation() {
        Some((relation, quoted)) => {
            Some(Expr::CompoundIdentifier(vec![spelled(relation, quoted), column]))
        }
        None => binding.merge().map(|_| Expr::Identifier(column)),
    }
}

/// The select whose outputs name `query`'s, `None` when its leading operand
/// is a parenthesized query, which is a query of its own, or a `VALUES` list.
fn leading_select(query: &Query) -> Option<&Select> {
    let mut body = query.body.as_ref();
    loop {
        match body {
            SetExpr::Select(select) => return Some(select),
            SetExpr::SetOperation { left, .. } => body = left,
            _ => return None,
        }
    }
}

/// The alias naming an output `name`, which PostgreSQL folds to lower case
/// unless `quoted`.
fn spelled(name: &str, quoted: bool) -> Ident {
    if quoted {
        crate::impls::object_name::written_ident(name, true)
    } else {
        Ident::new(name.to_ascii_lowercase())
    }
}

fn address<T>(node: &T) -> usize {
    core::ptr::from_ref(node).addr()
}

/// Qualifies each bare identifier and replaces each select list the planner
/// pinned, met in the same order. A select list is replaced once its items
/// are qualified, so the columns a wildcard expanded into are not visited.
struct Applier<L, Q> {
    lists: L,
    qualified: Q,
    /// The pinned list of each select open, innermost last.
    open: Vec<Option<Vec<Pinned>>>,
}

impl<L, Q> VisitorMut for Applier<L, Q>
where
    L: Iterator<Item = Option<Vec<Pinned>>>,
    Q: Iterator<Item = Option<Expr>>,
{
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Identifier(_) = expr
            && let Some(Some(qualified)) = self.qualified.next()
        {
            *expr = qualified;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, _select: &mut Select) -> ControlFlow<()> {
        self.open.push(self.lists.next().flatten());
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        if let Some(Some(list)) = self.open.pop() {
            let mut items = core::mem::take(&mut select.projection).into_iter().enumerate();
            select.projection = list
                .into_iter()
                .filter_map(|pinned| {
                    match pinned {
                        Pinned::Column { expr, alias } => {
                            Some(SelectItem::ExprWithAlias { expr: *expr, alias })
                        }
                        Pinned::Item { position, alias } => {
                            let (_, item) = items.find(|(at, _)| *at == position)?;
                            Some(match (item, alias) {
                                (SelectItem::UnnamedExpr(expr), Some(alias)) => {
                                    SelectItem::ExprWithAlias { expr, alias }
                                }
                                (item, _) => item,
                            })
                        }
                    }
                })
                .collect();
        }
        ControlFlow::Continue(())
    }
}
