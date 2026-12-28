//! A real PostgreSQL to check the suite's inputs against.
//! The translator's guarantee is that SQLite accepts its output, which says
//! nothing about the input being valid PostgreSQL. A fixture PostgreSQL refuses
//! can therefore sit in the tree and stay green. These helpers make the other
//! engine available so that a test can say what PostgreSQL does rather than
//! assume it, on PostgreSQL 18 clusters leased from `pg_diesel`'s pool.

use core::{cell::Cell, marker::PhantomData, num::NonZeroUsize};
use std::{path::PathBuf, sync::LazyLock};

use diesel::{
    connection::SimpleConnection,
    declare_sql_function,
    prelude::*,
    sql_types::{Bool, Text},
};
use pg_diesel::{
    PgDieselDatabase,
    database::{PgCatalogRows, PgDieselDatabaseBuilder},
    test_support::{CLUSTERS_VARIABLE, ClusterSource, DIR_VARIABLE, Lease, Pool},
};

/// The clusters every test reaching PostgreSQL leases from, two per test
/// thread. A test holding one cluster as its witness takes a second while
/// [`super::catalogs::BothCatalogs`] runs its batch on the server, so one
/// cluster per thread lets every thread hold one and wait for another until
/// the lease times out. A slot's cluster starts only when a lease takes it.
///
/// # Panics
///
/// Panics when `PG_DIESEL_TESTDB_CLUSTERS` is no integer or names fewer
/// clusters than two per test thread.
pub static POOL: LazyLock<Pool> = LazyLock::new(|| {
    let needed = test_threads().saturating_mul(CLUSTERS_PER_TEST);
    let size = match std::env::var(CLUSTERS_VARIABLE) {
        Ok(value) => {
            let size: NonZeroUsize = value
                .parse()
                .unwrap_or_else(|_| panic!("{CLUSTERS_VARIABLE}={value} is no positive integer"));
            assert!(
                size >= needed,
                "{CLUSTERS_VARIABLE}={size} leaves a test thread waiting on a cluster held by a \
                 thread waiting in turn, since a test takes up to two at once. Set it to at least \
                 {needed}, twice the test threads, or lower the test threads"
            );
            size
        }
        Err(_) => needed,
    };
    let dir = std::env::var_os(DIR_VARIABLE).map_or_else(std::env::temp_dir, PathBuf::from);
    Pool::new(ClusterSource::from_env(), dir, size)
});

/// The threads libtest runs tests on, from `--test-threads`, else
/// `RUST_TEST_THREADS`, else the available parallelism.
fn test_threads() -> NonZeroUsize {
    let arguments: Vec<String> = std::env::args().collect();
    let flag = arguments.iter().enumerate().find_map(|(index, argument)| {
        if argument == "--test-threads" {
            arguments.get(index + 1).cloned()
        } else {
            argument.strip_prefix("--test-threads=").map(str::to_owned)
        }
    });
    flag.or_else(|| std::env::var("RUST_TEST_THREADS").ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN))
}

/// What the fixtures assume a deployment has already provided.
///
/// The roles are named by `TO <role>` clauses in policies, and
/// `current_app_user` is the function this project's own documentation tells a
/// deployment to map `current_setting('app.user_id')` onto. `uuidv7` and
/// `uuidv4` are `pg_catalog` functions from PostgreSQL 18, so the server
/// provides them.
pub const PRELUDE: &str = "
CREATE FUNCTION current_app_user() RETURNS uuid LANGUAGE sql STABLE
    AS $$ SELECT current_setting('app.user_id', true)::uuid $$;
CREATE FUNCTION current_app_username() RETURNS text LANGUAGE sql STABLE
    AS $$ SELECT current_setting('app.username', true) $$;
";

/// Roles the policies and grants name, created on each leased cluster, where
/// roles live.
const ROLES: [&str; 8] = [
    "app",
    "app_user",
    "authenticated",
    "anon",
    "alice",
    "bob",
    "privilege_group",
    "privilege_member",
];

