//! The alias of an `UPDATE` or `DELETE` target.
//!
//! SQLite resolves it on a table, spelled with `AS`. On a view it resolves
//! the view's own name alone, so the alias goes and the statement reads the
//! target by that name. A relation inside the statement holding that name
//! takes the alias in exchange, and trading the two names everywhere leaves
//! every reference on the relation it named.

use core::ops::ControlFlow;

use sql_traits::utils::walk::{Walk, WalkMut, walk, walk_mut};
use sqlparser::ast::{
    Delete, Expr, FromTable, Ident, ObjectName, Select, SelectItem,
    SelectItemQualifiedWildcardKind, Statement, TableAlias, TableFactor, Update, Visitor,
    VisitorMut,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::last_ident,
        privileges::names_table_with_backing,
        translator_impls::{overlay::names_overlaid_table, view_writes::resolve_view},
    },
    options::TranslationContext,
};

/// Spells the target alias of `update`, a translated statement, as SQLite
/// resolves it.
///
/// # Errors
///
/// Returns the lookup errors resolving the target runs into.
pub(super) fn settle_update<DB: sql_traits::traits::DatabaseLike>(
    written: &Update,
    update: &mut Update,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    if let Some(mut names) =
        settle(&written.table.relation, &mut update.table.relation, schema, options)?
    {
        names.trade_update(update);
    }
    Ok(())
}

/// Spells the target alias of `delete`, a translated statement whose `USING`
/// is folded into its condition, as SQLite resolves it.
///
/// # Errors
///
/// Returns the lookup errors resolving the target runs into.
pub(super) fn settle_delete<DB: sql_traits::traits::DatabaseLike>(
    written: &Delete,
    delete: &mut Delete,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let (FromTable::WithFromKeyword(named) | FromTable::WithoutKeyword(named)) = &written.from;
    let (FromTable::WithFromKeyword(targets) | FromTable::WithoutKeyword(targets)) =
        &mut delete.from;
    for (named, target) in named.iter().zip(targets) {
        if let Some(mut names) = settle(&named.relation, &mut target.relation, schema, options)? {
            names.trade(&mut delete.selection);
        }
    }
    Ok(())
}

