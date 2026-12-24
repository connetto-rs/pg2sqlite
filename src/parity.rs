//! Replays rls-parity's row-level security cases on pg2sqlite's SQLite
//! replica, so each answer can be judged against PostgreSQL's recorded one
//! with [`Fixture::judge`](sql_traits::parity::Fixture::judge).
//!
//! [`replay`] needs a PostgreSQL 18 server. It runs the case's schema on an
//! empty database there, translates it once over the catalog the server
//! answers, loads the script on one replica per acting role the case's callers
//! name, seeds each as the table owner, and answers every probe on the replica
//! of its caller's acting role.
//!
//! `tests/it/test_parity_fixtures.rs` replays every embedded fixture on a
//! leased cluster and judges its answers.

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    rc::Rc,
    sync::Arc,
};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};

use diesel::{
    connection::SimpleConnection,
    deserialize::{self, FromSql},
    prelude::*,
    result::Error as DieselError,
    serialize::{self, IsNull, Output, ToSql},
    sql_types::{Binary, Bool, Integer, Nullable, Text},
    sqlite::{Sqlite, SqliteFunctionBehavior, SqliteType, SqliteValue},
};
use pg_diesel::PgDieselDatabase;
use pg2sqlite_runtime::statement_refusals::Authorizer;
use sql_traits::{
    errors::DeploymentError,
    parity::{Answer, Case, EngineAnswer, Table, identifier, text_of},
    structs::WrittenRelation,
    traits::{TableLike, TriggerLike, ViewLike},
};
use sqlparser::ast::{Ident, ObjectName, Statement, TableObject, TriggerPeriod};

use crate::{
    impls::translator_impls::view_writes::{output_names, resolve_view},
    postgres::Server,
    prelude::*,
};

/// One caller, row and statement to answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Probe<'a> {
    /// The name of one of the case's callers.
    pub caller: &'a str,
    /// The row, its table name and key joined by a colon, the key spelled as
    /// [`Table::row_key`] spells it.
    pub row: &'a str,
    /// The PostgreSQL statement the caller runs, as given.
    pub statement: &'a str,
}

/// The replica's run of a case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Replay {
    /// Why pg2sqlite refuses the schema, `None` when it translates it.
    pub refusal: Option<String>,
    /// One answer per probe, in the probes' order.
    pub answers: Vec<EngineAnswer>,
}

