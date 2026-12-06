//! The authorizer refusing a write before SQLite reads a row.

use std::sync::{Arc, Mutex, PoisonError};

use diesel::{
    prelude::*,
    result::Error,
    sqlite::{AuthorizerContext, AuthorizerDecision, SqliteConnection, authorizer},
};
use pg2sqlite_runtime::{
    statement_refusals::{StatementRefusals, TABLE, Write},
    write_guard::WriteCommand,
};

diesel::table! {
    /// The refusals a translation records, [`TABLE`].
    pg2sqlite_statement_refusals (id) {
        id -> Integer,
        database_name -> Text,
        relation -> Text,
        command -> Text,
        column_name -> Nullable<Text>,
        message -> Text,
    }
}

diesel::table! {
    /// The schema table SQLite lists every database object in.
    sqlite_schema (name) {
        #[sql_name = "type"]
        kind -> Text,
        name -> Text,
    }
}

/// The message SQLite answers a statement its authorizer denied with.
const NOT_AUTHORIZED: &str = "not authorized";

/// The refusals recorded on `connection`, none when no translation recorded
/// any.
///
/// # Errors
///
/// The error SQLite answers reading them.
fn recorded(connection: &mut SqliteConnection) -> QueryResult<StatementRefusals> {
    let tables = sqlite_schema::table
        .filter(sqlite_schema::kind.eq("table").and(sqlite_schema::name.eq(TABLE)))
        .count()
        .get_result::<i64>(connection)?;
    let mut refusals = StatementRefusals::default();
    if tables == 0 {
        return Ok(refusals);
    }
    let rows: Vec<(String, String, String, Option<String>, String)> =
        pg2sqlite_statement_refusals::table
            .select((
                pg2sqlite_statement_refusals::database_name,
                pg2sqlite_statement_refusals::relation,
                pg2sqlite_statement_refusals::command,
                pg2sqlite_statement_refusals::column_name,
                pg2sqlite_statement_refusals::message,
            ))
            .load(connection)?;
    for (database, relation, command, column, message) in rows {
        let Some(command) = WriteCommand::from_keyword(&command) else { continue };
        let write =
            Write { database: &database, relation: &relation, command, column: column.as_deref() };
        refusals.insert(write, message);
    }
    Ok(refusals)
}

/// The SQLite authorizer of one connection, refusing while SQLite prepares it
/// a statement the replica's [`StatementRefusals`] refuse.
///
/// SQLite's authorizer sees each relation a statement writes and each column
/// an `UPDATE` assigns before any row. SQLite does not tell it which columns
/// an `INSERT` fills, so an insert is refused here only when the role may
/// insert into no column, and the row triggers refuse a column it may not
/// fill.
///
/// It judges only what a statement writes itself, never what a trigger it
/// fires writes, which the replica's triggers judge as the role the trigger
/// runs as. SQLite reports a denied statement as `not authorized`, and
/// [`Self::refusal`] answers the message PostgreSQL refuses it with.
///
/// It holds the refusals recorded when it was loaded, so a connection loads it
/// again after running a translation that changes a relation or a grant. The
/// writes a deployment applies past the replica's guards, the rows the server
/// already accepted, run with the authorizer removed through
/// `SqliteConnection::remove_authorizer` and installed again after them.
/// Installing it prepares every statement again, so a statement prepared while
/// it was removed is judged when it runs next.
#[derive(Debug)]
pub struct Authorizer {
    refusals: Arc<StatementRefusals>,
    /// The message refusing the statement last denied on the connection.
    refused: Arc<Mutex<Option<String>>>,
}

impl Authorizer {
    /// The authorizer enforcing `refusals`.
    #[must_use]
    pub fn new(refusals: StatementRefusals) -> Self {
        Self { refusals: Arc::new(refusals), refused: Arc::default() }
    }

    /// The authorizer enforcing the refusals recorded on `connection`, in the
    /// table [`TABLE`] names.
    ///
    /// # Errors
    ///
    /// The error SQLite answers reading them.
    pub fn load(connection: &mut SqliteConnection) -> QueryResult<Self> {
        recorded(connection).map(Self::new)
    }

    /// Installs the authorizer on `connection`, replacing the one it had, and
    /// removes that one when nothing is refused.
    pub fn install(&self, connection: &mut SqliteConnection) {
        if self.refusals.is_empty() {
            connection.remove_authorizer();
            return;
        }
        let refusals = Arc::clone(&self.refusals);
        let refused = Arc::clone(&self.refused);
        connection.on_authorize(move |context| {
            let Some(write) = written(&context) else {
                return AuthorizerDecision::Allow;
            };
            match refusals.refusal(write) {
                Some(message) => {
                    *refused.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(message.to_owned());
                    AuthorizerDecision::Deny
                }
                None => AuthorizerDecision::Allow,
            }
        });
    }

    /// The message PostgreSQL refuses the statement `error` reports with, when
    /// the authorizer denied it, or `None` for any other error. The message is
    /// taken, so a second call on the same error answers `None`.
    #[must_use]
    pub fn refusal(&self, error: &Error) -> Option<String> {
        match error {
            Error::DatabaseError(_, information) if information.message() == NOT_AUTHORIZED => {
                self.refused.lock().unwrap_or_else(PoisonError::into_inner).take()
            }
            _ => None,
        }
    }
}

/// The write a statement makes itself, outside any trigger.
fn written<'a>(context: &AuthorizerContext<'a>) -> Option<Write<'a>> {
    let (relation, database, accessor, command, column) = match *context {
        AuthorizerContext::Insert(authorizer::Insert { table, database, accessor, .. }) => {
            (table, database, accessor, WriteCommand::Insert, None)
        }
        AuthorizerContext::Update(authorizer::Update {
            table, column, database, accessor, ..
        }) => (table, database, accessor, WriteCommand::Update, column),
        AuthorizerContext::Delete(authorizer::Delete { table, database, accessor, .. }) => {
            (table, database, accessor, WriteCommand::Delete, None)
        }
        _ => return None,
    };
    if accessor.is_some() {
        return None;
    }
    Some(Write { database: database?, relation: relation?, command, column })
}
