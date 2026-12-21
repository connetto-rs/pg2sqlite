//! A real PostgreSQL to check the suite's inputs against.
//! The translator's guarantee is that SQLite accepts its output, which says
//! nothing about the input being valid PostgreSQL. A fixture PostgreSQL refuses
//! can therefore sit in the tree and stay green, which is what the permissions
//! fixture did for as long as it existed. These helpers make the other engine
//! available so that a test can say what PostgreSQL does rather than assume it.

use std::{
    process::Command,
    sync::{
        LazyLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use diesel::{
    connection::SimpleConnection,
    declare_sql_function,
    prelude::*,
    sql_types::{Bool, Text},
};
use parking_lot::Mutex;
use testcontainers::{Container, ImageExt, runners::SyncRunner};
use testcontainers_modules::postgres::Postgres;

/// Pinned rather than floating, so a new release cannot silently change what a
/// test measured.
pub const IMAGE_TAG: &str = "18-alpine";

/// What the fixtures assume a deployment has already provided.
///
/// The roles are named by `TO <role>` clauses in policies, and
/// `current_app_user` is the function this project's own documentation tells a
/// deployment to map `current_setting('app.user_id')` onto. `uuidv7` and
/// `uuidv4` are not here: they are `pg_catalog` functions from PostgreSQL 18,
/// which is the pin, so the server provides them.
pub const PRELUDE: &str = "
CREATE FUNCTION current_app_user() RETURNS uuid LANGUAGE sql STABLE
    AS $$ SELECT current_setting('app.user_id', true)::uuid $$;
CREATE FUNCTION current_app_username() RETURNS text LANGUAGE sql STABLE
    AS $$ SELECT current_setting('app.username', true) $$;
";

/// Roles the policies and grants name, created once for the cluster rather
/// than per database, which is where they live.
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

/// Marks every container this harness starts, and records the second it
/// started, so the sweep can tell one a killed run abandoned from one a
/// concurrent run is using right now.
pub const CONTAINER_LABEL: &str = "io.pg2sqlite.harness";
pub const STARTED_LABEL: &str = "io.pg2sqlite.harness.started";

/// How old a labelled container must be before the sweep removes it. Longer
/// than any test binary by a wide margin, because a sibling binary owns
/// containers this one must not touch.
const STALE_AFTER: Duration = Duration::from_hours(2);

/// The container lives as long as the test binary. One start per binary, since
/// starting it costs more than every case that uses it put together.
///
/// The container handle is not in [`SERVER`]: a `static` is never dropped, so
/// a handle kept there would never run the `Drop` that removes the container,
/// and every binary would leave one running with hundreds of `case_N`
/// databases for autovacuum to grind through. Nothing else removes it either;
/// testcontainers has no reaper. It lives in [`CONTAINER`], which
/// [`remove_container_at_exit`] empties when the process exits.
static SERVER: LazyLock<Server> = LazyLock::new(Server::start);

/// The running container, taken and dropped at process exit.
static CONTAINER: Mutex<Option<Container<Postgres>>> = Mutex::new(None);

struct Server {
    id: String,
    port: u16,
    next_database: AtomicU32,
}

unsafe extern "C" {
    /// libc. The callback is a plain `extern "C" fn` with no captures and
    /// touches only Rust-owned statics, so nothing is owned across the
    /// boundary in either direction and the pointer is valid for the whole
    /// process.
    fn atexit(callback: extern "C" fn()) -> i32;
}

/// Drops the container handle, which removes the container. Registered with
/// `atexit` because the test harness leaves through `process::exit`, which
/// runs no destructors; a normal finish, a failed test and a panic all pass
/// here. `SIGKILL` does not, which is what the sweep is for.
extern "C" fn remove_container_at_exit() {
    let handle = CONTAINER.lock().take();
    drop(handle);
}

/// Seconds since the epoch, or zero if the clock is behind it.
pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// Remove containers an earlier run abandoned.
///
/// Age is what makes removal safe: a container a sibling binary is using is
/// minutes old, never hours. A container whose stamp is missing or unreadable
/// comes from an older build of this harness and goes.
pub fn sweep_abandoned_containers() {
    let Ok(listed) = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("label={CONTAINER_LABEL}"),
            "--format",
            "{{.ID}} {{.Labels}}",
        ])
        .output()
    else {
        return;
    };
    let now = now_secs();
    for line in String::from_utf8_lossy(&listed.stdout).lines() {
        let Some((id, labels)) = line.split_once(' ') else {
            continue;
        };
        let started = labels
            .split(',')
            .find_map(|label| label.strip_prefix(STARTED_LABEL)?.strip_prefix('='))
            .and_then(|stamp| stamp.parse::<u64>().ok())
            .unwrap_or(0);
        if now.saturating_sub(started) < STALE_AFTER.as_secs() {
            continue;
        }
        let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
    }
}

