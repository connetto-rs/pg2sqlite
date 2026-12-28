//! Translating a batch over the catalog of the PostgreSQL server it runs on.

use alloc::collections::BTreeMap;
#[cfg(feature = "parity")]
use alloc::rc::Rc;
use core::fmt;

use diesel::{
    Connection, ExpressionMethods, JoinOnDsl, NullableExpressionMethods, PgConnection, QueryDsl,
    RunQueryDsl,
    connection::{AnsiTransactionManager, SimpleConnection, TransactionManager},
    define_sql_function,
    sql_types::{Bool, Text},
};
use pg_diesel::{
    PgDieselDatabase,
    database::{PgDatabaseBuildError, PgDieselDatabaseBuilder, PgSharedObjects},
    v18::schema::pg_catalog::{pg_class::pg_class, pg_index::pg_index},
};
use sql_traits::structs::Deployment;
use sqlparser::ast::{Ident, Statement, Value};

use crate::{
    catalog::Ingestion,
    errors::Error,
    history::undone::Step,
    impls::translator_impls::statement::sets_search_path,
    manifest::TranslationManifest,
    options::Pg2SqliteOptions,
    pg2sqlite::{Pg2Sqlite, SourceStatement},
    script::Script,
    sqlstate::SqlState,
    warnings::TranslationReport,
};

/// A PostgreSQL database a batch runs on, and the schemas its catalog is
/// read from.
///
/// The batch's statements run on the database and stay there, so the caller
/// creates a database of its own for each translation and drops it
/// afterwards. The session keeps the role, time zone and settings the
/// translation leaves it in.
pub struct Server<'c> {
    connection: &'c mut PgConnection,
    schemas: Vec<String>,
}

impl fmt::Debug for Server<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Server").field("schemas", &self.schemas).finish_non_exhaustive()
    }
}

impl<'c> Server<'c> {
    /// The database `connection` is connected to, its catalog read from
    /// `schemas`.
    pub fn new<I, S>(connection: &'c mut PgConnection, schemas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self { connection, schemas: schemas.into_iter().map(Into::into).collect() }
    }
}

impl Pg2Sqlite {
    /// The translations of this batch over the catalog of `server`, which
    /// each run the batch on it.
    ///
    /// Each statement runs as its source text, under autocommit, after the
    /// refusals the local translation makes. The session first takes the
    /// schema owner role and the deployment's default time zone when the
    /// options name them. The catalog is read again before each statement
    /// whose translation reads it once a statement has run since the last
    /// read, in a `REPEATABLE READ READ ONLY` transaction of its own, or
    /// inside the batch's transaction block while one is open.
    #[must_use]
    pub fn on_server<'s, 'c>(&self, server: &'s mut Server<'c>) -> OnServer<'_, 's, 'c> {
        OnServer { batch: self, server }
    }
}

/// A batch to translate over the catalog of the server it runs on, which
/// [`Pg2Sqlite::on_server`] answers. Each method runs the batch on the
/// server once.
#[derive(Debug)]
pub struct OnServer<'t, 's, 'c> {
    batch: &'t Pg2Sqlite,
    server: &'s mut Server<'c>,
}

