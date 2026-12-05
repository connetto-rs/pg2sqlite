//! Shared helpers for injecting IF-conditions into mutable DML statements.

use sqlparser::ast::{BinaryOperator, Expr, GroupByExpr, Select, SelectItem, Statement};

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Combine an existing WHERE clause with an injected guard.
///
/// The existing clause is parenthesised because AND binds tighter than OR, so a
/// bare `a = 1 OR b = 2 AND guard` reassociates to `a = 1 OR (b = 2 AND guard)`
/// and the guard never reaches the first disjunct.
fn guarded(existing: Option<Expr>, condition: Expr) -> Expr {
    let Some(existing) = existing else { return condition };
    Expr::BinaryOp {
        left: Box::new(Expr::Nested(Box::new(existing))),
        op: BinaryOperator::And,
        right: Box::new(condition),
    }
}

/// Runs `select` only where `condition` holds. An aggregate without
/// `GROUP BY` reads one row whatever its `WHERE` keeps, so its `HAVING`
/// holds the condition too.
fn gate(select: &mut Select, condition: Expr) {
    let one_row = matches!(&select.group_by, GroupByExpr::Expressions(keys, _) if keys.is_empty())
        && (select.having.is_some()
            || select.projection.iter().any(|item| {
                matches!(
                    item,
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }
                        if super::query::is_aggregate_expression(expr)
                )
            }));
    if one_row {
        select.having = Some(guarded(select.having.take(), condition.clone()));
    }
    select.selection = Some(guarded(select.selection.take(), condition));
}

/// Injects an `AND <condition>` predicate into mutable DML statements.
///
/// Supports:
/// - `INSERT ... SELECT ...` (injects into SELECT `WHERE`)
/// - `UPDATE` (injects/extends `WHERE`)
/// - `DELETE` (injects/extends `WHERE`)
///
/// Returns an error for statement kinds where condition injection is not
/// supported (e.g. `INSERT ... VALUES`).
pub(crate) fn inject_condition_into_dml_statement(
    stmt: &mut Statement,
    condition: Expr,
) -> Result<(), Error> {
    match stmt {
        Statement::Insert(insert) => {
            let Some(source) = &mut insert.source else {
                return Err(Error::forward_refusal(
                    "Cannot inject IF condition into INSERT without source".to_string(),
                ));
            };
            let sqlparser::ast::SetExpr::Select(select) = &mut *source.body else {
                return Err(Error::forward_refusal(
                    "Cannot inject IF condition into INSERT with non-SELECT source".to_string(),
                ));
            };
            gate(select, condition);
        }
        Statement::Update(update) => {
            update.selection = Some(guarded(update.selection.take(), condition));
        }
        Statement::Delete(delete) => {
            delete.selection = Some(guarded(delete.selection.take(), condition));
        }
        // A `RAISE EXCEPTION` becomes `SELECT RAISE(ABORT, ...)`, so the guard
        // has to reach its WHERE clause or the abort fires for every row.
        Statement::Query(query) => {
            let sqlparser::ast::SetExpr::Select(select) = &mut *query.body else {
                return Err(Error::forward_refusal(
                    "Cannot inject IF condition into a non-SELECT query".to_string(),
                ));
            };
            gate(select, condition);
        }
        _ => {
            return Err(Error::forward_refusal(
                "Cannot inject IF condition into this statement variant".to_string(),
            ));
        }
    }
    Ok(())
}