/// A session setting has to exist before a one-argument `current_setting` reads
/// it, and a policy that reads one errors otherwise. A deployment sets this per
/// connection, so the harness does too.
pub const DEFAULT_SESSION_USER: &str = "11111111-1111-1111-1111-111111111111";

/// Additional setup for corpus-level tests, applied after [`PRELUDE`].
///
/// [`PRELUDE`] omits `uuid_generate_v4` because the fixtures do not need it,
/// but the corpus exercises it directly.
pub const CORPUS_PRELUDE: &str = "
CREATE FUNCTION uuid_generate_v4() RETURNS uuid LANGUAGE sql VOLATILE AS $$ SELECT gen_random_uuid() $$;
";

/// The most clusters one test holds at once, which [`POOL`] is sized by.
const CLUSTERS_PER_TEST: NonZeroUsize = NonZeroUsize::new(2).expect("two is positive");

thread_local! {
    /// How many clusters the test on this thread holds.
    static HELD: Cell<usize> = const { Cell::new(0) };
}

/// One of the clusters the test on this thread holds, given back on the
/// thread that took it.
struct Held(PhantomData<*const ()>);

impl Held {
    /// Counts one more cluster.
    ///
    /// # Panics
    ///
    /// Panics when the test already holds [`CLUSTERS_PER_TEST`], since tests
    /// holding more can leave every one of them waiting for another.
    fn one_more() -> Self {
        let held = HELD.get();
        assert!(
            held < CLUSTERS_PER_TEST.get(),
            "a test holding {held} clusters asks for another, and the pool has \
             {CLUSTERS_PER_TEST} for each"
        );
        HELD.set(held + 1);
        Self(PhantomData)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        HELD.set(HELD.get().saturating_sub(1));
    }
}

/// A connection to a database on a cluster leased for as long as the
/// connection lives. Dropping it resets the cluster, its databases and roles
/// included, and releases it.
pub struct ServerDatabase {
    /// The connection to the database, closed before the lease resets the
    /// cluster.
    connection: PgConnection,
    /// The database's name.
    name: String,
    /// The cluster holding the database.
    lease: Lease,
    /// The cluster's place among those its test holds.
    _held: Held,
}

impl ServerDatabase {
    /// An empty database, as the bootstrap superuser.
    ///
    /// # Panics
    ///
    /// Panics when the test already holds [`CLUSTERS_PER_TEST`], when no
    /// cluster comes free, or when the database cannot be made or reached.
    #[must_use]
    pub fn empty() -> Self {
        let held = Held::one_more();
        let lease = POOL.lease().expect("a cluster comes free");
        let (connection, name) = {
            let database = lease.create_database().expect("the database is created");
            (database.connect().expect("the database accepts"), database.name().to_owned())
        };
        Self { connection, name, lease, _held: held }
    }

    /// The connection to the database.
    pub fn connection(&mut self) -> &mut PgConnection {
        &mut self.connection
    }

    /// The catalog of the database read from `schemas` inside one
    /// `REPEATABLE READ READ ONLY` transaction.
    ///
    /// # Panics
    ///
    /// Panics when the catalog cannot be read.
    pub fn catalog<I, S>(&mut self, schemas: I) -> PgDieselDatabase
    where
        I: IntoIterator<Item = S>,
        S: ToString + AsRef<str>,
    {
        PgDieselDatabase::try_from(self.catalog_rows(schemas)).expect("the catalog assembles")
    }

    /// The rows [`catalog`](Self::catalog) assembles.
    ///
    /// # Panics
    ///
    /// Panics when the catalog cannot be read.
    pub fn catalog_rows<I, S>(&mut self, schemas: I) -> PgCatalogRows
    where
        I: IntoIterator<Item = S>,
        S: ToString + AsRef<str>,
    {
        let Self { connection, name, .. } = self;
        connection
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(|connection| {
                PgDieselDatabaseBuilder::default()
                    .connection(connection)
                    .catalog(name)
                    .schemas(schemas)
                    .fetch()
            })
            .expect("the catalog reads")
    }
}