impl OnServer<'_, '_, '_> {
    /// What [`Pg2Sqlite::translate`] answers.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses a statement, if reading its
    /// catalog fails, or if translation fails.
    pub fn translate(self, options: &Pg2SqliteOptions) -> Result<Script, Error> {
        let Self { batch, server } = self;
        batch.translate_over(options, |options| ServerIngestor::open(server, options))
    }

    /// What [`Pg2Sqlite::translate_with_report`] answers.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses a statement, if reading its
    /// catalog fails, or if translation fails.
    pub fn translate_with_report(
        self,
        options: &Pg2SqliteOptions,
    ) -> Result<TranslationReport, Error> {
        let Self { batch, server } = self;
        batch.translate_with_report_over(options, None, |options| {
            ServerIngestor::open(server, options)
        })
    }

    /// What [`Pg2Sqlite::translate_with_manifest`] answers.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses a statement, if reading its
    /// catalog fails, or if translation fails.
    pub fn translate_with_manifest(
        self,
        options: &Pg2SqliteOptions,
    ) -> Result<(TranslationReport, TranslationManifest), Error> {
        let Self { batch, server } = self;
        batch.translate_with_manifest_over(options, |options| ServerIngestor::open(server, options))
    }

    /// The catalog the batch ends at beside what
    /// [`Self::translate_with_manifest`] answers.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses a statement, if reading its
    /// catalog fails, or if translation fails.
    #[cfg(feature = "parity")]
    pub(crate) fn translate_with_catalog(
        self,
        options: &Pg2SqliteOptions,
    ) -> Result<(Rc<PgDieselDatabase>, TranslationReport, TranslationManifest), Error> {
        let Self { batch, server } = self;
        batch.translate_with_catalog_over(options, |options| ServerIngestor::open(server, options))
    }

    /// What [`Pg2Sqlite::translate_to_sql`] answers.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses a statement, if reading its
    /// catalog fails, or if translation fails.
    pub fn translate_to_sql(self, options: &Pg2SqliteOptions) -> Result<Script<String>, Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            Ok(self.translate(options)?.map(|statement| statement.to_string()))
        })
    }

    /// What [`Pg2Sqlite::translation_manifest`] answers.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses a statement, if reading its
    /// catalog fails, or if translation fails.
    pub fn translation_manifest(
        self,
        options: &Pg2SqliteOptions,
    ) -> Result<TranslationManifest, Error> {
        let Self { batch, server } = self;
        crate::impls::stack_headroom::on_deep_stack(|| {
            batch
                .translation_manifest_here(options, |options| ServerIngestor::open(server, options))
        })
    }
}

/// A statement of the batch the server refuses, as PostgreSQL reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRefusal {
    sqlstate: SqlState,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
    statement: String,
    offset: usize,
}

impl ServerRefusal {
    /// The SQLSTATE the server reports.
    #[must_use]
    pub const fn sqlstate(&self) -> SqlState {
        self.sqlstate
    }

    /// The primary message the server reports.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The detail the server reports, when it gives one.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    /// The hint the server reports, when it gives one.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// The statement as written.
    #[must_use]
    pub fn statement(&self) -> &str {
        &self.statement
    }

    /// The byte offset of the statement in the text passed to the
    /// [`Pg2Sqlite::sql`] call that parsed it.
    #[must_use]
    pub const fn offset(&self) -> usize {
        self.offset
    }
}

impl fmt::Display for ServerRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PostgreSQL refuses the statement at byte {}, `{}`, with {}: {}",
            self.offset, self.statement, self.sqlstate, self.message
        )
    }
}

define_sql_function! {
    /// The name of the database the session is connected to.
    fn current_database() -> Text;
}

define_sql_function! {
    /// The value of the setting `name`.
    fn current_setting(name: Text) -> Text;
}

define_sql_function! {
    /// Sets `name` to `value`, for the transaction alone when `local`.
    fn set_config(name: Text, value: Text, local: Bool) -> Text;
}

define_sql_function! {
    /// `name` quoted where PostgreSQL needs it quoted to read it back as itself.
    fn quote_ident(name: Text) -> Text;
}

define_sql_function! {
    /// The relation `name` reaches on the search path, or `NULL` when none.
    fn to_regclass(name: Text) -> diesel::sql_types::Nullable<diesel::sql_types::Oid>;
}

/// The error `error` is, raised running `statement`.
fn refusal(error: diesel::result::Error, statement: SourceStatement<'_>) -> Error {
    if let diesel::result::Error::DatabaseError(_, information) = &error
        && let Some(sqlstate) = information.sqlstate()
    {
        return Error::ServerRefusal(Box::new(ServerRefusal {
            sqlstate,
            message: information.message().to_owned(),
            detail: information.details().map(str::to_owned),
            hint: information.hint().map(str::to_owned),
            statement: statement.text().to_owned(),
            offset: statement.offset(),
        }));
    }
    Error::Server(Box::new(error))
}