impl Server {
    fn start() -> Self {
        sweep_abandoned_containers();
        let container = Postgres::default()
            .with_tag(IMAGE_TAG)
            .with_labels([
                (CONTAINER_LABEL, "postgres".to_owned()),
                (STARTED_LABEL, now_secs().to_string()),
            ])
            .start()
            .expect("start a PostgreSQL container");
        let id = container.id().to_owned();
        let port = container.get_host_port_ipv4(5432).expect("the mapped port");

        let mut admin = connect(port, "postgres");
        for role in ROLES {
            // A role is cluster-wide, so this runs once and every database sees
            // it. `LOGIN` matters only for the ones a test connects as.
            admin
                .batch_execute(&format!("CREATE ROLE {role} LOGIN"))
                .unwrap_or_else(|error| panic!("create role {role}: {error}"));
        }

        // Registered before the handle leaves this frame: if registration
        // fails, the panic unwinds `container` and removes it, instead of
        // leaving it in the static with nothing to drop it.
        // SAFETY: `remove_container_at_exit` is an `extern "C" fn` without
        // captures, valid for the life of the process, as `atexit` requires.
        // `start` runs once per process, so it is registered once.
        let registered = unsafe { atexit(remove_container_at_exit) };
        assert_eq!(registered, 0, "register the container removal at exit");
        *CONTAINER.lock() = Some(container);

        Self { id, port, next_database: AtomicU32::new(0) }
    }
}

/// The ID of this binary's container, for a test that checks its lifecycle.
#[allow(dead_code, reason = "used by the test_postgres_harness_lifecycle test binary alone")]
pub fn container_id() -> &'static str {
    &SERVER.id
}

fn connect(port: u16, database: &str) -> PgConnection {
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/{database}");
    PgConnection::establish(&url).expect("connect to the container")
}

/// A database of its own, carrying [`PRELUDE`], so one case cannot leave
/// anything behind for the next.
///
/// # Panics
///
/// Panics when the container will not start, or the database cannot be made.
pub fn fresh_database() -> PgConnection {
    let server = &*SERVER;
    let ordinal = server.next_database.fetch_add(1, Ordering::Relaxed);
    let name = format!("case_{ordinal}");

    let mut admin = connect(server.port, "postgres");
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .unwrap_or_else(|error| panic!("create database {name}: {error}"));

    let mut connection = connect(server.port, &name);
    connection.batch_execute(PRELUDE).expect("apply the prelude");
    set_session_user(&mut connection, DEFAULT_SESSION_USER);
    connection
}

/// Applies a script through the simple query protocol, which is what a file of
/// several statements and dollar-quoted function bodies needs. The error is
/// returned rather than raised, since for most of these tests a refusal is the
/// measurement.
///
/// # Errors
///
/// Returns what PostgreSQL said.
pub fn apply(connection: &mut PgConnection, script: &str) -> Result<(), String> {
    connection.batch_execute(script).map_err(|error| error.to_string())
}

/// Sets the session variable the policies read.
///
/// # Panics
///
/// Panics when the setting cannot be applied.
pub fn set_session_user(connection: &mut PgConnection, user: &str) {
    // A session setting is not something the query DSL can express.
    diesel::sql_query(format!("SET app.user_id = '{user}'"))
        .execute(connection)
        .expect("set the session user");
    diesel::sql_query(format!("SET app.username = '{user}'"))
        .execute(connection)
        .expect("set the session username");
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
pub fn fresh_database_in_zone(zone: &str) -> PgConnection {
    let mut connection = fresh_database();
    diesel::select(set_config("TimeZone", zone, false))
        .execute(&mut connection)
        .expect("set the session zone");
    connection
}

/// What a step did, for a comparison between the engines.
///
/// A refusal compares as a refusal, since the two engines word their messages
/// differently and the wording is not the contract. Rows changed is not here on
/// purpose: SQLite does not count what an `INSTEAD OF` trigger writes, so every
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

/// Additional setup for corpus-level tests, applied after the base prelude.
///
/// The base prelude omits `uuid_generate_v4` because the fixtures do not need
/// it, but the corpus exercises it directly.
pub const CORPUS_PRELUDE: &str = "
CREATE FUNCTION uuid_generate_v4() RETURNS uuid LANGUAGE sql VOLATILE AS $$ SELECT gen_random_uuid() $$;
";
