//! The SQLSTATE a translated trigger's `RAISE` reports, carried in the message
//! of the `RAISE(ABORT, message)` it becomes, and read back by
//! [`postgres_error`].
//!
//! SQLite reports a trigger's abort as `SQLITE_CONSTRAINT_TRIGGER` with the
//! message verbatim and nothing else, so every translated `RAISE EXCEPTION`
//! writes its SQLSTATE ahead of the message, as `psql` prints an error in
//! verbose mode: `23514: resource 5 requires a parent edge`.

use alloc::borrow::Cow;

pub use ::sqlstate::SqlState;
use ::sqlstate::pg;
use pg2sqlite_runtime::write_guard::guard_refusal;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// What separates the SQLSTATE from the message.
const SEPARATOR: &str = ": ";

const BAD_PATH: &str = "bad JSON path: '";

/// The start of the message a translated `RAISE` reporting `sqlstate` aborts
/// with.
pub(crate) fn message_prefix(sqlstate: SqlState) -> String {
    format!("{sqlstate}{SEPARATOR}")
}

/// An error as PostgreSQL would report it, read from the message of a SQLite
/// error the replica raised or from a statement the translation refused as
/// PostgreSQL does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostgresError<'a>(Source<'a>);

/// Where a [`PostgresError`] holds its SQLSTATE and message.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source<'a> {
    Message {
        sqlstate: SqlState,
        message: Cow<'a, str>,
    },
    /// A schema refusal sql-traits raised, which owns its message.
    Schema(sql_traits::errors::PostgresError),
}

impl<'a> PostgresError<'a> {
    pub(crate) const fn new(sqlstate: SqlState, message: &'a str) -> Self {
        Self(Source::Message { sqlstate, message: Cow::Borrowed(message) })
    }

    /// The SQLSTATE, such as `23514` for `check_violation`, the type diesel
    /// reports a PostgreSQL error's code as.
    #[must_use]
    pub const fn sqlstate(&self) -> SqlState {
        match &self.0 {
            Source::Message { sqlstate, .. } => *sqlstate,
            Source::Schema(error) => error.sqlstate(),
        }
    }

    /// The message PostgreSQL reports beside the SQLSTATE.
    #[must_use]
    pub fn message(&self) -> &str {
        match &self.0 {
            Source::Message { message, .. } => message,
            Source::Schema(error) => error.message(),
        }
    }
}

impl From<sql_traits::errors::PostgresError> for PostgresError<'_> {
    fn from(error: sql_traits::errors::PostgresError) -> Self {
        Self(Source::Schema(error))
    }
}

/// The message a translated query raised by handing it to `json_extract` as a
/// path, which SQLite reports quoted.
fn raised_as_path(message: &str) -> Option<Cow<'_, str>> {
    let quoted = message.strip_prefix(BAD_PATH)?.strip_suffix('\'')?;
    Some(if quoted.contains("''") {
        Cow::Owned(quoted.replace("''", "'"))
    } else {
        Cow::Borrowed(quoted)
    })
}

/// The SQLSTATE and the message PostgreSQL reports for the refusal SQLite
/// reported as `message`, or `None` when no translated trigger, query or write
/// guard raised it.
///
/// A translated `RAISE EXCEPTION` reports the SQLSTATE of its condition or its
/// `USING ERRCODE`, and `P0001` without either. A write guard's refusal, which
/// [`guard_refusal`] recognises, reports `42501` with the message as it stands.
/// A query has no `RAISE`, so its refusal arrives as the path of a
/// `json_extract` SQLite fails on, and is read the same way.
/// SQLite's own errors, such as a failed `NOT NULL`, are not read.
///
/// ```
/// use pg2sqlite::prelude::postgres_error;
/// use sqlstate::pg;
///
/// let error = postgres_error("23514: resource 5 requires a parent edge").unwrap();
/// assert_eq!(error.sqlstate(), pg::CHECK_VIOLATION);
/// assert_eq!(error.message(), "resource 5 requires a parent edge");
///
/// let refusal = postgres_error("new row violates row-level security policy").unwrap();
/// assert_eq!(refusal.sqlstate(), pg::INSUFFICIENT_PRIVILEGE);
/// assert_eq!(refusal.message(), "new row violates row-level security policy");
///
/// let read = postgres_error("bad JSON path: 'permission denied for table o''tags'").unwrap();
/// assert_eq!(read.sqlstate(), pg::INSUFFICIENT_PRIVILEGE);
/// assert_eq!(read.message(), "permission denied for table o'tags");
///
/// assert_eq!(postgres_error("NOT NULL constraint failed: orders.owner"), None);
/// assert_eq!(postgres_error("bad JSON path: 'owner'"), None);
/// ```
#[must_use]
pub fn postgres_error(message: &str) -> Option<PostgresError<'_>> {
    let message = raised_as_path(message).unwrap_or(Cow::Borrowed(message));
    let (sqlstate, start) = if let Some((code, rest)) = message.split_at_checked(5)
        && let Ok(sqlstate) = code.parse::<SqlState>()
        && rest.starts_with(SEPARATOR)
    {
        (sqlstate, code.len() + SEPARATOR.len())
    } else {
        guard_refusal(&message)?;
        (pg::INSUFFICIENT_PRIVILEGE, 0)
    };
    let message = match message {
        Cow::Borrowed(text) => Cow::Borrowed(&text[start..]),
        Cow::Owned(mut text) => {
            text.drain(..start);
            Cow::Owned(text)
        }
    };
    Some(PostgresError(Source::Message { sqlstate, message }))
}
