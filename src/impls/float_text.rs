//! The text PostgreSQL prints for a `float8` or a `float4`, written over the
//! REAL SQLite holds.
//!
//! PostgreSQL prints the shortest digits that read back as the same value, and
//! an exponent from `1e+15` (`float8`) or `1e+06` (`float4`) up and below
//! `0.0001`. SQLite's own text of a REAL always has a decimal point and keeps a
//! fixed number of digits.
//!
//! `printf` is inexact in the last of 16 or 17 digits, so about one `float8` in
//! a hundred that needs them ends in another digit than PostgreSQL's. The text
//! still reads back as the same value from SQLite 3.53 on. `-0` prints `0`,
//! since `printf` drops the sign.

use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, Expr, helpers::attached_token::AttachedToken,
};
use sqlparser_expr_eval::{Type, sql_values::postgres::BuiltinType};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        bind_once::{bound, is_atomic},
        expr_helpers::{case_when, concat, nested},
        function_helpers::{number_literal, simple_function_expr, string_literal},
        replay::{calls_replay, is_replayable},
        scope_context::expression_type,
        translator_impls::query::is_aggregate_or_window_expression,
        type_kind::FloatWidth,
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// The translation of `expr` as the text PostgreSQL prints for it, or `None`
/// when `expr` is not a `float8` or a `float4`.
///
/// # Errors
///
/// Propagates a refusal of `expr` itself.
pub(crate) fn float_as_text<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Expr>, Error> {
    let width = match expression_type(expr, schema, options) {
        Ok(Some(Type::Builtin(BuiltinType::Real))) => FloatWidth::Single,
        Ok(Some(Type::Builtin(BuiltinType::DoublePrecision))) => FloatWidth::Double,
        _ => return Ok(None),
    };
    let value = expr.translate_with_warnings(schema, options, emit)?;
    // An aggregate of this query would count the subquery's single row.
    let binds = options.allows_subqueries() && !is_aggregate_or_window_expression(expr);
    // A subquery binding a draw would draw once for the whole statement.
    if !calls_replay(expr, options) || (!binds && !is_replayable(expr, options)) {
        return Ok(Some(text_read_once(value)));
    }
    if !binds {
        return Ok(Some(match width {
            FloatWidth::Single => single_text(&value, &rounded_to_single(&value)),
            FloatWidth::Double => double_text(&value),
        }));
    }
    let text = |value: &Expr| {
        match width {
            FloatWidth::Double => Ok(double_text(value)),
            FloatWidth::Single => {
                bound([value.clone(), rounded_to_single(value)], |[value, rounded]| {
                    Ok(single_text(value, rounded))
                })
            }
        }
    };
    if is_atomic(&value) { text(&value) } else { bound([value], |[value]| text(value)) }.map(Some)
}

/// The text of a `float8`, the first of 15, 16 and 17 digits that reads back
/// as `value`.
fn double_text(value: &Expr) -> Expr {
    let printed = |digits| printed(value, digits, 15);
    let general =
        simple_function_expr("printf", vec![string_literal("%.15g"), value.clone()], None);
    shortest(
        value,
        vec![
            (as_real(general.clone()), infinity_spelled_out(general)),
            (as_real(printed(16)), printed(16)),
            (value.clone(), printed(17)),
        ],
        None,
    )
}

/// The text of a `float4`, the first of 6 to 9 digits that rounds to
/// `rounded`, the `float4` nearest to `value`.
///
/// An infinity has no `rounded`, so it falls to the last arm with NULL.
fn single_text(value: &Expr, rounded: &Expr) -> Expr {
    let printed = |digits| printed(rounded, digits, 6);
    let reads_back = |digits| (rounded_to_single(&as_real(printed(digits))), printed(digits));
    shortest(
        rounded,
        vec![reads_back(6), reads_back(7), reads_back(8), (rounded.clone(), printed(9))],
        Some(infinity_spelled_out(as_text(value.clone()))),
    )
}

/// `CASE <value> WHEN <read back> THEN <text> ... [ELSE <otherwise>] END`.
fn shortest(value: &Expr, candidates: Vec<(Expr, Expr)>, otherwise: Option<Expr>) -> Expr {
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(value.clone())),
        conditions: candidates
            .into_iter()
            .map(|(condition, result)| CaseWhen { condition, result })
            .collect(),
        else_result: otherwise.map(Box::new),
    }
}

/// `value` at `digits` significant digits, with an exponent from
/// `10^exponent_from` up, where `%g` writes one only past `digits`.
fn printed(value: &Expr, digits: u32, exponent_from: u32) -> Expr {
    // `printf` stops at 16 digits without the `!`.
    let flag = if digits > 16 { "!" } else { "" };
    let general = string_literal(&format!("%{flag}.{digits}g"));
    let format = if digits == exponent_from {
        general
    } else {
        case_when(
            Expr::BinaryOp {
                left: Box::new(simple_function_expr("abs", vec![value.clone()], None)),
                op: BinaryOperator::Lt,
                right: Box::new(number_literal(&format!("1e{exponent_from}"))),
            },
            general,
            Some(string_literal(&format!("%{flag}.{}e", digits - 1))),
        )
    };
    simple_function_expr("printf", vec![format, value.clone()], None)
}

/// The `float4` nearest to `value`, by Veltkamp's splitting.
///
/// With `scaled` as `value * (2^29 + 1)`, the leading 24 bits of `value` are
/// `scaled - (scaled - value)`. Taking `value * 2^29` off `scaled` reads
/// `value` once less, and rounds wrongly just below a power of two.
fn rounded_to_single(value: &Expr) -> Expr {
    let binary = |left, op, right| {
        nested(Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) })
    };
    let scaled =
        || binary(nested(value.clone()), BinaryOperator::Multiply, number_literal("536870913.0"));
    let excess = binary(scaled(), BinaryOperator::Minus, nested(value.clone()));
    binary(scaled(), BinaryOperator::Minus, excess)
}

/// The text of a value that may be read only once: SQLite's own, less the
/// `.0` PostgreSQL leaves out.
fn text_read_once(value: Expr) -> Expr {
    let replace = |text, from: &str, to: &str| {
        simple_function_expr("replace", vec![text, string_literal(from), string_literal(to)], None)
    };
    let ended = concat(as_text(value), string_literal("|"));
    let whole = replace(replace(ended, ".0|", ""), "|", "");
    infinity_spelled_out(replace(whole, ".0e", "e"))
}

/// `Inf` as PostgreSQL spells it.
fn infinity_spelled_out(text: Expr) -> Expr {
    simple_function_expr(
        "replace",
        vec![text, string_literal("Inf"), string_literal("Infinity")],
        None,
    )
}

fn as_real(expr: Expr) -> Expr {
    cast(expr, DataType::Real)
}

fn as_text(expr: Expr) -> Expr {
    cast(expr, DataType::Text)
}

fn cast(expr: Expr, data_type: DataType) -> Expr {
    Expr::Cast { kind: CastKind::Cast, expr: Box::new(expr), data_type, format: None }
}