/// Whether a transaction block is open after `statement` runs, `open`
/// telling whether one was before.
fn open_after(statement: &Statement, open: bool) -> bool {
    match statement {
        Statement::StartTransaction { .. } => true,
        Statement::Commit { chain, .. } | Statement::Rollback { chain, savepoint: None } => {
            open && *chain
        }
        _ => open,
    }
}

/// Runs `statement` on `connection`, `open` telling whether a transaction
/// block is open before it. A statement opening or closing the block goes
/// through diesel's transaction manager, which then nests the catalog reads
/// of a snapshot in a savepoint of the block.
fn execute(
    connection: &mut PgConnection,
    statement: SourceStatement<'_>,
    open: bool,
) -> diesel::result::QueryResult<()> {
    match statement.statement() {
        Statement::StartTransaction { .. } if !open => {
            AnsiTransactionManager::begin_transaction_sql(connection, statement.text())
        }
        Statement::Commit { chain: false, .. } if open => {
            AnsiTransactionManager::commit_transaction(connection)
        }
        Statement::Rollback { chain: false, savepoint: None } if open => {
            AnsiTransactionManager::rollback_transaction(connection)
        }
        _ => connection.batch_execute(statement.text()),
    }
}

/// A server catalog held in memory, over which a batch queries and writes rows
/// with no server to run on.
pub(crate) struct HeldCatalog<'c>(pub(crate) &'c PgDieselDatabase);

impl Ingestion for HeldCatalog<'_> {
    type Catalog = PgDieselDatabase;

    fn applies(statement: &Statement) -> bool {
        sets_search_path(statement)
    }

    fn apply(self, statement: SourceStatement<'_>) -> Result<(Self, Option<Ident>), Error> {
        Err(Error::forward_refusal(format!(
            "`{}` is refused. `SET search_path` takes effect on a server alone, and a catalog \
             read from one resolves names on the search path it was read under. Qualify the \
             names, or read the catalog under that path.",
            statement.text()
        )))
    }

    fn snapshot(&mut self) -> Result<PgDieselDatabase, Error> {
        Ok(self.0.clone())
    }

    fn replayed(&mut self, _steps: &[Step<'_>]) -> Result<PgDieselDatabase, Error> {
        self.snapshot()
    }

    fn finish(self) -> Result<Option<PgDieselDatabase>, Error> {
        Ok(None)
    }
}

/// The batch running on a server, statement by statement.
///
/// Dropping it rolls back a transaction block the batch left open.
pub(crate) struct ServerIngestor<'s> {
    connection: &'s mut PgConnection,
    database: String,
    schemas: &'s [String],
    open: bool,
    /// The objects of the last snapshot, which the next one holds again where
    /// no statement changed them.
    shared: PgSharedObjects,
}

impl<'s> ServerIngestor<'s> {
    /// The batch about to run on `server`, its session taking the schema
    /// owner role and the deployment's default time zone `options` name.
    fn open(server: &'s mut Server<'_>, options: &Pg2SqliteOptions) -> Result<Self, Error> {
        let Server { connection, schemas } = server;
        let connection = &mut **connection;
        let database = diesel::select(current_database())
            .get_result(connection)
            .map_err(|error| Error::Server(Box::new(error)))?;
        // Diesel spells no `SET`.
        let role = options
            .get_schema_owner_role()
            .map(|role| format!("SET ROLE {};", Ident::with_quote('"', role)));
        let zone = options
            .get_deployment()
            .and_then(Deployment::default_time_zone)
            .map(|zone| format!("SET TIME ZONE {};", Value::SingleQuotedString(zone.to_owned())));
        let setup: String = role.into_iter().chain(zone).collect();
        if !setup.is_empty() {
            connection.batch_execute(&setup).map_err(|error| Error::Server(Box::new(error)))?;
        }
        Ok(Self { connection, database, schemas, open: false, shared: PgSharedObjects::default() })
    }

