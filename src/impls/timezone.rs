//! Shared timezone helpers for forward and reverse translation.
//!
//! Both directions have to agree about the sign convention that separates the
//! two `AT TIME ZONE` operations, so the rule and the type resolution it needs
//! live here rather than in either direction.

use sqlparser::ast::{Expr, Value, ValueWithSpan};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, impls::shared_helpers::declared_in_scope, prelude::ReverseTranslator};

/// Returns `true` when `value` is a fixed UTC offset in `+HH:MM` / `-HH:MM`
/// format.
#[must_use]
pub(crate) fn is_fixed_utc_offset(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 6 || (bytes[0] != b'+' && bytes[0] != b'-') || bytes[3] != b':' {
        return false;
    }
    if !bytes[1].is_ascii_digit()
        || !bytes[2].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
        || !bytes[5].is_ascii_digit()
    {
        return false;
    }

    let hour = (bytes[1] - b'0') * 10 + (bytes[2] - b'0');
    let minute = (bytes[4] - b'0') * 10 + (bytes[5] - b'0');

    hour <= 23 && minute <= 59
}

fn normalize_timezone_modifier(
    value: &str,
    normalized_utc: &'static str,
    normalized_local: &'static str,
) -> Option<String> {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();

    match lower.as_str() {
        "utc" | "gmt" | "z" => return Some(normalized_utc.to_string()),
        "local" | "localtime" => return Some(normalized_local.to_string()),
        _ => {}
    }

    if is_fixed_utc_offset(trimmed) {
        return Some(trimmed.to_string());
    }

    for prefix in ["utc", "gmt"] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && is_fixed_utc_offset(rest)
        {
            return Some(rest.to_string());
        }
    }

    None
}

/// Normalizes PostgreSQL `AT TIME ZONE` literals to SQLite datetime modifiers.
#[must_use]
pub(crate) fn normalize_timezone_modifier_for_sqlite(value: &str) -> Option<String> {
    normalize_timezone_modifier(value, "utc", "localtime")
}

/// Normalizes SQLite datetime timezone modifiers to PostgreSQL
/// `AT TIME ZONE` literals.
#[must_use]
pub(crate) fn normalize_timezone_modifier_for_postgres(value: &str) -> Option<String> {
    normalize_timezone_modifier(value, "UTC", "localtime")
}

/// Whether a timestamp expression carries a zone, which decides which way
/// `AT TIME ZONE` shifts it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimestampAwareness {
    /// A bare `timestamp`, read as local to the named zone.
    Naive,
    /// A `timestamptz`, already an instant, converted into the named zone.
    Aware,
}

/// Resolve whether `expr` is a `timestamptz`, from its own spelling or from the
/// declared type of the column it names.
///
/// Both directions need this and must agree: the forward direction negates an
/// aware operand's offset, so the reverse direction has to negate it back.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn timestamp_awareness<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<TimestampAwareness>, crate::errors::Error> {
    fn from_data_type<DB: sql_traits::traits::DatabaseLike>(
        data_type: &DB::DataType,
        schema: &DB,
    ) -> Option<TimestampAwareness> {
        use crate::impls::type_kind::TypeKind;
        match TypeKind::of(data_type, schema) {
            TypeKind::Timestamp { zoned: true, .. } => Some(TimestampAwareness::Aware),
            TypeKind::Timestamp { zoned: false, .. } | TypeKind::Date => {
                Some(TimestampAwareness::Naive)
            }
            _ => None,
        }
    }

    Ok(match expr {
        Expr::Nested(inner) => timestamp_awareness(inner, schema, options)?,
        Expr::TypedString(typed) => {
            from_data_type(
                crate::impls::type_kind::written_type(&typed.data_type, schema).as_ref(),
                schema,
            )
        }
        Expr::Cast { data_type, .. } => {
            from_data_type(
                crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                schema,
            )
        }
        // `AT TIME ZONE` inverts what it is given, so a nested one resolves.
        // Measured with `pg_typeof` on PostgreSQL 16: a bare timestamp answers
        // `timestamp with time zone` and a timestamptz answers `timestamp
        // without time zone`, and the inversion composes over nesting.
        Expr::AtTimeZone { timestamp, .. } => {
            match timestamp_awareness(timestamp, schema, options)? {
                Some(TimestampAwareness::Aware) => Some(TimestampAwareness::Naive),
                Some(TimestampAwareness::Naive) => Some(TimestampAwareness::Aware),
                None => None,
            }
        }
        // PostgreSQL's now() and its aliases and to_timestamp return
        // timestamptz.
        Expr::Function(function)
            if crate::impls::object_name::last_ident(&function.name).is_some_and(|ident| {
                matches!(
                    ident.value.to_ascii_lowercase().as_str(),
                    "now"
                        | "current_timestamp"
                        | "transaction_timestamp"
                        | "statement_timestamp"
                        | "clock_timestamp"
                        | "to_timestamp"
                )
            }) =>
        {
            Some(TimestampAwareness::Aware)
        }
        Expr::Value(value) if options.parameter_type(&value.value).is_some() => {
            options.parameter_type(&value.value).and_then(|data_type| {
                from_data_type(
                    crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                    schema,
                )
            })
        }
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            declared_in_scope(
                expr,
                schema,
                options,
                |column| from_data_type(column.data_type(), schema),
                timestamp_awareness,
            )?
        }
        // Any other expression takes the type the statement settles for it.
        _ => {
            use crate::impls::temporal_arithmetic::{TemporalKind, temporal_kind_of};
            match temporal_kind_of(expr, schema, options) {
                Some(TemporalKind::TimestampTz) => Some(TimestampAwareness::Aware),
                Some(TemporalKind::Timestamp | TemporalKind::Date) => {
                    Some(TimestampAwareness::Naive)
                }
                Some(TemporalKind::Time { .. }) | None => None,
            }
        }
    })
}

