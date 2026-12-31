//! `(a, b) OVERLAPS (c, d)`, whether two periods share an instant.

use sqlparser::ast::{BinaryOperator, CastKind, DataType, Expr, TimezoneInfo, Value};
use sqlparser_expr_eval::syntax::unnest;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        bind_once::{bound, holds_aggregate_or_window, try_bind_once},
        expr_helpers::{and, case_when, nested},
        expression_type::is_interval_typed,
        function_helpers::simple_function_expr,
        temporal_arithmetic::{TemporalKind, temporal_kind},
    },
    options::TranslationContext,
    prelude::TranslatorWithContext,
    warnings::WarningSink,
};

/// Translates `left OVERLAPS right`.
///
/// PostgreSQL takes the ends of a period in either order, lets an interval
/// stand for the second one, and gives a period with one `NULL` end the other
/// as its start.
///
/// # Errors
///
/// Refuses sides that are not pairs, ends whose type is not settled, and
/// `timetz`, whose stored text does not sort by instant.
pub(super) fn translate<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let (Expr::Tuple(first), Expr::Tuple(second)) = (unnest(left), unnest(right)) else {
        return Err(refusal("each side has to be written as a pair, (start, end)"));
    };
    let ([a, b], [c, d]) = (first.as_slice(), second.as_slice()) else {
        return Err(refusal("each side takes two ends"));
    };
    let shared = shared_type([a, b, c, d], schema, options)?;
    let end = |start: &Expr, end: &Expr| -> Result<Expr, Error> {
        if is_interval_typed(end, schema, options) {
            return Ok(Expr::BinaryOp {
                left: Box::new(shared.of(start, schema, options)?),
                op: BinaryOperator::Plus,
                right: Box::new(end.clone()),
            });
        }
        shared.of(end, schema, options)
    };
    let sources =
        [shared.of(a, schema, options)?, end(a, b)?, shared.of(c, schema, options)?, end(c, d)?];
    let mut translated = Vec::with_capacity(sources.len());
    for source in &sources {
        translated.push(source.translate_with_warnings(schema, options, emit)?);
    }
    let Ok(translated) = <[Expr; 4]>::try_from(translated) else {
        unreachable!("one translation per source")
    };
    let binds = options.allows_subqueries() && !sources.iter().any(holds_aggregate_or_window);
    try_bind_once("OVERLAPS", sources.each_ref(), translated, options, |[a, b, c, d]| {
        let periods = [start_of(a, b), end_of(a, b), start_of(c, d), end_of(c, d)];
        if binds { bound(periods, |periods| Ok(test(periods))) } else { Ok(test(&periods)) }
    })
}

/// The type both periods are read in.
struct SharedType {
    kind: TemporalKind,
    name: DataType,
}

impl SharedType {
    /// `end` in this type, cast where it is of another or untyped.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        &self,
        end: &Expr,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Expr, Error> {
        if temporal_kind(end, schema, options)? == Some(self.kind) {
            return Ok(end.clone());
        }
        Ok(Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(end.clone()),
            data_type: self.name.clone(),
            format: None,
        })
    }
}

/// The type PostgreSQL reads the four `ends` in.
///
/// # Errors
///
/// Refuses ends of no temporal type, `timetz`, and times beside dates.
fn shared_type<DB: sql_traits::traits::DatabaseLike>(
    ends: [&Expr; 4],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<SharedType, Error> {
    let (mut zoned, mut moment, mut date, mut time) = (false, false, false, false);
    for (position, end) in ends.into_iter().enumerate() {
        if position % 2 == 1 && is_interval_typed(end, schema, options) {
            // A date shifted by an interval is a timestamp.
            moment = true;
            continue;
        }
        match temporal_kind(end, schema, options)? {
            Some(TemporalKind::TimestampTz) => zoned = true,
            Some(TemporalKind::Timestamp) => moment = true,
            Some(TemporalKind::Date) => date = true,
            Some(TemporalKind::Time { zoned: false }) => time = true,
            Some(TemporalKind::Time { zoned: true }) => {
                return Err(refusal(
                    "a time with a zone is stored with its own offset, so its text does not sort \
                     by instant",
                ));
            }
            None if is_untyped(end) => {}
            None => return Err(refusal(&format!("the type of {end} is not a date or a time"))),
        }
    }
    let (kind, name) = match (zoned, moment, date, time) {
        (false, _, false, true) => {
            (TemporalKind::Time { zoned: false }, DataType::Time(None, TimezoneInfo::None))
        }
        (true, _, _, false) => {
            (TemporalKind::TimestampTz, DataType::Timestamp(None, TimezoneInfo::WithTimeZone))
        }
        (false, _, true, false) if !moment => (TemporalKind::Date, DataType::Date),
        (false, true, _, false) => {
            (TemporalKind::Timestamp, DataType::Timestamp(None, TimezoneInfo::None))
        }
        _ => return Err(refusal("its ends have no date or time type in common")),
    };
    Ok(SharedType { kind, name })
}

/// Whether PostgreSQL types `end` by the ends beside it.
fn is_untyped(end: &Expr) -> bool {
    matches!(
        unnest(end),
        Expr::Value(value)
            if matches!(
                value.value,
                Value::Null | Value::SingleQuotedString(_) | Value::Placeholder(_)
            )
    )
}

/// The earlier of two ends, or the one that is set.
fn start_of(one: &Expr, other: &Expr) -> Expr {
    let earlier = simple_function_expr("min", vec![one.clone(), other.clone()], None);
    simple_function_expr("coalesce", vec![earlier, one.clone(), other.clone()], None)
}

/// The later of two ends, `NULL` when either is.
fn end_of(one: &Expr, other: &Expr) -> Expr {
    simple_function_expr("max", vec![one.clone(), other.clone()], None)
}

/// PostgreSQL's test over two periods with their ends in order.
///
/// The period starting later overlaps when it starts before the other ends.
/// Asking the same of its own end answers `NULL` where that is unknown. Two
/// periods starting together overlap once both ends are known.
fn test([start, end, other_start, other_end]: &[Expr; 4]) -> Expr {
    let compare = |left: &Expr, op, right: &Expr| {
        Expr::BinaryOp { left: Box::new(left.clone()), op, right: Box::new(right.clone()) }
    };
    let within = |start: &Expr, end: &Expr, other_end: &Expr| {
        Expr::BinaryOp {
            left: Box::new(compare(start, BinaryOperator::Lt, other_end)),
            op: BinaryOperator::Or,
            right: Box::new(compare(end, BinaryOperator::Lt, other_end)),
        }
    };
    let together = and(
        compare(end, BinaryOperator::GtEq, start),
        compare(other_end, BinaryOperator::GtEq, other_start),
    );
    nested(case_when(
        compare(start, BinaryOperator::Gt, other_start),
        within(start, end, other_end),
        Some(case_when(
            compare(start, BinaryOperator::Lt, other_start),
            within(other_start, other_end, end),
            Some(together),
        )),
    ))
}

/// The refusal of an `OVERLAPS` SQLite has no form of.
fn refusal(reason: &str) -> Error {
    Error::forward_refusal(format!(
        "OVERLAPS cannot be translated here: {reason}. SQLite has no such operator, so its ends \
         are compared one by one."
    ))
}
