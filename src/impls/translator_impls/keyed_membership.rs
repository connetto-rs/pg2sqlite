//! Membership tests written for SQLite to look one row up by key.
//!
//! SQLite answers `x IN (SELECT ...)` by building the whole list first, which a
//! trigger does again each time it fires, to test one row. `EXISTS` with the
//! comparison inside the subquery searches an index instead.

use sqlparser::ast::{
    BinaryOperator, Distinct, Expr, GroupByExpr, InTarget, Query, SelectItem, SetExpr, TableFactor,
    TableWithJoins, Value,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        column_access::from_names,
        expr_helpers::{and, nested},
        function_helpers::integer_literal,
        query_builder::single_expr_query,
        translator_impls::plpgsql::may_raise,
    },
    options::Pg2SqliteOptions,
};

/// Writes the membership tests of `condition` as `EXISTS`, where `condition`
/// is SQLite's, judges the one row a trigger names `NEW` or `OLD`, and counts
/// the same whether it answers NULL or false.
///
/// `IN` answers NULL for a compared NULL and `EXISTS` false, so only a test
/// reached through `AND`, `OR` and the arms of a `CASE` is written so.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(super) fn look_up_by_key(condition: &mut Expr, options: &Pg2SqliteOptions) {
    match condition {
        Expr::Nested(inner) => look_up_by_key(inner, options),
        Expr::BinaryOp { left, op: BinaryOperator::And | BinaryOperator::Or, right } => {
            look_up_by_key(left, options);
            look_up_by_key(right, options);
        }
        Expr::Case { operand: None, conditions, else_result, .. } => {
            for arm in conditions {
                look_up_by_key(&mut arm.condition, options);
                look_up_by_key(&mut arm.result, options);
            }
            if let Some(result) = else_result {
                look_up_by_key(result, options);
            }
        }
        Expr::In { expr, target: InTarget::Subquery(query), negated: false, .. } => {
            if let Some(lookup) = lookup(expr, query, options) {
                *condition = lookup;
            }
        }
        _ => {}
    }
}

/// `tested IN (query)` as `EXISTS`, taking both apart. `None` leaves them
/// whole, where `query` reads no stored relation or an added condition would
/// change what it answers, or where evaluating either may fail.
fn lookup(tested: &mut Expr, query: &mut Query, options: &Pg2SqliteOptions) -> Option<Expr> {
    if may_raise(&*tested, options) || may_raise(&*query, options) {
        return None;
    }
    let Query { with: None, body, order_by: None, limit_clause: None, fetch: None, .. } = query
    else {
        return None;
    };
    let SetExpr::Select(select) = &mut **body else { return None };
    let mut names = Vec::new();
    for item in &select.from {
        from_names(item, &mut names);
    }
    let tested = compared(tested);
    let keeps_meaning = matches!(select.distinct, None | Some(Distinct::Distinct))
        && matches!(&select.group_by, GroupByExpr::Expressions(grouped, _) if grouped.is_empty())
        && select.having.is_none()
        && select.projection.len() == tested.len()
        && select.projection.iter().all(is_column);
    // The tested values name the judged row from inside the subquery, where
    // SQLite matches a name in any case, quoted or not.
    let captures = names
        .iter()
        .any(|name| ["NEW", "OLD"].iter().any(|row| name.value.eq_ignore_ascii_case(row)));
    if !keeps_meaning || captures || !select.from.iter().any(reads_relation) {
        return None;
    }
    // SQLite takes the collation of `IN` and of `=` from the left operand
    // first, so the tested value stays there.
    let held = tested
        .iter_mut()
        .map(|value| core::mem::replace(value, Expr::Value(Value::Null.into())))
        .zip(core::mem::take(&mut select.projection).into_iter().filter_map(expression))
        .map(|(value, column)| {
            Expr::BinaryOp {
                left: Box::new(nested(value)),
                op: BinaryOperator::Eq,
                right: Box::new(column),
            }
        })
        .chain(select.selection.take().map(nested))
        .reduce(and);
    let rows = single_expr_query(integer_literal(1), core::mem::take(&mut select.from), held);
    Some(Expr::Exists { subquery: Box::new(rows), negated: false })
}

/// The values `tested` compares, one for each column of the subquery.
fn compared(tested: &mut Expr) -> &mut [Expr] {
    match tested {
        Expr::Tuple(values) => values,
        Expr::Nested(inner) if matches!(**inner, Expr::Tuple(_)) => compared(inner),
        value => core::slice::from_mut(value),
    }
}

fn expression(item: SelectItem) -> Option<Expr> {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }
}

/// Whether `item` answers a column as it is. An aggregate or a window function
/// is none, since a condition inside the subquery changes what it answers.
fn is_column(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::UnnamedExpr(Expr::Identifier(_) | Expr::CompoundIdentifier(_))
            | SelectItem::ExprWithAlias {
                expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
                ..
            }
    )
}

/// Whether `item` reads a relation by name. A table function is none, and has
/// no key to search by.
fn reads_relation(item: &TableWithJoins) -> bool {
    core::iter::once(&item.relation)
        .chain(item.joins.iter().map(|join| &join.relation))
        .any(|factor| matches!(factor, TableFactor::Table { args: None, .. }))
}
