//! The emitted script, split by how long each statement's effect lasts.
//!
//! A SQLite database file keeps its schema, while pragmas and `TEMP` objects
//! are connection state lost on close, so the file part runs once and the
//! setup and connection parts on every open.

use sqlparser::ast::Statement;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::{Error, TranslationRefusal},
    initialization::InitializationPlan,
    traits::TemporalFunctions,
};

/// Why the connection part cannot be produced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionError {
    /// A replayed statement reads a relation the final schema no longer has.
    #[error("connection replay needs dropped relation `{relation}` at statement {statement}")]
    UnavailableRelation {
        /// The dropped relation.
        relation: String,
        /// The zero-based source statement position.
        statement: usize,
    },
    /// A replayed statement reads a column the final schema no longer has.
    #[error(
        "connection replay needs dropped column `{column}` of `{relation}` at statement {statement}"
    )]
    UnavailableColumn {
        /// The relation that held the column.
        relation: String,
        /// The dropped column.
        column: String,
        /// The zero-based source statement position.
        statement: usize,
    },
    /// Replay cannot preserve the source semantics.
    #[error(transparent)]
    Translation(#[from] TranslationRefusal),
}

/// Which newly created database files an initialization runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshFiles {
    /// The main database file.
    Main,
    /// The attached database file.
    Attached,
    /// Every database file the translation creates.
    Both,
}

/// A helper the replica runs as a table-valued function, its body a
/// translated statement unless `S` names another form.
pub type HelperFunction<S = Statement> = pg2sqlite_runtime::HelperFunction<S>;

/// A translation's statements, in parts run in field order.
///
/// Every connection runs [`setup`](Self::setup). The connection creating the
/// database then runs the full file initialization through
/// [`files`](Self::files) or [`initialize`](Self::initialize), and every
/// later connection runs [`connect`](Self::connect) instead. Every connection
/// registers [`functions`](Self::functions) before running any part.
///
/// After a chain of scripts translated with
/// [`translate_with_schema`](crate::pg2sqlite::Pg2Sqlite::translate_with_schema),
/// a later connection runs the `connect` of the newest one that may change a
/// relation, a grant, a policy, a role or a trigger, which recreates the
/// connection objects of the scripts before it too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script<S = Statement> {
    /// Connection pragmas, `PRAGMA case_sensitive_like = 1` whenever the
    /// script is not empty, so `LIKE` matches case as PostgreSQL does, and
    /// `PRAGMA foreign_keys = 1` when a table declares a foreign key, since
    /// SQLite enforces one only under that pragma.
    pub setup: Vec<S>,
    /// The source-ordered initialization of the newly created database files,
    /// with a prevalidated selection per newly created file.
    ///
    /// Under an acting role, the main file records the writes the role may
    /// not run once the last statement changing a relation or a grant ran,
    /// and `pg2sqlite_runtime::statement_refusals::Authorizer` refuses them
    /// while SQLite prepares them, before any row.
    pub files: InitializationPlan<S>,
    /// The committed `TEMP` objects and rows the source leaves behind,
    /// recreated on a connection to an existing database file.
    pub connection: Result<Vec<S>, ConnectionError>,
    /// The statements to run before every `COMMIT` of a transaction that
    /// writes the database, empty unless the source declares a `DEFERRABLE
    /// INITIALLY DEFERRED` constraint trigger.
    ///
    /// They run the checks such a trigger queued, against the rows as they
    /// stand, and fail with the trigger's own message on a violation, leaving
    /// the transaction open to roll back as PostgreSQL rolls it back. A
    /// `COMMIT` with a check still queued fails with `FOREIGN KEY constraint
    /// failed`, and so does an autocommit write that queues one, so writes to
    /// a table carrying such a trigger run inside a transaction. The script's
    /// own translated `COMMIT`s already run them.
    pub before_commit: Vec<S>,
    /// The helpers the script's statements call as table-valued functions,
    /// connection state every connection registers before running any part.
    pub functions: Vec<HelperFunction<S>>,
    /// The temporal functions the translation calls, which every connection
    /// registers before running any part, or `None` when the translation was
    /// not given any.
    pub temporal: Option<TemporalFunctions>,
}

impl<S> Script<S> {
    /// Whether no part holds a statement.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.setup.is_empty()
            && self.files.is_empty()
            && self.connection.as_ref().is_ok_and(Vec::is_empty)
    }

    /// The statements a connection creating the database runs, in order,
    /// every file initialized from scratch.
    pub fn iter(&self) -> impl Iterator<Item = &S> {
        self.setup.iter().chain(self.files.iter())
    }

    /// The statements a connection creating the selected fresh files runs, in
    /// source order.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Initialization`] when the selection needs source
    /// history the target file does not have, names a file the
    /// translation does not create, or picks one fresh file of a script
    /// translated against an earlier schema, which would hold none of that
    /// schema's objects.
    pub fn initialize(&self, files: FreshFiles) -> Result<impl Iterator<Item = &S>, Error> {
        let initialization = self.files.select(files)?;
        Ok(self.setup.iter().chain(initialization))
    }

    /// The statements a connection to an existing database file runs, in
    /// order.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connection`] when the connection part needs a
    /// relation or column the final schema dropped, would repeat a write
    /// to the database file, or needs a `TEMP` relation an earlier
    /// translation created.
    pub fn connect(&self) -> Result<impl Iterator<Item = &S>, Error> {
        let connection =
            self.connection.as_ref().map_err(|error| Error::Connection(error.clone()))?;
        Ok(self.setup.iter().chain(connection))
    }

    /// The statements a connection creating the database runs, in order,
    /// every file initialized from scratch.
    #[must_use]
    pub fn into_vec(self) -> Vec<S> {
        let mut statements = self.setup;
        statements.extend(self.files.into_statements());
        statements
    }

    /// Applies `f` to every statement, keeping each in its part.
    #[must_use]
    pub fn map<T>(self, mut f: impl FnMut(S) -> T) -> Script<T> {
        Script {
            setup: self.setup.into_iter().map(&mut f).collect(),
            files: self.files.map(&mut f),
            connection: self
                .connection
                .map(|statements| statements.into_iter().map(&mut f).collect()),
            before_commit: self.before_commit.into_iter().map(&mut f).collect(),
            functions: self
                .functions
                .into_iter()
                .map(|function| {
                    HelperFunction {
                        name: function.name,
                        parameters: function.parameters,
                        columns: function.columns,
                        body: f(function.body),
                    }
                })
                .collect(),
            temporal: self.temporal,
        }
    }
}

#[cfg(feature = "diesel")]
impl<S: core::fmt::Display> Script<S> {
    /// Registers every helper function on `connection`, with the temporal
    /// functions the translation calls, which a connection does before
    /// running any part of the script.
    ///
    /// # Errors
    ///
    /// The error SQLite answers when it refuses a registration.
    pub fn register_functions(
        &self,
        connection: &mut diesel::sqlite::SqliteConnection,
    ) -> diesel::QueryResult<()> {
        if let Some(temporal) = &self.temporal {
            temporal.register(connection)?;
        }
        self.functions.iter().try_for_each(|function| function.register(connection))
    }
}
