//! Temporal literals in the replica's stored text format.

use sql_values::postgres::{
    DateTimeError, InputContext, PgDate, PgInterval, PgTime, PgTimeTz, PgTimeZone, PgTimestamp,
    PgTimestampTz,
};
use sqlparser::ast::{DataType, TimezoneInfo};

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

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
}

/// The temporal literal kind of `data_type`.
#[must_use]
pub(crate) fn temporal_literal_kind(data_type: &DataType) -> Option<TemporalLiteralKind> {
    let zoned = |info: &TimezoneInfo| matches!(info, TimezoneInfo::Tz | TimezoneInfo::WithTimeZone);
    let typmod = |declared: &Option<u64>| {
        declared
            .map(|declared| declared.min(6))
            .filter(|precision| *precision < 6)
            .and_then(|precision| precision.try_into().ok())
    };
    match data_type {
        DataType::Date => Some(TemporalLiteralKind::Date),
        DataType::Time(declared, info) => {
            Some(TemporalLiteralKind::Time { zoned: zoned(info), precision: typmod(declared) })
        }
        DataType::Timestamp(declared, info) => {
            Some(TemporalLiteralKind::Timestamp { zoned: zoned(info), precision: typmod(declared) })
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
                    let utc = PgTimeZone::parse("UTC")
                        .map_err(|error| Error::forward_refusal(error.to_string()))?;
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
                    local
                        .pg_micros()
                        .checked_sub(
                            offset
                                .checked_mul(1_000_000)
                                .ok_or_else(|| outside_four_digit_years(text))?,
                        )
                        .and_then(PgTimestampTz::from_pg_micros)
                        .ok_or_else(|| outside_four_digit_years(text))?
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
        .map_err(|error| Error::forward_refusal(error.to_string()))?;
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