    /// The name of the newest index on `table`, quoted where PostgreSQL
    /// would quote it.
    fn newest_index(&mut self, table: &sqlparser::ast::ObjectName) -> Result<Ident, Error> {
        let (name, quoted): (String, bool) = pg_index::table
            .inner_join(pg_class::table.on(pg_class::oid.eq(pg_index::indexrelid)))
            .filter(pg_index::indrelid.nullable().eq(to_regclass(table.to_string())))
            .order(pg_class::oid.desc())
            .select((pg_class::relname, quote_ident(pg_class::relname).ne(pg_class::relname)))
            .first(self.connection)
            .map_err(|error| Error::Server(Box::new(error)))?;
        Ok(if quoted { Ident::with_quote('"', name) } else { Ident::new(name) })
    }
}

/// Runs `steps` on `connection`, inside a transaction the caller rolls back.
fn replay(connection: &mut PgConnection, steps: &[Step<'_>]) -> diesel::result::QueryResult<()> {
    let mut paths = BTreeMap::new();
    for step in steps {
        match step {
            Step::Run(replayed) => {
                let run =
                    connection.transaction(|connection| connection.batch_execute(&replayed.text()));
                match run {
                    Ok(()) | Err(diesel::result::Error::DatabaseError(..)) => {}
                    Err(error) => return Err(error),
                }
            }
            Step::KeepPath(slot) => {
                let path: String =
                    diesel::select(current_setting("search_path")).get_result(connection)?;
                paths.insert(*slot, path);
            }
            Step::RestorePath(slot) => {
                if let Some(path) = paths.get(slot) {
                    diesel::select(set_config("search_path", path, false)).execute(connection)?;
                }
            }
        }
    }
    Ok(())
}

impl Drop for ServerIngestor<'_> {
    fn drop(&mut self) {
        if self.open {
            // The error the batch stopped on is the one reported.
            let _ = AnsiTransactionManager::rollback_transaction(self.connection);
        }
    }
}

