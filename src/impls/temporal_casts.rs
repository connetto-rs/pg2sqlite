//! Casts between temporal kinds over a non-literal value.
//!
//! A temporal column holds its own text, so a cast that changes the kind
//! rewrites that text into the target kind's form, or answers the refusal
//! PostgreSQL 18.6 gives for the pair. The rewrites slice the stored text
//! rather than route it through SQLite's date functions, which would drop
//! fraction digits past milliseconds. A value of unknown kind has no stored
//! form to slice, so the date functions read it.

use sqlparser::ast::{BinaryOperator, DataType, Expr};
use sqlparser_expr_eval::{
    Type,
    sql_values::postgres::{BuiltinType, TimePrecision},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        datetime_helpers::{canonical_timestamptz_call, promote_date_to_midnight, time_of_day},
        expr_helpers::concat,
        function_helpers::{integer_literal, simple_function_expr, string_literal},
        replay::{is_replayable, reject_duplicated_operand},
        scope_context::expression_type,
        temporal_arithmetic::trim_trailing_zeros,
        temporal_infinity::{InfiniteAnswer, guard},
        temporal_literals::TemporalLiteralKind,
    },
    warnings::{DowngradeLocation, TranslationWarning, WarningSink},
};

/// The temporal kind of a non-literal cast operand, as PostgreSQL types it
/// over the statement's scope.
pub(crate) fn cast_source_kind<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<TemporalLiteralKind>, Error> {
    // Six digits keep every digit, so only zero to five round.
    let rounding = |precision: Option<TimePrecision>| {
        precision.map(TimePrecision::get).filter(|digits| *digits < 6).map(u32::from)
    };
    Ok(match expression_type(expr, schema, options)? {
        Some(Type::Builtin(BuiltinType::Date)) => Some(TemporalLiteralKind::Date),
        Some(Type::Builtin(BuiltinType::Time(precision))) => {
            Some(TemporalLiteralKind::Time { zoned: false, precision: rounding(precision) })
        }
        Some(Type::Builtin(BuiltinType::TimeTz(precision))) => {
            Some(TemporalLiteralKind::Time { zoned: true, precision: rounding(precision) })
        }
        Some(Type::Builtin(BuiltinType::Timestamp(precision))) => {
            Some(TemporalLiteralKind::Timestamp { zoned: false, precision: rounding(precision) })
        }
        Some(Type::Builtin(BuiltinType::TimestampTz(precision))) => {
            Some(TemporalLiteralKind::Timestamp { zoned: true, precision: rounding(precision) })
        }
        _ => None,
    })
}

/// Whether `expr` is an interval value, through parentheses.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn is_interval_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Interval(_) => true,
        Expr::Nested(inner) => is_interval_expr(inner),
        _ => false,
    }
}

/// The target-kind text of a `source`-kind value, rounded to the target's
/// precision, or `None` when the value passes through and keeps the caller's
/// lowering. `written` and `operation` name the operand and the cast as
/// written, for a refusal.
///
/// An infinite date or timestamp stays the same infinity in the other kinds
/// and is NULL as a time of day, as PostgreSQL casts it.
///
/// # Errors
///
/// Refuses the pairs PostgreSQL refuses, a conversion into an instant or an
/// offset whose request zone does not resolve, and an operand the conversion
/// reads twice that cannot be replayed.
pub(crate) fn translate_temporal_kind_cast<DB: sql_traits::traits::DatabaseLike>(
    target: TemporalLiteralKind,
    source: TemporalLiteralKind,
    operand: &Expr,
    written: &Expr,
    operation: &str,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    use TemporalLiteralKind::{Date, Time, Timestamp};
    let zoned = || {
        crate::impls::zone_clock::zoned_wall_clock(
            operation,
            "read a wall clock in",
            schema,
            options,
        )
    };
    let infinite = |answer, rewrite: &dyn Fn(Expr) -> Result<Expr, Error>| {
        guard(operation, written, operand.clone(), answer, schema, options, rewrite)
    };
    let rewritten = match (target, source) {
        // A timestamptz into the session's local zone is another lowering's.
        (_, Timestamp { zoned: true, .. })
        | (Date, Date)
        | (Time { zoned: false, .. }, Time { zoned: false, .. })
        | (Time { zoned: true, .. }, Time { zoned: true, .. })
        | (Timestamp { zoned: false, .. }, Timestamp { zoned: false, .. }) => return Ok(None),
        (Timestamp { zoned: true, .. }, Timestamp { zoned: false, .. } | Date) => {
            let zoned = zoned()?;
            if !is_replayable(written, options) {
                return Err(reject_duplicated_operand(operation, written));
            }
            infinite(InfiniteAnswer::Same, &|operand| {
                let local =
                    if source == Date { promote_date_to_midnight(operand) } else { operand };
                Ok(zoned.instant(local))
            })?
        }
        // The first ten characters hold either infinity whole.
        (Date, Timestamp { zoned: false, .. }) => date_part(operand),
        (Timestamp { zoned: false, .. }, Date) => {
            infinite(InfiniteAnswer::Same, &|operand| Ok(promote_date_to_midnight(operand)))?
        }
        (Time { zoned: false, .. }, Timestamp { zoned: false, .. }) => {
            infinite(InfiniteAnswer::Null, &|operand| Ok(time_of_day(operand)))?
        }
        (Time { zoned: false, .. }, Time { zoned: true, .. }) => wall_time(operand, options)?,
        (Time { zoned: true, .. }, Time { zoned: false, .. }) => {
            concat(
                operand.clone(),
                string_literal(&zoned()?.offset(crate::impls::zone_clock::OffsetForm::Stored)),
            )
        }
        (Time { .. }, Date) => {
            return Err(kind_cast_refusal(source, target, "a date holds no time of day"));
        }
        (Date, Time { .. }) => {
            return Err(kind_cast_refusal(source, target, "a time holds no calendar day"));
        }
        (Timestamp { .. }, Time { .. }) => {
            return Err(kind_cast_refusal(source, target, "a time holds no date to stand on"));
        }
        (Time { zoned: true, .. }, Timestamp { zoned: false, .. }) => {
            return Err(kind_cast_refusal(
                source,
                target,
                "a bare timestamp holds no zone to read the time under",
            ));
        }
    };
    Ok(Some(crate::impls::shared_helpers::round_column_text(target, rewritten)))
}

