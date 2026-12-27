//! The alias of an `UPDATE` or `DELETE` target.
//!
//! SQLite resolves it on a table, spelled with `AS`. On a view it resolves
//! the view's own name alone, so the alias goes and the statement reads the
//! target by that name. A relation inside the statement holding that name
//! takes the alias in exchange, and trading the two names everywhere leaves
//! every reference on the relation it named.

use core::ops::ControlFlow;

use sql_traits::utils::walk::{WalkMut, walk_mut};
use sqlparser::ast::{
    Delete, Expr, FromTable, Ident, ObjectName, Select, SelectItem,
    SelectItemQualifiedWildcardKind, TableAlias, TableFactor, Update, VisitorMut,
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
        for assignment in &mut update.assignments {
            names.trade(&mut assignment.value);
        }
        names.trade(&mut update.from);
        names.trade(&mut update.selection);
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
        return Ok(alias
            .take()
            .zip(last_ident(name))
            .map(|(alias, table)| TradedNames { alias: alias.name, table: table.clone() }));
    }
    if let Some(alias) = alias {
        alias.explicit = true;
    }
    Ok(None)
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
