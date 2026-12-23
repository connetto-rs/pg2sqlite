//! Temporal literals in the replica's stored text format.

use sql_values::postgres::{
    BuiltinType, DateTimeError, InputContext, PgDate, PgInterval, PgTime, PgTimeTz, PgTimeZone,
    PgTimestamp, PgTimestampTz,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, impls::type_kind::TypeKind};

/// The temporal type a literal is being written into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TemporalLiteralKind {
    Date,
    Time { zoned: bool, precision: Option<u32> },
    Timestamp { zoned: bool, precision: Option<u32> },
}

impl TemporalLiteralKind {
    /// The precision that rounds the literal.
    #[must_use]
    pub(crate) fn rounding_precision(self) -> Option<u32> {
        match self {
            Self::Date => None,
            Self::Time { precision, .. } | Self::Timestamp { precision, .. } => precision,
        }
    }

    /// The kind PostgreSQL compares a value of `ty` as.
    #[must_use]
    pub(crate) const fn of_builtin(ty: BuiltinType) -> Option<Self> {
        Some(match ty {
            BuiltinType::Date => Self::Date,
            BuiltinType::Time(_) => Self::Time { zoned: false, precision: None },
            BuiltinType::TimeTz(_) => Self::Time { zoned: true, precision: None },
            BuiltinType::Timestamp(_) => Self::Timestamp { zoned: false, precision: None },
            BuiltinType::TimestampTz(_) => Self::Timestamp { zoned: true, precision: None },
            _ => return None,
        })
    }

    /// Whether PostgreSQL converts a value of this kind to `other` to compare
    /// the two, a date to either timestamp and a `timestamp` to a
    /// `timestamptz`.
    #[must_use]
    pub(crate) const fn widens_to(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Date, Self::Timestamp { .. })
                | (Self::Timestamp { zoned: false, .. }, Self::Timestamp { zoned: true, .. })
        )
    }

    /// The kind without its precision, as PostgreSQL compares it.
    #[must_use]
    pub(crate) const fn unrounded(self) -> Self {
        match self {
            Self::Date => Self::Date,
            Self::Time { zoned, .. } => Self::Time { zoned, precision: None },
            Self::Timestamp { zoned, .. } => Self::Timestamp { zoned, precision: None },
        }
    }
}

/// The temporal literal kind of a type of `kind`.
#[must_use]
pub(crate) fn temporal_literal_kind<DB: sql_traits::traits::DatabaseLike>(
    kind: &TypeKind<'_, DB>,
) -> Option<TemporalLiteralKind> {
    let typmod = |precision: Option<u64>| precision.and_then(|precision| precision.try_into().ok());
    match *kind {
        TypeKind::Date => Some(TemporalLiteralKind::Date),
        TypeKind::Time { zoned, precision } => {
            Some(TemporalLiteralKind::Time { zoned, precision: typmod(precision) })
        }
        TypeKind::Timestamp { zoned, precision } => {
            Some(TemporalLiteralKind::Timestamp { zoned, precision: typmod(precision) })
        }
        _ => None,
    }
}

