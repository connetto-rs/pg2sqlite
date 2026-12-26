//! The two conversions every operation reading the request's `TimeZone`
//! rests on, as PostgreSQL computes them: an instant's wall clock in the
//! zone, `timestamptz::timestamp`, and the instant a wall clock names there,
//! `timestamp::timestamptz`.
//!
//! In UTC and in a zone of one fixed offset SQLite's date functions compute
//! both, shifting by the offset. A zone whose offset changes is refused, since
//! SQLite's own `localtime` and `utc` modifiers read the host process's zone.

use sql_values::postgres::ExtractField;
use sqlparser::ast::{BinaryOperator, Expr};
use sqlparser_expr_eval::syntax::boolean_by_construction;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        datetime_helpers::{
            SqliteDatePart, build_strftime_call, canonical_timestamptz_text, local_timestamp_text,
            pg_to_char_format_to_strftime, time_of_day, to_char_zone_codes,
            to_char_zone_codes_to_literals,
        },
        expr_helpers::{case_when, concat, is_null},
        function_helpers::{integer_literal, simple_function_expr, string_literal},
        replay::{is_replayable, reject_duplicated_operand},
        request_zone::RequestZone,
        temporal_arithmetic::{TemporalKind, temporal_kind_of},
        temporal_infinity::{InfiniteAnswer, guard},
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// The SQLite modifier moving a clock by `offset` seconds, none for zero.
pub(crate) fn shift_modifier(offset: i32) -> Option<String> {
    (offset != 0).then(|| format!("{:+} seconds", i64::from(offset)))
}