/// Why a case cannot be replayed.
#[derive(Debug, thiserror::Error)]
pub enum ParityError {
    /// SQLite cannot open an in-memory database.
    #[error("Cannot open the replica of {role}")]
    Connection {
        /// The acting role.
        role: String,
        /// The cause.
        #[source]
        source: diesel::ConnectionError,
    },
    /// SQLite refuses a statement that builds or seeds a replica, or that
    /// registers its functions.
    #[error("{action} on the replica of {role}")]
    Database {
        /// The acting role.
        role: String,
        /// What the replica was doing.
        action: String,
        /// The cause.
        #[source]
        source: DieselError,
    },
    /// The PostgreSQL server fails other than by refusing a statement of the
    /// schema.
    #[error("Cannot run the schema on the PostgreSQL server")]
    Server(#[source] Box<Error>),
    /// pg2sqlite refuses the seed.
    #[error("Cannot translate the seed")]
    Seed(#[source] Box<Error>),
    /// pg2sqlite has no stored form for a caller's setting.
    #[error("Cannot build the replica of {role}")]
    Translation {
        /// The acting role.
        role: String,
        /// The cause.
        #[source]
        source: Box<Error>,
    },
    /// A seed statement inserts into something other than a named table.
    #[error("The seed must insert into a named table: {0}")]
    SeedTarget(String),
    /// A probe names a caller the case does not declare.
    #[error("No caller is named {0}")]
    UnknownCaller(String),
    /// A probe's row names no table the case declares.
    #[error("Row {0} names no declared table")]
    UnknownTable(String),
    /// A write probes a measured view whose key the replica cannot trace to
    /// columns of the table the write lands on, so it cannot name the rows
    /// the write changes.
    #[error("Cannot name the rows a write through view {view} changes")]
    UntracedView {
        /// The measured view.
        view: String,
        /// Why its key reaches no column of that table.
        #[source]
        reason: UntracedKey,
    },
    /// The case declares no caller, so it has no deployment.
    #[error(transparent)]
    Deployment(#[from] DeploymentError),
}

/// Why the key of a measured view reaches no column of the table a write
/// through the view lands on.
#[derive(Debug, thiserror::Error)]
pub enum UntracedKey {
    /// The view outputs no column of the key's name.
    #[error("the view outputs no column {0}")]
    MissingColumn(String),
    /// An `INSTEAD OF` trigger of the schema takes the write for a view the
    /// write passes through, writing whatever its function writes.
    #[error("an INSTEAD OF trigger takes the write for view {0}")]
    TakenByTrigger(String),
    /// A view the write passes through is not automatically updatable.
    #[error("view {0} is not automatically updatable")]
    NotUpdatable(String),
    /// The key column computes its value from the relation a view reads.
    #[error("key column {0} computes its value")]
    Computed(String),
    /// Resolving a view the write passes through against the schema failed.
    #[error(transparent)]
    Lookup(#[from] Box<Error>),
}

/// The options a case translates its replica under: the case's deployment,
/// `case_acting_role` answering the role a connection acts as, UUIDs stored as
/// blobs and minted by `uuidv4`, the `rls_audit` table, `connetto_write_exempt`
/// marking the schema's and the seed's writes as the owner's,
/// `connetto_delivering` marking the seed as the server's rows, the `jsonb`
/// functions, and every setting the deployment declares answered by
/// `case_setting_N`, `N` counting the declarations from zero.
///
/// # Errors
///
/// Returns [`ParityError::Deployment`] when the case declares no caller.
pub fn case_options(case: &Case) -> Result<Pg2SqliteOptions, ParityError> {
    let deployment = case.config.deployment()?;
    let options = deployment.settings().iter().enumerate().fold(
        Pg2SqliteOptions::default()
            .with_runtime_role_function("case_acting_role")
            .with_uuid_representation(UuidRepresentation::Blob)
            .with_uuid_function_name("uuidv4")
            .with_rls_audit_table_name("rls_audit".to_owned())
            .with_rls_exemption_function("connetto_write_exempt")
            .with_delivery_function("connetto_delivering")
            .with_jsonb_functions(JsonbFunctions::new(
                "jsonb_canonical",
                "jsonb_text",
                "jsonb_order",
            )),
        |options, (index, setting)| {
            options.with_session_variable(SessionVariableMapping::new(
                setting.name(),
                format!("case_setting_{index}"),
            ))
        },
    );
    Ok(options.with_deployment(deployment))
}

/// Answer every probe on the replica of its caller's acting role, `owner`
/// being the options the schema and the probes translate under, whose runtime
/// role function each replica answers with its role. The seed translates as
/// the tables' owner.
///
/// The schema runs once on `server`, whose database is empty and whose
/// cluster holds none of the roles the schema creates. The caller drops what
/// it leaves there.
///
/// A read answers [`Answer::Visible`] or [`Answer::Hidden`] for the row, a
/// write [`Answer::Changed`], [`Answer::Skipped`] or [`Answer::Rejected`]
/// with the SQLSTATE that aborted it, [`Answer::Refused`] when pg2sqlite
/// refuses the statement or the schema, and [`Answer::Error`] when SQLite fails
/// to run it. A write runs in a savepoint that is rolled back, so every probe
/// sees the seeded rows.
///
/// # Errors
///
/// Returns a [`ParityError`] when the server fails, a replica cannot be built
/// or seeded, as when `owner` names no runtime role function, a probe names an
/// undeclared caller or table, or a write applies through a measured view whose
/// key the replica cannot trace to a published table.
pub fn replay(
    case: &Case,
    owner: &Pg2SqliteOptions,
    probes: &[Probe<'_>],
    server: &mut Server<'_>,
) -> Result<Replay, ParityError> {
    let mut prepared = replicas(case, owner, server)?;
    let mut measured = BTreeMap::new();
    let mut answers = Vec::with_capacity(probes.len());
    for probe in probes {
        let caller = case
            .config
            .callers
            .iter()
            .position(|caller| caller.name == probe.caller)
            .ok_or_else(|| ParityError::UnknownCaller(probe.caller.to_owned()))?;
        let (table, key) = probe
            .row
            .split_once(':')
            .and_then(|(table, key)| Some((case.table(table)?, key)))
            .ok_or_else(|| ParityError::UnknownTable(probe.row.to_owned()))?;
        let answer = match &mut prepared {
            Prepared::Refused(reason) => Answer::Refused(reason.clone()),
            Prepared::Ready(replicas) => {
                let replica = replicas
                    .get_mut(case.config.callers[caller].role.as_str())
                    .expect("every caller's role is an acting role, so it has a replica");
                match measured.entry((caller, table.name.as_str(), probe.statement)) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        entry.insert(replica.run(table, caller, probe.statement)?)
                    }
                }
                .answer(key)
            }
        };
        answers.push(EngineAnswer {
            caller: probe.caller.to_owned(),
            row: probe.row.to_owned(),
            statement: probe.statement.to_owned(),
            answer,
        });
    }
    let refusal = match prepared {
        Prepared::Ready(_) => None,
        Prepared::Refused(reason) => Some(reason),
    };
    Ok(Replay { refusal, answers })
}

/// The replica of each acting role `case` names, all loading the one script
/// its schema, run on `server`, translates to.
fn replicas<'c>(
    case: &'c Case,
    owner: &Pg2SqliteOptions,
    server: &mut Server<'_>,
) -> Result<Prepared<'c>, ParityError> {
    let translated = Pg2Sqlite::default()
        .sql(&case.schema)
        .and_then(|batch| batch.on_server(server).translate_with_catalog(owner));
    let (schema, report, manifest) = match translated {
        Ok(translated) => translated,
        Err(error @ (Error::Server(_) | Error::ServerRead(_))) => {
            return Err(ParityError::Server(Box::new(error)));
        }
        Err(error) => return Ok(Prepared::Refused(error.to_string())),
    };
    let seed = Pg2Sqlite::default()
        .sql(&case.seed)
        .and_then(|seed| {
            seed.translate_with_schema(&*schema, &owner.clone().without_runtime_role_function())
        })
        .map_err(|source| ParityError::Seed(Box::new(source)))?
        .into_vec();
    let manifest: Rc<[TableManifestEntry]> = manifest.tables.into();
    case.config
        .acting_roles()
        .into_iter()
        .map(|role| {
            Replica::create(case, owner, role, (&report.script, &manifest), (&schema, &seed))
                .map(|replica| (role, replica))
        })
        .collect::<Result<_, _>>()
        .map(Prepared::Ready)
}

/// The replica of each acting role, or why pg2sqlite refused the schema.
enum Prepared<'c> {
    Ready(BTreeMap<&'c str, Replica>),
    Refused(String),
}

/// What one statement did on a replica.
enum Measured {
    /// A read returned the rows of the probed table with these keys.
    Read(BTreeSet<String>),
    /// A write ran and changed the rows of the probed table with these keys.
    Applied(BTreeSet<String>),
    /// A write aborted with this SQLSTATE.
    Rejected(String),
    /// pg2sqlite refused the statement for this reason.
    Refused(String),
    /// SQLite failed to run the statement with this message.
    Failed(String),
}

impl Measured {
    /// The answer this measurement gives for the row with `key`.
    fn answer(&self, key: &str) -> Answer {
        match self {
            Self::Read(keys) if keys.contains(key) => Answer::Visible,
            Self::Read(_) => Answer::Hidden,
            Self::Applied(keys) if keys.contains(key) => Answer::Changed,
            Self::Applied(_) => Answer::Skipped,
            Self::Rejected(sqlstate) => Answer::Rejected(sqlstate.clone()),
            Self::Refused(reason) => Answer::Refused(reason.clone()),
            Self::Failed(message) => Answer::Error(message.clone()),
        }
    }
}

/// The caller each replica function answers for, whether the replica is
/// writing as the table owner, whether it is applying the seed as the
/// server's rows, and how many UUIDs the replica has minted.
struct Session {
    /// Each caller's settings, as the replica stores them.
    callers: Vec<BTreeMap<String, Stored>>,
    caller: AtomicUsize,
    exempt: AtomicBool,
    delivering: AtomicBool,
    minted: AtomicU64,
}

impl Session {
    /// The current caller's value of `setting` as the replica stores it,
    /// `NULL` when the caller sets none, as `current_setting(setting, true)`
    /// reads it.
    fn setting(&self, setting: &str) -> Option<Stored> {
        self.callers[self.caller.load(Ordering::Relaxed)].get(setting).cloned()
    }