/// The same offset with its sign flipped, for the only zone spelling whose sign
/// differs between the two `AT TIME ZONE` operations: a fixed offset that
/// actually shifts. `None` for every other spelling, which both directions
/// carry through unchanged.
///
/// A zero offset is excluded because flipping it changes nothing, so neither
/// direction has to resolve the operand's type to handle it. Flipping is its
/// own inverse, which is what lets one function serve both directions.
#[must_use]
pub(crate) fn flipped_shifting_offset(modifier: &str) -> Option<String> {
    if !is_fixed_utc_offset(modifier) || &modifier[1..] == "00:00" {
        return None;
    }
    let flipped = if modifier.starts_with('-') { '+' } else { '-' };
    Some(format!("{flipped}{}", &modifier[1..]))
}

/// The PostgreSQL zone for a SQLite `datetime` timezone modifier.
///
/// The forward direction flips an aware operand's offset, because a bare
/// timestamp and a timestamptz shift opposite ways, so this has to flip it
/// back. An operand not known to be a timestamp is refused, and the message
/// names the reason.
pub(crate) fn at_time_zone_for_modifier<DB: sql_traits::traits::DatabaseLike>(
    modifier: String,
    timestamp: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<String, Error> {
    let flipped = flipped_shifting_offset(&modifier);

    let Some(awareness) = timestamp_awareness(timestamp, schema, options)? else {
        return Err(Error::reverse_refusal(if flipped.is_some() {
            format!(
                "a datetime offset modifier of '{modifier}' shifts a bare timestamp and a \
                 timestamptz in opposite directions, and `{timestamp}` is not known to be \
                 either, so either sign would be wrong half the time. Cast the operand, as \
                 `{timestamp}::timestamptz`, to say which it is."
            )
        } else {
            format!(
                "PostgreSQL applies AT TIME ZONE only to a timestamp, and `{timestamp}` is not \
                 known to be a timestamp here, so reversing the datetime modifier '{modifier}' \
                 onto it would emit SQL PostgreSQL refuses. Cast the operand, as \
                 `{timestamp}::timestamp`, to say what it holds."
            )
        }));
    };

    match (flipped, awareness) {
        (Some(flipped), TimestampAwareness::Aware) => Ok(flipped),
        _ => Ok(modifier),
    }
}

/// Rebuilds the `AT TIME ZONE` a shape in [`super::datetime_helpers`] was
/// lowered to, or `None` when `expr` is not one of those shapes.
pub(crate) fn restore_at_time_zone<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Option<Result<Expr, Error>> {
    let (operand, zone) = super::datetime_helpers::at_time_zone_of(expr)?;
    Some(operand.reverse_translate(schema, options).map(|operand| {
        Expr::AtTimeZone {
            timestamp: Box::new(operand),
            time_zone: Box::new(Expr::Value(ValueWithSpan {
                value: Value::SingleQuotedString(zone),
                span: sqlparser::tokenizer::Span::empty(),
            })),
        }
    }))
}