/// The UTC offset in seconds of the request's zone for `operation`, which
/// needs the zone to `need`, as in "read the wall clock of" or "add days or
/// months on the calendar of".
///
/// # Errors
///
/// Refuses a zone that does not resolve, and a zone whose offset changes.
pub(crate) fn fixed_zone_offset<DB: sql_traits::traits::DatabaseLike>(
    operation: &str,
    need: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<i32, Error> {
    match options.request_zone(schema) {
        Ok(RequestZone::Fixed(offset)) => Ok(*offset),
        Ok(RequestZone::Changing(zone)) => {
            Err(Error::forward_refusal(format!(
                "`{operation}` needs to {need} the request's TimeZone '{zone}', whose UTC offset \
                 changes, and SQLite's date functions know no zone. Set the request's zone to \
                 UTC or to a fixed offset."
            )))
        }
        Err(unavailable) => Err(unavailable.refusal(operation, need)),
    }
}

/// A read of a `timestamptz`, which PostgreSQL answers from the request's
/// zone.
#[derive(Clone, Copy)]
pub(crate) enum ZonedWallClock {
    /// The request's zone is UTC, and the replica's stored text is the zone's
    /// wall clock text.
    Utc,
    /// A zone of one fixed offset, in seconds east of UTC.
    Offset(i32),
}

impl ZonedWallClock {
    /// The zone's wall clock of the instant the replica's text `instant`
    /// holds, which in UTC is the text itself.
    ///
    /// Outside UTC the form reads `instant` twice, so the caller refuses an
    /// operand that cannot be replayed.
    pub(crate) fn local(self, instant: Expr) -> Expr {
        match self {
            Self::Utc => instant,
            Self::Offset(offset) => {
                local_timestamp_text(instant, shift_modifier(offset).as_deref())
            }
        }
    }

    /// The canonical `timestamptz` text of the instant the zone's wall clock
    /// `local` names.
    ///
    /// The form reads `local` twice, so the caller refuses an operand that
    /// cannot be replayed.
    pub(crate) fn instant(self, local: Expr) -> Expr {
        canonical_timestamptz_text(local, shift_modifier(-self.seconds()).as_deref())
    }

    /// Whether [`local`](Self::local) reads its operand more than once.
    pub(crate) const fn local_reads_twice(self) -> bool {
        matches!(self, Self::Offset(_))
    }

    /// The zone's UTC offset in seconds.
    const fn seconds(self) -> i32 {
        match self {
            Self::Utc => 0,
            Self::Offset(offset) => offset,
        }
    }

    /// The zone's UTC offset printed in `form`.
    pub(crate) fn offset(self, form: OffsetForm) -> String {
        offset_text(self.seconds(), form)
    }
}

/// The request's zone for `operation`, which needs to `need` it, as the wall
/// clock a `timestamptz` read answers from.
///
/// # Errors
///
/// As [`fixed_zone_offset`].
pub(crate) fn zoned_wall_clock<DB: sql_traits::traits::DatabaseLike>(
    operation: &str,
    need: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<ZonedWallClock, Error> {
    fixed_zone_offset(operation, need, schema, options).map(|offset| {
        match offset {
            0 => ZonedWallClock::Utc,
            offset => ZonedWallClock::Offset(offset),
        }
    })
}

/// The refusal a `timestamptz` read meets over an operand whose type the
/// statement does not settle, which is read as if it might be one.
///
/// # Errors
///
/// Refuses outside UTC, where the two answers differ.
pub(crate) fn unsettled_operand_refusal<DB: sql_traits::traits::DatabaseLike>(
    operation: &str,
    operand: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let settled = !may_hold_an_instant(operand)
        || crate::impls::expression_type::type_name(operand, schema, options)
            .ok()
            .flatten()
            .is_some()
        || matches!(
            crate::impls::scope_context::expression_type(operand, schema, options).ok().flatten(),
            Some(sqlparser_expr_eval::Type::Builtin(sql_values::postgres::BuiltinType::Numeric(_)))
        );
    match options.request_zone(schema) {
        _ if settled => Ok(()),
        Ok(RequestZone::Fixed(0)) => Ok(()),
        Ok(_) | Err(_) => {
            Err(Error::forward_refusal(format!(
                "`{operation}` reads an operand whose type this translation cannot settle. \
                 PostgreSQL reads it in the request's TimeZone for a timestamptz and from its own \
                 text for a timestamp, and outside UTC the two answers differ. Cast the operand, \
                 as `{operand}::timestamptz` or `{operand}::timestamp`, to say which it is."
            )))
        }
    }
}

/// Whether the shape of `expr` can answer a `timestamptz`, which a predicate,
/// a comparison, a unary operator, `ceil` or `floor` never does.
fn may_hold_an_instant(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => may_hold_an_instant(inner),
        Expr::BinaryOp { op, .. } => matches!(op, BinaryOperator::Plus | BinaryOperator::Minus),
        Expr::UnaryOp { .. } | Expr::Ceil { .. } | Expr::Floor { .. } => false,
        _ => !boolean_by_construction(expr),
    }
}

/// The request's zone a value of `source` awareness converted to `kind`
/// reads, which an instant turned into a zoneless kind and a zoneless value
/// turned into an instant need.
///
/// # Errors
///
/// As [`fixed_zone_offset`].
pub(crate) fn conversion_wall_clock<DB: sql_traits::traits::DatabaseLike>(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    source: Option<crate::impls::timezone::TimestampAwareness>,
    operation: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<ZonedWallClock>, Error> {
    use crate::impls::{temporal_literals::TemporalLiteralKind, timezone::TimestampAwareness};
    let into_instant = matches!(kind, TemporalLiteralKind::Timestamp { zoned: true, .. });
    let need = match source {
        Some(TimestampAwareness::Aware) if !into_instant => "read the wall clock of",
        Some(TimestampAwareness::Naive) if into_instant => "read a wall clock in",
        _ => return Ok(None),
    };
    zoned_wall_clock(operation, need, schema, options).map(Some)
}

/// How a UTC offset prints.
#[derive(Clone, Copy)]
pub(crate) enum OffsetForm {
    /// `±HH`, or `±HH:MM` when the minutes are not zero, as PostgreSQL prints
    /// a zone's offset.
    Printed,
    /// `±HH:MM`, as a `timetz` value stores it.
    Stored,
}

/// The UTC offset `offset` seconds east, printed in `form`.
pub(crate) fn offset_text(offset: i32, form: OffsetForm) -> String {
    let mut text = crate::impls::temporal_literals::offset_text(offset);
    if matches!(form, OffsetForm::Printed) && text.ends_with(":00") {
        text.truncate(3);
    }
    text
}

/// `left op right`, parenthesised.
fn bin(left: Expr, op: BinaryOperator, right: Expr) -> Expr {
    Expr::Nested(Box::new(Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) }))
}