    /// A fresh version 4 UUID as sixteen bytes, numbered from a counter so
    /// every run mints the same sequence.
    fn mint_uuid(&self) -> [u8; 16] {
        let number = self.minted.fetch_add(1, Ordering::Relaxed) + 1;
        let mut bytes = [0; 16];
        bytes[8..].copy_from_slice(&number.to_be_bytes());
        bytes[6] = 0x40;
        bytes[8] |= 0x80;
        bytes
    }
}

/// A value in whichever storage class SQLite holds it.
///
/// It crosses diesel as `Text`, a name only, since SQLite types each value
/// and not a function's result.
#[derive(Clone, Debug)]
enum Stored {
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl FromSql<Text, Sqlite> for Stored {
    fn from_sql(mut value: SqliteValue<'_, '_, '_>) -> deserialize::Result<Self> {
        Ok(match value.value_type() {
            Some(SqliteType::Long | SqliteType::Integer | SqliteType::SmallInt) => {
                Self::Integer(value.read_long())
            }
            Some(SqliteType::Double | SqliteType::Float) => Self::Real(value.read_double()),
            Some(SqliteType::Binary) => Self::Blob(value.read_blob().to_vec()),
            Some(SqliteType::Text) | None => Self::Text(value.read_text().to_owned()),
        })
    }
}

impl ToSql<Text, Sqlite> for Stored {
    fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, Sqlite>) -> serialize::Result {
        match self {
            Self::Integer(value) => out.set_value(*value),
            Self::Real(value) => out.set_value(*value),
            Self::Text(value) => out.set_value(value.as_str()),
            Self::Blob(value) => out.set_value(value.as_slice()),
        }
        Ok(IsNull::No)
    }
}

/// Each setting `owner` maps that `settings` sets, as the replica stores it,
/// which is what the paired function answers.
///
/// pg2sqlite's own conversion turns the case's text into the stored form, so
/// the replica runs it once per setting.
fn stored_settings(
    connection: &mut SqliteConnection,
    schema: &PgDieselDatabase,
    owner: &Pg2SqliteOptions,
    settings: &BTreeMap<String, String>,
    role: &str,
) -> Result<BTreeMap<String, Stored>, ParityError> {
    let mut stored = BTreeMap::new();
    for mapping in owner.get_session_variables() {
        let Some(text) = settings.get(&mapping.setting) else { continue };
        let answer = crate::impls::session_variable::paired_answer(mapping, text, schema, owner)
            .map_err(|source| {
                ParityError::Translation { role: role.to_owned(), source: Box::new(source) }
            })?;
        // The case's setting is runtime fixture data, as pg2sqlite converted
        // it.
        let value = diesel::select(diesel::dsl::sql::<Nullable<Text>>(&answer.to_string()))
            .get_result::<Option<Stored>>(connection)
            .map_err(|source| {
                ParityError::Database {
                    role: role.to_owned(),
                    action: format!("Storing {} as {answer}", mapping.setting),
                    source,
                }
            })?;
        if let Some(value) = value {
            stored.insert(mapping.setting.clone(), value);
        }
    }
    Ok(stored)
}

/// The temporary table [`track_changes`] fills, private so `table!` adds
/// nothing to the public API.
mod changes {
    diesel::table! {
        /// The logical table and key of every row a write changed.
        probe_changes (logical, key) {
            logical -> Text,
            key -> Text,
        }
    }
}

use changes::probe_changes;

/// One key a read returned.
#[derive(QueryableByName)]
struct KeyRow {
    #[diesel(sql_type = Text)]
    key: String,
}

struct Replica {
    /// The acting role the connection answers for.
    role: String,
    connection: SqliteConnection,
    session: Arc<Session>,
    schema: Rc<PgDieselDatabase>,
    options: Pg2SqliteOptions,
    /// How the replica stores each published table, read to spell its keys as
    /// text.
    manifest: Rc<[TableManifestEntry]>,
    /// Why the key of each measured view a write cannot be traced through
    /// reaches no column of the table the write lands on.
    untraced: BTreeMap<String, UntracedKey>,
    /// The authorizer refusing the statements the acting role lacks a
    /// privilege for, installed once the seed rows landed.
    authorizer: Authorizer,
}

impl Replica {
    /// Load `script`, which stores the tables of `manifest`, on a connection
    /// acting as `role`, and apply the translated `seed` to its published
    /// physical tables as the table owner, as PostgreSQL loads the seed.
    fn create(
        case: &Case,
        owner: &Pg2SqliteOptions,
        role: &str,
        (script, manifest): (&Script, &Rc<[TableManifestEntry]>),
        (schema, seed): (&Rc<PgDieselDatabase>, &[Statement]),
    ) -> Result<Self, ParityError> {
        let mut connection = SqliteConnection::establish(":memory:")
            .map_err(|source| ParityError::Connection { role: role.to_owned(), source })?;
        let callers = case
            .config
            .callers
            .iter()
            .map(|caller| stored_settings(&mut connection, schema, owner, &caller.settings, role))
            .collect::<Result<_, _>>()?;
        let session = Arc::new(Session {
            callers,
            caller: AtomicUsize::new(0),
            exempt: AtomicBool::new(true),
            delivering: AtomicBool::new(false),
            minted: AtomicU64::new(0),
        });
        let database = |action: String| {
            move |source| ParityError::Database { role: role.to_owned(), action, source }
        };
        register_functions(&mut connection, owner, role, &session)
            .map_err(database("Registering the replica functions".to_owned()))?;
        script
            .register_functions(&mut connection)
            .map_err(database("Registering the helper functions".to_owned()))?;
        for statement in script.iter() {
            connection
                .batch_execute(&format!("{statement};"))
                .map_err(database(format!("Applying {statement}")))?;
        }
        session.delivering.store(true, Ordering::Relaxed);
        for statement in seed {
            let mut statement = Cow::Borrowed(statement);
            if let Statement::Insert(insert) = &*statement {
                let TableObject::TableName(name) = &insert.table else {
                    return Err(ParityError::SeedTarget(statement.to_string()));
                };
                let logical = name.to_string();
                let Some(entry) =
                    manifest.iter().find(|entry| logical.trim_matches('"') == entry.logical)
                else {
                    continue;
                };
                let mut insert = insert.clone();
                insert.table = TableObject::TableName(ObjectName::from(vec![Ident::with_quote(
                    '"',
                    &entry.physical,
                )]));
                statement = Cow::Owned(Statement::Insert(insert));
            }
            // Seed statements describe runtime fixture schemas and retain
            // translated value conversions.
            connection
                .batch_execute(&format!("{statement};"))
                .map_err(database(format!("Seeding {statement}")))?;
        }
        session.delivering.store(false, Ordering::Relaxed);
        session.exempt.store(false, Ordering::Relaxed);
        let untraced = track_changes(&mut connection, &case.config.tables, schema, manifest)
            .map_err(database("Tracking the changed rows".to_owned()))?;
        let authorizer = Authorizer::load(&mut connection, role)
            .map_err(database("Reading the recorded refusals".to_owned()))?;
        authorizer.install(&mut connection);
        Ok(Self {
            role: role.to_owned(),
            connection,
            session,
            schema: Rc::clone(schema),
            options: owner.clone(),
            manifest: Rc::clone(manifest),
            untraced,
            authorizer,
        })
    }