impl Ingestion for ServerIngestor<'_> {
    type Catalog = PgDieselDatabase;

    fn applies(_statement: &Statement) -> bool {
        true
    }

    fn apply(mut self, statement: SourceStatement<'_>) -> Result<(Self, Option<Ident>), Error> {
        execute(self.connection, statement, self.open)
            .map_err(|error| refusal(error, statement))?;
        self.open = open_after(statement.statement(), self.open);
        let name = match statement.statement() {
            Statement::CreateIndex(create_index) if create_index.name.is_none() => {
                Some(self.newest_index(&create_index.table_name)?)
            }
            _ => None,
        };
        Ok((self, name))
    }

    fn snapshot(&mut self) -> Result<PgDieselDatabase, Error> {
        let Self { connection, database, schemas, open, shared } = self;
        let mut read = |connection: &mut PgConnection| {
            PgDieselDatabaseBuilder::default()
                .connection(connection)
                .catalog(&*database)
                .schemas(schemas.iter())
                .read_shared(shared)
        };
        let database = if *open {
            read(connection)
        } else {
            connection.build_transaction().repeatable_read().read_only().run(read)
        };
        database.map_err(|error: PgDatabaseBuildError| Error::ServerRead(Box::new(error)))
    }

    fn replayed(&mut self, steps: &[Step<'_>]) -> Result<PgDieselDatabase, Error> {
        let server = |error| Error::Server(Box::new(error));
        AnsiTransactionManager::begin_transaction(self.connection).map_err(server)?;
        // The next snapshot shares nothing with objects the rollback undoes.
        let shared = core::mem::take(&mut self.shared);
        let open = core::mem::replace(&mut self.open, true);
        let replayed =
            replay(self.connection, steps).map_err(server).and_then(|()| self.snapshot());
        self.shared = shared;
        self.open = open;
        AnsiTransactionManager::rollback_transaction(self.connection).map_err(server)?;
        replayed
    }

    fn finish(mut self) -> Result<Option<PgDieselDatabase>, Error> {
        if self.open {
            AnsiTransactionManager::rollback_transaction(self.connection)
                .map_err(|error| Error::Server(Box::new(error)))?;
            self.open = false;
            return self.snapshot().map(Some);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{
        ptr,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::env;

    use diesel::{Connection, connection::InstrumentationEvent};
    use pg_diesel::{model_metadata::PgTable, test_support::Pool};
    use sql_traits::traits::{DatabaseLike, TableLike};

    use super::*;

    /// The table `name` of `database`.
    fn table<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database PgTable {
        database.tables().find(|table| table.table_name() == name).expect("the table is read")
    }

    #[test]
    fn snapshots_hold_a_table_no_statement_changed_once() {
        let pool = Pool::from_env(env::temp_dir()).expect("the pool opens");
        let lease = pool.lease().expect("a cluster is leased");
        let database = lease.create_database().expect("a database is created");
        let mut connection = database.connect().expect("the database accepts a connection");
        connection
            .batch_execute("CREATE TABLE kept (id int); CREATE TABLE altered (id int);")
            .expect("the tables are created");
        let mut server = Server::new(&mut connection, ["public"]);
        let mut ingestor = ServerIngestor::open(&mut server, &Pg2SqliteOptions::default())
            .expect("the batch starts");

        let first = ingestor.snapshot().expect("the first snapshot is read");
        ingestor
            .connection
            .batch_execute("ALTER TABLE altered ADD COLUMN note text;")
            .expect("the table changes");
        let second = ingestor.snapshot().expect("the second snapshot is read");

        assert!(ptr::eq(table(&first, "kept"), table(&second, "kept")));
        let columns = |database| {
            table(database, "altered").columns(database).expect("the table is held").count()
        };
        assert_eq!((columns(&first), columns(&second)), (1, 2));
    }

    #[test]
    fn a_snapshot_reads_unchanged_built_in_rows_once() {
        let pool = Pool::from_env(env::temp_dir()).expect("the pool opens");
        let lease = pool.lease().expect("a cluster is leased");
        let database = lease.create_database().expect("a database is created");
        let mut connection = database.connect().expect("the database accepts a connection");
        let mut server = Server::new(&mut connection, ["public"]);
        let mut ingestor = ServerIngestor::open(&mut server, &Pg2SqliteOptions::default())
            .expect("the batch starts");
        ingestor.snapshot().expect("the first snapshot is read");
        let queries = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&queries);
        ingestor.connection.set_instrumentation(move |event: InstrumentationEvent<'_>| {
            if matches!(event, InstrumentationEvent::StartQuery { .. }) {
                counted.fetch_add(1, Ordering::Relaxed);
            }
        });

        ingestor.snapshot().expect("the second snapshot is read");
        let beside_held = queries.swap(0, Ordering::Relaxed);
        ingestor.shared = PgSharedObjects::default();
        ingestor.snapshot().expect("the third snapshot is read");
        let beside_none = queries.load(Ordering::Relaxed);

        assert!(
            beside_held < beside_none,
            "{beside_held} queries, {beside_none} without held rows"
        );
    }

    #[test]
    fn a_snapshot_over_a_closed_connection_is_a_failed_read() {
        let pool = Pool::from_env(env::temp_dir()).expect("the pool opens");
        let lease = pool.lease().expect("a cluster is leased");
        let database = lease.create_database().expect("a database is created");
        let mut connection = database.connect().expect("the database accepts a connection");
        let mut server = Server::new(&mut connection, ["public"]);
        let mut ingestor = ServerIngestor::open(&mut server, &Pg2SqliteOptions::default())
            .expect("the batch starts");
        ingestor
            .connection
            .batch_execute("SELECT pg_terminate_backend(pg_backend_pid())")
            .expect_err("the server closes the connection");

        assert!(matches!(ingestor.snapshot(), Err(Error::ServerRead(_))));
    }
}