/// `unixepoch(value)`.
fn unixepoch(value: Expr) -> Expr {
    simple_function_expr("unixepoch", vec![value], None)
}

/// The UTC offset in seconds of the instant the replica's text `instant`
/// holds, the difference of the zone's wall clock and the instant, both read
/// as instants.
fn offset_seconds(local: Expr, instant: Expr) -> Expr {
    bin(unixepoch(local), BinaryOperator::Minus, unixepoch(instant))
}

/// PostgreSQL's output form of the `timestamptz` the replica's text
/// `instant` holds, the zone's wall clock with its offset, and the word for
/// an infinity.
///
/// # Errors
///
/// Refuses an operand the wall clock would read twice that cannot be
/// replayed.
pub(crate) fn timestamptz_text_form<DB: sql_traits::traits::DatabaseLike>(
    zoned: ZonedWallClock,
    instant: Expr,
    written: &Expr,
    operation: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    guard(operation, written, instant, InfiniteAnswer::Same, schema, options, |instant| {
        if zoned.local_reads_twice() && !is_replayable(written, options) {
            return Err(reject_duplicated_operand(operation, written));
        }
        let local = local_timestamp_text(instant, shift_modifier(zoned.seconds()).as_deref());
        Ok(concat(local, string_literal(&zoned.offset(OffsetForm::Printed))))
    })
}

/// `extract(field FROM t)` and `date_part('field', t)` of a local field of
/// the temporal kind `t` settles, `operation` being the read as written.
///
/// An infinite `t` answers the numeric infinity of its sign for a field that
/// grows without bound, and NULL for every other field, as PostgreSQL does.
///
/// # Errors
///
/// Refuses a zone that does not resolve, an unsettled operand type outside
/// UTC, and an operand the zone's wall clock would read twice that cannot be
/// replayed.
pub(crate) fn zoned_date_part<DB: sql_traits::traits::DatabaseLike>(
    field: ExtractField,
    expr: &Expr,
    operation: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let part = SqliteDatePart::of(field).ok_or_else(|| {
        Error::forward_refusal(format!(
            "{operation} is not supported in SQLite. Supported fields: year, month, day, \
             hour, minute, second, week, dow, doy, isodow, isoyear, epoch, timezone, \
             timezone_hour, timezone_minute."
        ))
    })?;
    let answer = match field {
        ExtractField::Year | ExtractField::IsoYear | ExtractField::Epoch => InfiniteAnswer::Signed,
        _ => InfiniteAnswer::Null,
    };
    let kind = temporal_kind_of(expr, schema, options);
    let zoned = match kind {
        Some(TemporalKind::TimestampTz) if part != SqliteDatePart::Epoch => {
            let zoned = zoned_wall_clock(operation, "read the wall clock of", schema, options)?;
            if zoned.local_reads_twice() && !is_replayable(expr, options) {
                return Err(reject_duplicated_operand(operation, expr));
            }
            Some(zoned)
        }
        None if part != SqliteDatePart::Epoch => {
            unsettled_operand_refusal(operation, expr, schema, options)?;
            None
        }
        _ => None,
    };
    let value = expr.translate_with_warnings(schema, options, emit)?;
    let read = |value: Expr| -> Result<Expr, Error> {
        let local = match zoned {
            Some(zoned) => zoned.local(value),
            None => value,
        };
        Ok(part.of_value(local))
    };
    if matches!(kind, Some(TemporalKind::Time { .. })) {
        return read(value);
    }
    guard(operation, expr, value, answer, schema, options, read)
}