/// Parses and rounds a literal into the replica's stored format.
///
/// # Errors
///
/// Refuses invalid input, unavailable session state and unrepresentable values.
pub(crate) fn normalize_temporal_literal(
    kind: TemporalLiteralKind,
    text: &str,
    offset_of: &dyn Fn(&str) -> Result<i64, Error>,
) -> Result<String, Error> {
    let context = InputContext::new();
    let refusal = |error| Error::forward_refusal(format!("{error} for \"{text}\"."));
    let precision = kind.rounding_precision().and_then(|precision| precision.try_into().ok());
    match kind {
        TemporalLiteralKind::Date => {
            let date = PgDate::parse(text, context).map_err(refusal)?;
            check_year(date, text)?;
            Ok(date.to_string())
        }
        TemporalLiteralKind::Time { zoned: false, .. } => {
            Ok(PgTime::parse(text, context)
                .map_err(refusal)?
                .adjust_for_typmod(precision)
                .to_string())
        }
        TemporalLiteralKind::Time { zoned: true, .. } => {
            let time = match PgTimeTz::parse(text, context) {
                Ok(time) => time.adjust_for_typmod(precision),
                Err(DateTimeError::NeedsCurrentTime) => {
                    let utc = PgTimeZone::parse("UTC").expect("UTC is a valid time zone");
                    let time =
                        PgTimeTz::parse(text, context.with_time_zone(&utc)).map_err(refusal)?;
                    // The caller supplies the session offset for an unzoned
                    // time.
                    return Ok(time.time().adjust_for_typmod(precision).to_string());
                }
                Err(error) => return Err(refusal(error)),
            };
            if time.offset() % 60 != 0 {
                return Err(Error::forward_refusal(format!(
                    "\"{text}\" has offset seconds the replica's time format cannot hold."
                )));
            }
            Ok(format!("{}{}", time.time(), offset_text(time.offset())))
        }
        TemporalLiteralKind::Timestamp { zoned: false, .. } => {
            let timestamp =
                PgTimestamp::parse(text, context).map_err(refusal)?.adjust_for_typmod(precision);
            check_year(timestamp.date(), text)?;
            Ok(timestamp.to_string())
        }
        TemporalLiteralKind::Timestamp { zoned: true, .. } => {
            let timestamp = match PgTimestampTz::parse(text, context) {
                Ok(timestamp) => timestamp,
                Err(DateTimeError::NeedsTimeZone) => {
                    let local = PgTimestamp::parse(text, context).map_err(refusal)?;
                    check_year(local.date(), text)?;
                    let offset = offset_of(&local.to_string())?;
                    PgTimestampTz::from_pg_micros(local.pg_micros() - offset * 1_000_000)
                        .expect("a four-digit year with a zone offset fits PostgreSQL timestamps")
                }
                Err(error) => return Err(refusal(error)),
            }
            .adjust_for_typmod(precision);
            let utc = PgTimestamp::from_pg_micros(timestamp.pg_micros())
                .ok_or_else(|| outside_four_digit_years(text))?;
            check_year(utc.date(), text)?;
            let Some(time) = utc.time() else { return Ok(utc.to_string()) };
            let (hour, minute, second, microsecond) = time.hms_micro();
            Ok(format!("{} {hour:02}:{minute:02}:{second:02}.{microsecond:06}+00:00", utc.date()))
        }
    }
}

fn check_year(date: PgDate, text: &str) -> Result<(), Error> {
    if date.ymd().is_some_and(|(year, _, _)| !(1..=9999).contains(&year)) {
        return Err(outside_four_digit_years(text));
    }
    Ok(())
}

fn outside_four_digit_years(text: &str) -> Error {
    Error::forward_refusal(format!(
        "\"{text}\" falls outside the years 1 to 9999 the replica's temporal text holds."
    ))
}

/// Refuses arithmetic outside the replica's year range.
pub(crate) fn arithmetic_outside_four_digit_years(expression: &str, year: i64) -> Error {
    Error::forward_refusal(format!(
        "`{expression}` lands in the year {year}, outside the years 1 to 9999 the replica holds."
    ))
}

/// The year reached by a constant interval shift, or `None` for infinity.
pub(crate) fn year_after_shift(
    literal: &str,
    months: i64,
    days: i64,
    micros: i64,
) -> Result<Option<i64>, Error> {
    let timestamp = PgTimestamp::parse(literal, InputContext::new())
        .expect("translated temporal literals are valid timestamps");
    let interval = PgInterval {
        months: months.try_into().map_err(|_| Error::forward_refusal("interval out of range"))?,
        days: days.try_into().map_err(|_| Error::forward_refusal("interval out of range"))?,
        microseconds: micros,
    };
    let shifted = interval
        .add_to_timestamp(timestamp)
        .map_err(|error| Error::forward_refusal(error.to_string()))?;
    Ok(shifted.date().ymd().map(|(year, _, _)| i64::from(year)))
}

pub(crate) const INFINITY: &str = "infinity";
pub(crate) const NEGATIVE_INFINITY: &str = "-infinity";

/// The stored infinity spelled by `text`.
#[must_use]
pub(crate) fn infinite_keyword(text: &str) -> Option<&'static str> {
    if text.eq_ignore_ascii_case(INFINITY) || text.eq_ignore_ascii_case("+infinity") {
        Some(INFINITY)
    } else if text.eq_ignore_ascii_case(NEGATIVE_INFINITY) {
        Some(NEGATIVE_INFINITY)
    } else {
        None
    }
}

/// The stored offset text for seconds east of UTC.
pub(crate) fn offset_text(offset: i32) -> String {
    let magnitude = offset.unsigned_abs();
    let sign = if offset < 0 { '-' } else { '+' };
    format!("{sign}{:02}:{:02}", magnitude / 3600, magnitude / 60 % 60)
}