    /// Run pg2sqlite's own translation of `statement` with the caller's session
    /// functions, a read collecting the keys of the `table` rows it returns and
    /// a write, rolled back, the keys of the rows of `table` it wrote.
    fn run(
        &mut self,
        table: &Table,
        caller: usize,
        statement: &str,
    ) -> Result<Measured, ParityError> {
        self.session.caller.store(caller, Ordering::Relaxed);
        let source = match Pg2Sqlite::default().sql(statement) {
            Ok(source) => source,
            Err(error) => return Ok(Measured::Refused(error.to_string())),
        };
        let reads = matches!(source.statements(), [Statement::Query(_)]);
        let translated = match source.translate_with_schema(&*self.schema, &self.options) {
            Ok(script) => {
                match script.register_functions(&mut self.connection) {
                    Ok(()) => script.into_vec(),
                    Err(source) => {
                        return Err(ParityError::Database {
                            role: self.role.clone(),
                            action: format!("Registering the helper functions of {statement}"),
                            source,
                        });
                    }
                }
            }
            Err(error) if reads => return Ok(Measured::Refused(error.to_string())),
            Err(error) => return Ok(refused_write(error.to_string())),
        };
        if reads {
            Ok(self.read(table, statement, translated))
        } else {
            self.write(table, &translated)
        }
    }