/// `extract(unit FROM t)` of the UTC offset of the instant `t` holds, `unit`
/// being `timezone`, `timezone_hour`, or `timezone_minute`, and `operation`
/// the read as written.
///
/// # Errors
///
/// Refuses a zone that does not resolve, an unsettled operand type outside
/// UTC, an operand type the offset does not apply to, and an operand that
/// cannot be replayed, the offset reading it twice.
pub(crate) fn zoned_offset_of<DB: sql_traits::traits::DatabaseLike>(
    unit: ExtractField,
    expr: &Expr,
    operation: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let kind = temporal_kind_of(expr, schema, options);
    if kind.is_none() {
        unsettled_operand_refusal(operation, expr, schema, options)?;
    }
    if let Some(kind) = kind
        && kind != TemporalKind::TimestampTz
    {
        return Err(Error::forward_refusal(match kind {
            TemporalKind::Time { zoned: true } => {
                format!(
                    "the replica answers the {unit} field only over a timestamptz operand. \
                 PostgreSQL reads the stored offset of a time with time zone, and the \
                 replica's stored text does not carry its seconds. Cast the operand, as \
                 `{expr}::timestamptz`, if the value is an instant."
                )
            }
            kind => {
                format!(
                    "PostgreSQL answers `unit \"{unit}\" not supported for type {ty}` for this \
                 read, and the replica refuses it the same way.",
                    ty = pg_type_name(kind)
                )
            }
        }));
    }
    let zoned = zoned_wall_clock(operation, "read the wall clock of", schema, options)?;
    let translated = expr.translate_with_warnings(schema, options, emit)?;
    guard(operation, expr, translated, InfiniteAnswer::Null, schema, options, |translated| {
        if let ZonedWallClock::Utc = zoned {
            return Ok(case_when(
                is_null(translated),
                Expr::Value(sqlparser::ast::Value::Null.with_empty_span()),
                Some(integer_literal(0)),
            ));
        }
        if !is_replayable(expr, options) {
            return Err(reject_duplicated_operand(operation, expr));
        }
        let offset = offset_seconds(zoned.local(translated.clone()), translated);
        Ok(match unit {
            ExtractField::TimezoneHour => {
                bin(offset, BinaryOperator::Divide, integer_literal(3600))
            }
            ExtractField::TimezoneMinute => {
                bin(
                    bin(offset, BinaryOperator::Divide, integer_literal(60)),
                    BinaryOperator::Modulo,
                    integer_literal(60),
                )
            }
            _ => offset,
        })
    })
}

/// `to_char(expr, format)`, `operation` being the call as written.
///
/// PostgreSQL reads a `timestamptz` in the request's zone and a `date` as the
/// `timestamptz` of its local midnight, while a `timestamp` prints `+00` for
/// `OF` and nothing for `TZ` in every zone.
///
/// # Errors
///
/// Refuses a zone code over a time, an unsettled operand type where the
/// answers differ, a zone that does not resolve, a zone name the replica
/// holds no tzdata for, and an operand read twice that cannot be replayed.
pub(crate) fn zoned_to_char<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    format: &str,
    operation: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let kind = temporal_kind_of(expr, schema, options);
    let (saw_of, saw_tz, wall_clock) = to_char_zone_codes(format)?;
    let has_zone_code = saw_of || saw_tz;
    if has_zone_code && let Some(TemporalKind::Time { zoned }) = kind {
        return Err(Error::forward_refusal(if zoned {
            "PostgreSQL has no to_char over a time with time zone, and the replica refuses the \
             read the same way."
        } else {
            "PostgreSQL answers `invalid format specification for an interval value` for a \
             to_char format with a zone field over a time, and the replica refuses the read the \
             same way."
        }));
    }
    if kind.is_none() && (wall_clock || has_zone_code) {
        unsettled_operand_refusal(operation, expr, schema, options)?;
    }
    let translated = expr.translate_with_warnings(schema, options, emit)?;
    let answer = if matches!(kind, Some(TemporalKind::Time { .. })) {
        None
    } else {
        Some(InfiniteAnswer::Null)
    };
    let print = |translated: Expr| -> Result<Expr, Error> {
        let instant_read = kind == Some(TemporalKind::TimestampTz) && (wall_clock || has_zone_code);
        let midnight_read = kind == Some(TemporalKind::Date) && has_zone_code;
        let (local, of, tz) = if instant_read || midnight_read {
            let zoned = zoned_wall_clock(operation, "read the wall clock of", schema, options)?;
            if instant_read && zoned.local_reads_twice() && !is_replayable(expr, options) {
                return Err(reject_duplicated_operand(operation, expr));
            }
            let local = if midnight_read { translated } else { zoned.local(translated) };
            let tz = match zoned {
                _ if !saw_tz => String::new(),
                ZonedWallClock::Utc => "UTC".to_string(),
                ZonedWallClock::Offset(_) => {
                    return Err(Error::forward_refusal(format!(
                        "`{operation}` asks for the zone's name with TZ, which PostgreSQL answers \
                     from its tzdata tables, or the zone's POSIX name, or nothing for a fixed \
                     offset, and the replica holds none of those. Use the OF code for the \
                     offset, or set the request's zone to UTC."
                    )));
                }
            };
            (local, zoned.offset(OffsetForm::Printed), tz)
        } else if kind.is_none() && saw_tz {
            return Err(Error::forward_refusal(format!(
                "`{operation}` asks for the zone's name, which PostgreSQL answers from the operand's \
             type, and the type does not settle. It is the zone for a timestamptz or a date and \
             nothing for a timestamp. Cast the operand, as `{expr}::timestamptz` or \
             `{expr}::timestamp`, to say which it is."
            )));
        } else {
            // A timestamp prints `+00` and no zone name in every zone, and an
            // unsettled type is read in UTC, where every type prints `+00`.
            (translated, "+00".to_string(), String::new())
        };
        let mapped = if has_zone_code {
            pg_to_char_format_to_strftime(&to_char_zone_codes_to_literals(format, &of, &tz)?)?
        } else {
            pg_to_char_format_to_strftime(format)?
        };
        Ok(build_strftime_call(&mapped, local))
    };
    match answer {
        Some(answer) => guard(operation, expr, translated, answer, schema, options, print),
        None => print(translated),
    }
}