/// The `YYYY-MM-DD` part of the stored text.
fn date_part(operand: &Expr) -> Expr {
    simple_function_expr(
        "substr",
        vec![operand.clone(), integer_literal(1), integer_literal(10)],
        None,
    )
}

/// The wall-clock part of a `HH:MM:SS[.f]±HH:MM` text, with the six offset
/// characters off the end.
fn wall_time<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    if !is_replayable(operand, options) {
        return Err(reject_duplicated_operand("a TIMETZ to TIME cast", operand));
    }
    let offset_less = Expr::BinaryOp {
        left: Box::new(simple_function_expr("length", vec![operand.clone()], None)),
        op: BinaryOperator::Minus,
        right: Box::new(integer_literal(6)),
    };
    Ok(simple_function_expr(
        "substr",
        vec![operand.clone(), integer_literal(1), Expr::Nested(Box::new(offset_less))],
        None,
    ))
}

/// The refusal PostgreSQL answers for a pair of kinds it cannot cast between.
fn kind_cast_refusal(
    source: TemporalLiteralKind,
    target: TemporalLiteralKind,
    reason: &str,
) -> Error {
    Error::forward_refusal(format!(
        "PostgreSQL answers `cannot cast type {} to {}` for this cast, since {reason}, and the \
         replica refuses it the same way.",
        type_name(source),
        type_name(target)
    ))
}

/// The name PostgreSQL gives `kind` in a cast refusal.
pub(crate) fn type_name(kind: TemporalLiteralKind) -> &'static str {
    match kind {
        TemporalLiteralKind::Date => "date",
        TemporalLiteralKind::Time { zoned: false, .. } => "time without time zone",
        TemporalLiteralKind::Time { zoned: true, .. } => "time with time zone",
        TemporalLiteralKind::Timestamp { zoned: false, .. } => "timestamp without time zone",
        TemporalLiteralKind::Timestamp { zoned: true, .. } => "timestamp with time zone",
    }
}

/// The refusal PostgreSQL answers for an integer cast to a temporal type.
pub(crate) fn integer_cast_refusal(target: TemporalLiteralKind) -> Error {
    Error::forward_refusal(format!(
        "PostgreSQL answers `cannot cast type` for an integer cast to {}, and the replica \
         refuses it the same way.",
        type_name(target)
    ))
}

/// How SQLite's date functions read a value of unknown kind into `target`, or
/// `None` for a `timetz`, whose offset they would move to UTC.
pub(crate) fn temporal_text_reader(target: TemporalLiteralKind) -> Option<fn(Expr) -> Expr> {
    match target {
        TemporalLiteralKind::Date => {
            Some(|operand| simple_function_expr("date", vec![operand], None))
        }
        TemporalLiteralKind::Time { zoned: false, .. } => {
            Some(|operand| read_subsec("time", operand))
        }
        TemporalLiteralKind::Timestamp { zoned: false, .. } => {
            Some(|operand| read_subsec("datetime", operand))
        }
        TemporalLiteralKind::Timestamp { zoned: true, .. } => Some(canonical_timestamptz_call),
        TemporalLiteralKind::Time { zoned: true, .. } => None,
    }
}

/// `function(operand, 'subsec')` with its trailing fractional zeros trimmed.
fn read_subsec(function: &str, operand: Expr) -> Expr {
    trim_trailing_zeros(simple_function_expr(
        function,
        vec![operand, string_literal("subsec")],
        None,
    ))
}

/// Reports that `operand` is read by SQLite's date functions on its way to
/// `data_type`, in the object `options` translates.
pub(crate) fn warn_text_read_by_date_functions<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    data_type: &DataType,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) {
    emit(TranslationWarning::LossyDowngrade {
        construct: "CAST".to_string(),
        from: "PostgreSQL date and time input".to_string(),
        to: "SQLite's date functions".to_string(),
        location: DowngradeLocation::Expression {
            object: options.declared_object(),
            text: format!("CAST({operand} AS {data_type})"),
        },
        reason: "the value is text known only at run time, and SQLite's date functions read \
                 ISO 8601 text to milliseconds, answering NULL for any other spelling where \
                 PostgreSQL parses it or raises an error."
            .to_string(),
    });
}