    /// Collect the keys of the `table` rows the one query `translated` holds
    /// returns.
    fn read(&mut self, table: &Table, statement: &str, translated: Vec<Statement>) -> Measured {
        let mut queries =
            translated.into_iter().filter(|translated| matches!(translated, Statement::Query(_)));
        let Some(query) = queries.next().filter(|_| queries.next().is_none()) else {
            return Measured::Failed(format!("{statement} did not translate to one query"));
        };
        let entry = self.manifest.iter().find(|entry| entry.logical == table.name);
        // The case supplies the statement at runtime, so only its text can wrap
        // it.
        match diesel::sql_query(format!(
            "SELECT {} AS key FROM ({query}) q",
            table.key_sql(|key| replica_text(entry, "q", key)),
        ))
        .load::<KeyRow>(&mut self.connection)
        {
            Ok(rows) => Measured::Read(rows.into_iter().map(|row| row.key).collect()),
            Err(error) => {
                let message = refusal_message(&self.authorizer, &error);
                let refusal = message.as_deref().and_then(postgres_error);
                Measured::Failed(
                    refusal
                        .map_or_else(|| error.to_string(), |refusal| refusal.message().to_owned()),
                )
            }
        }
    }

    /// Run the translated write in a savepoint that is rolled back, collecting
    /// the keys of the rows of `table` it wrote.
    fn write(&mut self, table: &Table, translated: &[Statement]) -> Result<Measured, ParityError> {
        let Self { role, connection, untraced, authorizer, .. } = self;
        let database = |action: &str| {
            let (role, action) = (role.clone(), action.to_owned());
            move |source| ParityError::Database { role, action, source }
        };
        connection.batch_execute("SAVEPOINT probe").map_err(database("Opening a savepoint"))?;
        let measured = (|| {
            for statement in translated {
                // The case's write is runtime fixture data, as pg2sqlite
                // translated it.
                if let Err(error) = connection.batch_execute(&format!("{statement};")) {
                    let message = refusal_message(authorizer, &error);
                    if let Some(refusal) = message.as_deref().and_then(postgres_error) {
                        return Measured::Rejected(refusal.sqlstate().to_string());
                    }
                    return Measured::Failed(error.to_string());
                }
            }
            match probe_changes::table
                .filter(probe_changes::logical.eq(&table.name))
                .select(probe_changes::key)
                .load::<String>(connection)
            {
                Ok(keys) => Measured::Applied(keys.into_iter().collect()),
                Err(error) => Measured::Failed(error.to_string()),
            }
        })();
        connection
            .batch_execute("ROLLBACK TO probe; RELEASE probe")
            .map_err(database("Rolling back a probe"))?;
        if let Measured::Applied(_) = measured
            && let Some((view, reason)) = untraced.remove_entry(&table.name)
        {
            return Err(ParityError::UntracedView { view, reason });
        }
        Ok(measured)
    }
}

/// The message `error` refuses a statement with, PostgreSQL's where
/// `authorizer` denied the statement and SQLite's otherwise. `None` for an
/// error the database did not report.
fn refusal_message(authorizer: &Authorizer, error: &DieselError) -> Option<String> {
    authorizer.refusal(error).or_else(|| {
        match error {
            DieselError::DatabaseError(_, information) => Some(information.message().to_owned()),
            _ => None,
        }
    })
}

/// Register on `connection` the functions `options` name: the runtime role
/// function answering `role`, each session variable's function answering the
/// current caller's setting as the replica stores it, the RLS exemption and the
/// delivery function, the UUID minter, the `jsonb` functions and collation, the
/// case folds and the regex matcher.
fn register_functions(
    connection: &mut SqliteConnection,
    options: &Pg2SqliteOptions,
    role: &str,
    session: &Arc<Session>,
) -> QueryResult<()> {
    let volatile = SqliteFunctionBehavior::empty();
    if let Some(name) = options.get_runtime_role_function() {
        let role = role.to_owned();
        connection
            .register_noarg_sql_function::<Text, _, _>(name, volatile, move || role.clone())?;
    }
    for mapping in options.get_session_variables() {
        let session = Arc::clone(session);
        let setting = mapping.setting.clone();
        connection.register_noarg_sql_function::<Nullable<Text>, _, _>(
            &mapping.sqlite_function,
            volatile,
            move || session.setting(&setting),
        )?;
    }
    // A function named by both options answers as the exemption, registered
    // last, so the schema still loads past the write guards.
    let delivery = options.get_delivery_function();
    let exemption = options.get_rls_exemption_function();
    register_flag(connection, delivery, session, |session| &session.delivering)?;
    register_flag(connection, exemption, session, |session| &session.exempt)?;
    if let Some(name) = options.get_uuid_function_name() {
        let minted = Arc::clone(session);
        if options.get_uuid_representation() == Some(UuidRepresentation::Blob) {
            connection.register_noarg_sql_function::<Binary, _, _>(name, volatile, move || {
                minted.mint_uuid().to_vec()
            })?;
        } else {
            connection.register_noarg_sql_function::<Text, _, _>(name, volatile, move || {
                hyphenated(&minted.mint_uuid())
            })?;
        }
    }
    if let Some(name) = options.get_server_derived_write_function() {
        let open = AtomicI32::new(0);
        connection.register_sql_function::<Integer, Integer, _, _, _>(
            name,
            volatile,
            move |step: i32| open.fetch_add(step, Ordering::Relaxed) + step,
        )?;
    }
    if let Some(functions) = options.get_jsonb_functions() {
        functions.register(connection)?;
    }
    if let Some(functions) = options.get_case_fold_functions() {
        functions.register(connection)?;
    }
    if let Some(functions) = options.get_regex_functions() {
        functions.register(connection)?;
    }
    Ok(())
}

/// Registers `function`, when the options name one, answering the `flag` of
/// `session`.
fn register_flag(
    connection: &mut SqliteConnection,
    function: Option<&str>,
    session: &Arc<Session>,
    flag: fn(&Session) -> &AtomicBool,
) -> QueryResult<()> {
    function.map_or(Ok(()), |function| {
        let session = Arc::clone(session);
        connection.register_noarg_sql_function::<Bool, _, _>(
            function,
            SqliteFunctionBehavior::empty(),
            move || flag(&session).load(Ordering::Relaxed),
        )
    })
}

/// A UUID's sixteen bytes in their canonical lowercase hyphenated form.
fn hyphenated(bytes: &[u8; 16]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    text
}

/// A write pg2sqlite refuses to translate, read as the SQLSTATE PostgreSQL
/// raises when the refusal is one of its errors.
fn refused_write(reason: String) -> Measured {
    match postgres_error(&reason).map(|error| error.sqlstate().to_string()) {
        Some(sqlstate) => Measured::Rejected(sqlstate),
        None => Measured::Refused(reason),
    }
}

/// Where the rows a write to a measured relation changes are stored on the
/// replica.
struct Landing<'m, 'n> {
    /// The published table the write lands on.
    entry: &'m TableManifestEntry,
    /// The column of that table holding each key column, by key column name.
    columns: BTreeMap<&'n str, &'n str>,
}

/// The published table a write to the measured relation `table` lands on,
/// which is the table itself or the table a measured view writes through
/// every view it reads, and `None` when the replica holds neither.
///
/// # Errors
///
/// Returns [`UntracedKey`] when a view's key reaches no column of the table
/// the write lands on.
fn landing<'m, 'n>(
    table: &'n Table,
    schema: &'n PgDieselDatabase,
    manifest: &'m [TableManifestEntry],
) -> Result<Option<Landing<'m, 'n>>, UntracedKey> {
    let published = |name: &str| manifest.iter().find(|entry| entry.logical == name);
    if let Some(entry) = published(&table.name) {
        let columns = table.key.iter().map(|key| (key.as_str(), key.as_str())).collect();
        return Ok(Some(Landing { entry, columns }));
    }
    let name = ObjectName::from(vec![Ident::with_quote('"', &table.name)]);
    let Some(mut view) = resolve_view(&name, schema).map_err(Box::new)? else { return Ok(None) };
    let names = output_names(view, schema).map_err(Box::new)?;
    let mut positions = table
        .key
        .iter()
        .map(|key| {
            names
                .iter()
                .position(|name| name.as_deref() == Some(key.as_str()))
                .ok_or_else(|| UntracedKey::MissingColumn(key.clone()))
        })
        .collect::<Result<Vec<usize>, _>>()?;
    let computed = |index: usize| UntracedKey::Computed(table.key[index].clone());
    loop {
        let view_name = || view.stored_view_name().into_owned();
        if view
            .triggers(schema)
            .any(|trigger| matches!(trigger.timing(), Some(TriggerPeriod::InsteadOf)))
        {
            return Err(UntracedKey::TakenByTrigger(view_name()));
        }
        let base = view.updatable_base(schema).map_err(Error::from).map_err(Box::new)?;
        let Some(base) = base else { return Err(UntracedKey::NotUpdatable(view_name())) };
        // A foreign table, like a table the acting role holds no privilege
        // on, is left off the replica and publishes nothing to watch.
        let (written, columns) = match base.relation {
            WrittenRelation::View { view: inner, columns, .. } => {
                for (index, position) in positions.iter_mut().enumerate() {
                    *position =
                        columns.get(*position).copied().flatten().ok_or_else(|| computed(index))?;
                }
                view = inner;
                continue;
            }
            WrittenRelation::Table { table: written, columns, .. }
            | WrittenRelation::ForeignTable { table: written, columns, .. } => (written, columns),
        };
        let columns = table
            .key
            .iter()
            .zip(positions)
            .enumerate()
            .map(|(index, (key, position))| {
                let column =
                    columns.get(position).copied().flatten().ok_or_else(|| computed(index))?;
                Ok::<_, UntracedKey>((key.as_str(), column.column_name()))
            })
            .collect::<Result<_, _>>()?;
        return Ok(published(written.table_name()).map(|entry| Landing { entry, columns }));
    }
}

/// Record in `probe_changes` the logical name and key of every row a statement
/// writes to each of `tables` that the replica publishes, a measured view's
/// rows being those of the table a write through it lands on, named under the
/// view's key. Answers why each measured view whose key reaches no column of
/// the table a write through it lands on goes unwatched.
fn track_changes(
    connection: &mut SqliteConnection,
    tables: &[Table],
    schema: &PgDieselDatabase,
    manifest: &[TableManifestEntry],
) -> QueryResult<BTreeMap<String, UntracedKey>> {
    connection.batch_execute(
        "CREATE TEMP TABLE probe_changes (logical TEXT NOT NULL, key TEXT NOT NULL)",
    )?;
    let mut untraced = BTreeMap::new();
    for (index, table) in tables.iter().enumerate() {
        let Landing { entry, columns } = match landing(table, schema, manifest) {
            Ok(Some(landing)) => landing,
            // A relation the translation omits has no physical counterpart to
            // watch.
            Ok(None) => continue,
            Err(reason) => {
                untraced.insert(table.name.clone(), reason);
                continue;
            }
        };
        let logical = format!("'{}'", table.name.replace('\'', "''"));
        let physical = identifier(&entry.physical);
        let key = |qualifier: &str| {
            table.key_sql(|key| replica_text(Some(entry), qualifier, columns[key]))
        };
        let old = format!("({logical}, {})", key("OLD"));
        let new = format!("({logical}, {})", key("NEW"));
        for (event, rows) in
            [("INSERT", new.clone()), ("UPDATE", format!("{old}, {new}")), ("DELETE", old)]
        {
            connection.batch_execute(&format!(
                "CREATE TEMP TRIGGER probe_{index}_{event} AFTER {event} ON main.{physical} \
                 BEGIN INSERT INTO probe_changes VALUES {rows}; END"
            ))?;
        }
    }
    Ok(untraced)
}

/// A replica column read through `qualifier` as the text PostgreSQL prints for
/// it, a UUID stored as sixteen bytes spelled in its canonical lowercase
/// hyphenated form.
fn replica_text(entry: Option<&TableManifestEntry>, qualifier: &str, column: &str) -> String {
    let stored_as_blob = entry.is_some_and(|entry| {
        entry
            .columns
            .iter()
            .any(|stored| stored.name == column && stored.storage == ColumnStorage::UuidBlob)
    });
    if !stored_as_blob {
        return text_of(qualifier, column);
    }
    let hex = format!("hex({qualifier}.{})", identifier(column));
    let groups: Vec<String> = [(1, 8), (9, 4), (13, 4), (17, 4), (21, 12)]
        .iter()
        .map(|(start, length)| format!("substr({hex}, {start}, {length})"))
        .collect();
    format!("lower({})", groups.join(" || '-' || "))
}