/// The type name PostgreSQL names in the `unit ... not supported for type`
/// error, for the settled kind `kind` that is not a `timestamptz`.
fn pg_type_name(kind: TemporalKind) -> &'static str {
    use crate::impls::temporal_literals::TemporalLiteralKind as literal;
    crate::impls::temporal_casts::type_name(match kind {
        TemporalKind::Date => literal::Date,
        TemporalKind::Timestamp | TemporalKind::TimestampTz => {
            literal::Timestamp { zoned: kind == TemporalKind::TimestampTz, precision: None }
        }
        TemporalKind::Time { zoned } => literal::Time { zoned, precision: None },
    })
}

/// The clock functions PostgreSQL answers from the request's zone.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalClock {
    /// `localtimestamp`.
    Timestamp,
    /// `localtime`.
    Time,
    /// `current_date`.
    Date,
    /// `current_time`, a time with time zone.
    TimeWithZone,
}

impl LocalClock {
    /// The function's name as PostgreSQL spells it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Timestamp => "localtimestamp",
            Self::Time => "localtime",
            Self::Date => "current_date",
            Self::TimeWithZone => "current_time",
        }
    }
}

/// The local clock of now `which` reads in the request's zone.
///
/// # Errors
///
/// Refuses a zone that does not resolve.
pub(crate) fn local_clock_clock<DB: sql_traits::traits::DatabaseLike>(
    which: LocalClock,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    let zoned = zoned_wall_clock(which.name(), "read the wall clock of", schema, options)?;
    let now_of = |function: &str| simple_function_expr(function, vec![string_literal("now")], None);
    let local = zoned.local(now_of("datetime"));
    let time = match zoned {
        // SQLite's own clock reads UTC.
        ZonedWallClock::Utc => now_of("time"),
        ZonedWallClock::Offset(_) => time_of_day(local.clone()),
    };
    Ok(match (which, zoned) {
        (LocalClock::Time, _) => time,
        (LocalClock::Date, ZonedWallClock::Utc) => {
            Expr::Function(sqlparser::ast::Function {
                name: sqlparser::ast::ObjectName::from(vec![sqlparser::ast::Ident::new(
                    "CURRENT_DATE",
                )]),
                parameters: sqlparser::ast::FunctionArguments::None,
                args: sqlparser::ast::FunctionArguments::None,
                null_treatment: None,
                filter: None,
                over: None,
                within_group: vec![],
                uses_odbc_syntax: false,
                keep: None,
            })
        }
        (LocalClock::Timestamp, _) => local,
        (LocalClock::Date, _) => simple_function_expr("date", vec![local], None),
        (LocalClock::TimeWithZone, _) => {
            concat(time, string_literal(&zoned.offset(OffsetForm::Printed)))
        }
    })
}