/// The memberships among [`ROLES`] the fixtures assume, as the fixtures
/// declare them to `ParserDB`.
const MEMBERSHIPS: &str = "GRANT privilege_group TO privilege_member;";

/// A database of its own on a cluster carrying [`ROLES`] and [`MEMBERSHIPS`],
/// with [`PRELUDE`] applied and the session user set to
/// [`DEFAULT_SESSION_USER`].
///
/// # Panics
///
/// Panics when no cluster comes free, or the database cannot be made, or the
/// roles or the prelude are refused.
#[must_use]
pub fn fresh_database() -> ServerDatabase {
    let mut database = ServerDatabase::empty();
    let mut admin = database.lease.admin().expect("the cluster accepts its superuser");
    for role in ROLES {
        // `LOGIN` matters only for the roles a test connects as.
        admin
            .batch_execute(&format!("CREATE ROLE {role} LOGIN"))
            .unwrap_or_else(|error| panic!("create role {role}: {error}"));
    }
    admin.batch_execute(MEMBERSHIPS).expect("grant the memberships");
    database.connection.batch_execute(PRELUDE).expect("apply the prelude");
    set_session_user(&mut database.connection, DEFAULT_SESSION_USER);
    database
}

/// Applies a script through the simple query protocol, which is what a file of
/// several statements and dollar-quoted function bodies needs. The error is
/// returned rather than raised, since for most of these tests a refusal is the
/// measurement.
///
/// # Errors
///
/// Returns the error PostgreSQL raised.
pub fn apply(connection: &mut PgConnection, script: &str) -> QueryResult<()> {
    connection.batch_execute(script)
}

/// Runs each statement of `script` alone, so its transaction statements reach
/// as far as they are written to, where [`apply`] runs every statement of its
/// script in one implicit transaction.
///
/// # Errors
///
/// Returns the error PostgreSQL raised.
///
/// # Panics
///
/// Panics when `script` does not parse.
pub fn apply_each(connection: &mut PgConnection, script: &str) -> QueryResult<()> {
    let parsed = pg2sqlite::prelude::Pg2Sqlite::default().sql(script).expect("parse");
    parsed.source_statements().try_for_each(|statement| apply(connection, statement.text()))
}

/// Sets the session variable the policies read.
///
/// # Panics
///
/// Panics when the setting cannot be applied.
pub fn set_session_user(connection: &mut PgConnection, user: &str) {
    for name in ["app.user_id", "app.username"] {
        diesel::select(set_config(name, user, false))
            .execute(connection)
            .unwrap_or_else(|error| panic!("set {name}: {error}"));
    }
}

#[declare_sql_function]
extern "SQL" {
    /// PostgreSQL's `set_config`, which sets `name` to `value` for the session
    /// or, with `is_local`, the transaction.
    fn set_config(name: Text, value: Text, is_local: Bool) -> Text;
}

/// A [`fresh_database`] whose session runs in the `TimeZone` `zone`.
///
/// # Panics
///
/// Panics when the database cannot be made or PostgreSQL refuses the zone.
#[must_use]
pub fn fresh_database_in_zone(zone: &str) -> ServerDatabase {
    let mut database = fresh_database();
    diesel::select(set_config("TimeZone", zone, false))
        .execute(database.connection())
        .expect("set the session zone");
    database
}

/// What a step did, for a comparison between the engines.
///
/// A refusal compares as a refusal, since the two engines word their messages
/// differently and the wording is not the contract. Rows changed is not here on
/// purpose. SQLite does not count what an `INSTEAD OF` trigger writes, so every
/// accepted write through a view reports zero there while PostgreSQL reports
/// what it wrote. What compares is acceptance and what the storage holds after.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Accepted,
    Refused,
    Rows(Vec<String>),
    Count(i64),
}

impl Outcome {
    /// Reads a write's result as accepted or refused.
    pub fn of<T>(result: &QueryResult<T>) -> Self {
        match result {
            Ok(_) => Self::Accepted,
            Err(_) => Self::Refused,
        }
    }
}
