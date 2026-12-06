//! The writes a replica refuses before it reads a row.
//!
//! PostgreSQL checks every privilege a write needs before it reads a row, so a
//! statement the acting role lacks a privilege for is refused even when it
//! matches no row. A replica's write guards are row triggers, which never fire
//! for a statement matching no row. A translation naming an acting role
//! therefore records in [`TABLE`] each command and each assigned column the
//! role may not write on each relation a client writes, in the SQLite database
//! the relation lives in, with the message PostgreSQL refuses it with, and
//! [`StatementRefusals`] reads them back.
//!
//! pg2sqlite-diesel's `Authorizer` refuses such a statement while SQLite
//! prepares it, before any row.

use alloc::{string::String, vec::Vec};
use core::cmp::Ordering;

use crate::write_guard::WriteCommand;

/// The table a translation records the refusals in.
pub const TABLE: &str = "pg2sqlite_statement_refusals";

/// One write a statement makes itself: the command, the relation and the
/// SQLite database holding it, and for an `UPDATE` the column it assigns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Write<'a> {
    /// The SQLite database the relation lives in, `main`, `temp` or the name
    /// an attached database is attached under.
    pub database: &'a str,
    /// The table or view written.
    pub relation: &'a str,
    /// The command writing it.
    pub command: WriteCommand,
    /// The column an `UPDATE` assigns, `None` for an `INSERT` or a `DELETE`.
    pub column: Option<&'a str>,
}

/// The refusals of one replica, by the write each refuses.
///
/// Database, relation and column names compare as SQLite compares
/// identifiers, ASCII letters without case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementRefusals {
    /// Each refused write with its message, in the order [`compare`] sorts
    /// them.
    refusals: Vec<Refused>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Refused {
    database: String,
    relation: String,
    command: WriteCommand,
    column: Option<String>,
    message: String,
}

impl StatementRefusals {
    /// Records that `write` is refused with `message`, replacing the message
    /// recorded for it before.
    pub fn insert(&mut self, write: Write<'_>, message: String) {
        match self.refusals.binary_search_by(|refused| compare(refused, write)) {
            Ok(position) => self.refusals[position].message = message,
            Err(position) => {
                self.refusals.insert(
                    position,
                    Refused {
                        database: write.database.into(),
                        relation: write.relation.into(),
                        command: write.command,
                        column: write.column.map(Into::into),
                        message,
                    },
                );
            }
        }
    }

    /// The message refusing `write`, or `None` when the role may make it.
    ///
    /// ```
    /// use pg2sqlite_runtime::{
    ///     statement_refusals::{StatementRefusals, Write},
    ///     write_guard::WriteCommand,
    /// };
    ///
    /// let total = Write {
    ///     database: "main",
    ///     relation: "orders",
    ///     command: WriteCommand::Update,
    ///     column: Some("total"),
    /// };
    /// let mut refusals = StatementRefusals::default();
    /// refusals.insert(total, "42501: permission denied for table orders".into());
    /// assert_eq!(
    ///     refusals.refusal(Write { relation: "Orders", column: Some("TOTAL"), ..total }),
    ///     Some("42501: permission denied for table orders"),
    /// );
    /// assert_eq!(refusals.refusal(Write { column: Some("note"), ..total }), None);
    /// assert_eq!(refusals.refusal(Write { database: "temp", ..total }), None);
    /// ```
    #[must_use]
    pub fn refusal(&self, write: Write<'_>) -> Option<&str> {
        self.refusals
            .binary_search_by(|refused| compare(refused, write))
            .ok()
            .map(|position| self.refusals[position].message.as_str())
    }

    /// Whether no write is refused.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.refusals.is_empty()
    }
}

/// How `refused` sorts against `write`, by database, relation, command and
/// column, each name without ASCII case.
fn compare(refused: &Refused, write: Write<'_>) -> Ordering {
    caseless(&refused.database, write.database)
        .then_with(|| caseless(&refused.relation, write.relation))
        .then(refused.command.cmp(&write.command))
        .then_with(|| {
            match (refused.column.as_deref(), write.column) {
                (Some(recorded), Some(assigned)) => caseless(recorded, assigned),
                (recorded, assigned) => recorded.is_some().cmp(&assigned.is_some()),
            }
        })
}

/// How `left` sorts against `right` with ASCII letters folded to lower case.
fn caseless(left: &str, right: &str) -> Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}