/// Spells the alias of `target`, the translation of `written`, with `AS`, or
/// takes it off a view and answers the names the statement then trades.
fn settle<DB: sql_traits::traits::DatabaseLike>(
    written: &TableFactor,
    target: &mut TableFactor,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<TradedNames>, Error> {
    let TableFactor::Table { name: written, .. } = written else { return Ok(None) };
    let TableFactor::Table { name, alias: alias @ Some(_), .. } = target else { return Ok(None) };
    if is_view_on_replica(written, schema, options)? {
        return Ok(TradedNames::take(name, alias));
    }
    if let Some(alias) = alias {
        alias.explicit = true;
    }
    Ok(None)
}

/// Takes the alias off the target of every `UPDATE` and `DELETE` in
/// `statements`, a finished trigger body, where SQLite before 3.53 accepts
/// none.
pub(super) fn unalias_targets(statements: &mut [Statement]) {
    for statement in statements {
        match statement {
            Statement::Update(update) => {
                if let TableFactor::Table { name, alias, .. } = &mut update.table.relation
                    && let Some(mut names) = TradedNames::take(name, alias)
                {
                    names.trade_update(update);
                }
            }
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(targets) | FromTable::WithoutKeyword(targets)) =
                    &mut delete.from;
                for target in targets {
                    if let TableFactor::Table { name, alias, .. } = &mut target.relation
                        && let Some(mut names) = TradedNames::take(name, alias)
                    {
                        names.trade(&mut delete.selection);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Whether the replica holds the relation `name` reaches as a view.
fn is_view_on_replica<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    Ok(names_table_with_backing(schema, name, options)?
        || names_overlaid_table(schema, name, options)?
        || resolve_view(name, schema)?.is_some())
}

/// The two names a statement trades, compared as SQLite folds them.
struct TradedNames {
    alias: Ident,
    table: Ident,
}

impl TradedNames {
    /// Takes `alias` off the target `name`, `None` where it has none.
    fn take(name: &ObjectName, alias: &mut Option<TableAlias>) -> Option<Self> {
        let table = last_ident(name)?;
        alias.take().map(|alias| Self { alias: alias.name, table: table.clone() })
    }

    /// Trades the names in what `update` reads.
    fn trade_update(&mut self, update: &mut Update) {
        for assignment in &mut update.assignments {
            self.trade(&mut assignment.value);
        }
        self.trade(&mut update.from);
        self.trade(&mut update.selection);
    }

    fn trade(&mut self, part: &mut impl WalkMut) {
        let _: ControlFlow<()> = walk_mut(part, self);
    }

    /// The name standing for `name` once traded, `None` for any other.
    fn traded(&self, name: &Ident) -> Option<&Ident> {
        if name.value.eq_ignore_ascii_case(&self.alias.value) {
            Some(&self.table)
        } else if name.value.eq_ignore_ascii_case(&self.table.value) {
            Some(&self.alias)
        } else {
            None
        }
    }
}

impl VisitorMut for TradedNames {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table { alias: Some(alias), .. }
            | TableFactor::Derived { alias: Some(alias), .. }
            | TableFactor::Function { alias: Some(alias), .. }
            | TableFactor::NestedJoin { alias: Some(alias), .. } => {
                if let Some(traded) = self.traded(&alias.name) {
                    alias.name = traded.clone();
                }
            }
            TableFactor::Table { name, alias, .. } | TableFactor::Function { name, alias, .. } => {
                *alias = last_ident(name).and_then(|name| self.traded(name)).map(|traded| {
                    TableAlias {
                        explicit: true,
                        name: traded.clone(),
                        columns: Vec::new(),
                        at: None,
                    }
                });
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
        for item in &mut select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
                && let Some(traded) = last_ident(name).and_then(|name| self.traded(name))
            {
                *name = ObjectName::from(vec![traded.clone()]);
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::CompoundIdentifier(parts) = expr
            && let [.., qualifier, column] = parts.as_slice()
            && let Some(traded) = self.traded(qualifier)
        {
            *parts = vec![traded.clone(), column.clone()];
        }
        ControlFlow::Continue(())
    }
}

/// Gives every relation of `node` that `renamed` says is about to take another
/// name its present name as an alias, where a reference is qualified by it.
///
/// # Errors
///
/// Returns the errors `renamed` runs into.
pub(super) fn hold_names<N: Walk + WalkMut>(
    node: &mut N,
    renamed: impl FnMut(&ObjectName) -> Result<bool, Error>,
) -> Result<(), Error> {
    let mut qualifiers = Qualifiers(Vec::new());
    let _: ControlFlow<()> = walk(&*node, &mut qualifiers);
    let Qualifiers(qualifiers) = qualifiers;
    if qualifiers.is_empty() {
        return Ok(());
    }
    match walk_mut(node, &mut HeldNames { qualifiers, renamed }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

/// The names qualifying a reference.
struct Qualifiers(Vec<Ident>);

impl Visitor for Qualifiers {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        for item in &select.projection {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) = item
            {
                self.0.extend(last_ident(name).cloned());
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::CompoundIdentifier(parts) = expr
            && let [.., qualifier, _] = parts.as_slice()
        {
            self.0.push(qualifier.clone());
        }
        ControlFlow::Continue(())
    }
}

struct HeldNames<F> {
    qualifiers: Vec<Ident>,
    renamed: F,
}

impl<F: FnMut(&ObjectName) -> Result<bool, Error>> VisitorMut for HeldNames<F> {
    type Break = Error;

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Error> {
        let TableFactor::Table { name, alias: alias @ None, .. } = factor else {
            return ControlFlow::Continue(());
        };
        let Some(held) = last_ident(name).filter(|name| {
            self.qualifiers
                .iter()
                .any(|qualifier| qualifier.value.eq_ignore_ascii_case(&name.value))
        }) else {
            return ControlFlow::Continue(());
        };
        match (self.renamed)(name) {
            Ok(true) => {
                *alias = Some(TableAlias {
                    explicit: true,
                    name: held.clone(),
                    columns: Vec::new(),
                    at: None,
                });
                ControlFlow::Continue(())
            }
            Ok(false) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    }
}
