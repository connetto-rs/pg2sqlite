//! Parity for a call the role a trigger body runs as may not make, in an
//! invoker trigger a definer's write fires and in the definer body itself.
//!
//! PostgreSQL checks `EXECUTE` where a run first reaches the SQL making the
//! call, so a write that never fires the trigger, or a run taking a branch
//! that makes no call, goes through, and only the run reaching the call
//! raises `42501`.

use diesel::{prelude::*, result::Error as DieselError, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, SqlState, postgres_error};
use sqlstate::pg;

use crate::helpers::{
    acting::ActingAs,
    catalogs::BothCatalogs,
    deployment::{caller, deployment},
    postgres as postgres_harness,
};

mod schema {
    diesel::table! {
        procedures (id) {
            id -> Integer,
            status -> Text,
            performer -> Nullable<Text>,
        }
    }
    diesel::table! {
        stops (procedure_id) {
            procedure_id -> Integer,
            status -> Text,
        }
    }
}

use schema::{procedures, stops};

diesel::define_sql_function! {
    /// The signed-in user, `current_setting('app.user_id', true)` on PostgreSQL.
    fn owner_run_user() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

diesel::define_sql_function! {
    /// Whether the connection writes past the guards, as the seed does.
    fn owner_run_exempt() -> diesel::sql_types::Bool;
}

const WRITER: &str = "CREATE ROLE owner_run_writer;";

/// `require_caller_performer()` checks the caller only for a performer that
/// is set. `stop_procedure()`, owned by `owner_run_writer`, which may not
/// call `authz.user_id()`, writes the stopped status, or claims the
/// procedure for the caller.
const SCHEMA: &str = "
CREATE SCHEMA authz;
CREATE FUNCTION authz.user_id() RETURNS TEXT LANGUAGE sql STABLE
    AS $$ SELECT current_setting('app.user_id', true) $$;
REVOKE EXECUTE ON FUNCTION authz.user_id() FROM PUBLIC;
GRANT USAGE ON SCHEMA authz TO app, owner_run_writer;
GRANT EXECUTE ON FUNCTION authz.user_id() TO app;
CREATE TABLE procedures (id INTEGER PRIMARY KEY, status TEXT NOT NULL, performer TEXT);
CREATE TABLE stops (procedure_id INTEGER NOT NULL, status TEXT NOT NULL);
CREATE FUNCTION require_caller_performer() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.performer IS NULL THEN
        RETURN NEW;
    ELSIF NEW.performer IS DISTINCT FROM authz.user_id() THEN
        RAISE EXCEPTION 'not the caller' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
ALTER FUNCTION require_caller_performer() OWNER TO owner_run_writer;
CREATE TRIGGER procedures_performer BEFORE UPDATE OF performer, status ON procedures
    FOR EACH ROW WHEN (NEW.status IN ('in_progress', 'completed'))
    EXECUTE FUNCTION require_caller_performer();
CREATE FUNCTION stop_procedure() RETURNS TRIGGER LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN
    IF NEW.status = 'claimed' THEN
        UPDATE public.procedures SET performer = authz.user_id() WHERE id = NEW.procedure_id;
    ELSE
        UPDATE public.procedures SET status = NEW.status WHERE id = NEW.procedure_id;
    END IF;
    RETURN NEW;
END $$;
ALTER FUNCTION stop_procedure() OWNER TO owner_run_writer;
CREATE TRIGGER stops_stop AFTER INSERT ON stops
    FOR EACH ROW EXECUTE FUNCTION stop_procedure();
GRANT SELECT, INSERT ON stops TO app;
GRANT SELECT, UPDATE ON procedures TO app;
GRANT SELECT, UPDATE ON procedures TO owner_run_writer;
";

/// The procedures before any step, `(id, performer)`, each `planned`.
const SEEDED: [(i32, Option<&str>); 5] =
    [(1, None), (2, None), (3, Some("alice")), (4, Some("alice")), (5, Some("bob"))];

/// One write `app` makes with `alice` signed in.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// `INSERT INTO stops VALUES ($1, $2)`, which runs `stop_procedure()`.
    Stop(i32, &'static str),
    /// `UPDATE procedures SET status = $2 WHERE id = $1`.
    SetStatus(i32, &'static str),
}

/// What a step did: `None` when it went through, else the SQLSTATE and
/// message of the refusal.
type Answer = Option<(SqlState, String)>;

/// A row as the storage holds it, `(id, status, performer)`.
type Stored = (i32, String, Option<String>);

/// Writes the step runner twice, once per connection type, each reading its
/// refusal its own way.
macro_rules! run {
    ($connection:expr, $step:expr, $refusal:expr) => {
        match $step {
            Step::Stop(procedure, status) => {
                diesel::insert_into(stops::table)
                    .values((stops::procedure_id.eq(procedure), stops::status.eq(status)))
                    .execute($connection)
            }
            Step::SetStatus(procedure, status) => {
                diesel::update(procedures::table.filter(procedures::id.eq(procedure)))
                    .set(procedures::status.eq(status))
                    .execute($connection)
            }
        }
        .err()
        .map($refusal)
    };
}

fn seed<C: Connection>(connection: &mut C)
where
    diesel::dsl::Values<
        diesel::dsl::insert_into<procedures::table>,
        Vec<(
            diesel::dsl::Eq<procedures::id, i32>,
            diesel::dsl::Eq<procedures::status, &'static str>,
            diesel::dsl::Eq<procedures::performer, Option<&'static str>>,
        )>,
    >: diesel::query_dsl::methods::ExecuteDsl<C>,
{
    let rows: Vec<_> = SEEDED
        .iter()
        .map(|&(id, performer)| {
            (
                procedures::id.eq(id),
                procedures::status.eq("planned"),
                procedures::performer.eq(performer),
            )
        })
        .collect();
    diesel::insert_into(procedures::table).values(rows).execute(connection).expect("seed");
}

/// The schema on PostgreSQL, seeded as the superuser, then acting as `app`
/// with `alice` signed in.
fn source() -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database();
    let role = WRITER.trim_end_matches(';');
    let script = format!(
        "DO $$ BEGIN {role}; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END \
         $$;{SCHEMA}"
    );
    postgres_harness::apply(connection.connection(), &script)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
    seed(connection.connection());
    postgres_harness::set_session_user(connection.connection(), "alice");
    // Taking on another role is a session command the query DSL has no form
    // for.
    diesel::sql_query("SET ROLE app").execute(connection.connection()).expect("act as app");
    connection
}

/// The schema translated for `app`, seeded past the guards, then with
/// `alice` signed in.
fn replica() -> SqliteConnection {
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["app"], [caller("app.user_id", "text")]))
        .acting_as("app")
        .with_session_variable(SessionVariableMapping::new("app.user_id", "owner_run_user"))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("owner_run_exempt");
    let translated = BothCatalogs::default()
        .sql(&format!("CREATE ROLE app;{WRITER}{SCHEMA}"))
        .expect("parse")
        .translate_to_sql(&options)
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"))
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    owner_run_user_utils::register_nondeterministic_impl(&mut connection, || Some("alice"))
        .expect("register the signed-in user");
    owner_run_exempt_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the seed");
    for statement in &translated {
        diesel::connection::SimpleConnection::batch_execute(&mut connection, statement)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    seed(&mut connection);
    owner_run_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

/// Each step answers the same on both engines, and the procedures end the
/// same. A stop writing a status the trigger's `WHEN` rules out, and one
/// whose performer is unset, run the trigger's body as the writer without
/// reaching the call, and go through. A stop completing a performed
/// procedure, and a claim, reach the call as the writer and raise `42501`.
#[test]
fn a_call_the_running_role_may_not_make_raises_only_where_a_run_reaches_it() {
    let mut postgres = source();
    let mut sqlite = replica();
    let denied =
        Some((pg::INSUFFICIENT_PRIVILEGE, "permission denied for function user_id".into()));
    let not_the_caller = Some((pg::CHECK_VIOLATION, "not the caller".to_owned()));
    for (step, expected) in [
        (Step::Stop(1, "aborted"), None),
        (Step::Stop(2, "completed"), None),
        (Step::Stop(3, "completed"), denied.clone()),
        (Step::Stop(2, "claimed"), denied.clone()),
        (Step::SetStatus(4, "completed"), None),
        (Step::SetStatus(5, "completed"), not_the_caller),
    ] {
        let on_postgres: Answer = run!(postgres.connection(), step, |error: DieselError| {
            let DieselError::DatabaseError(_, information) = error else {
                panic!("{step:?} failed on PostgreSQL with {error}");
            };
            let sqlstate = information.sqlstate().expect("PostgreSQL reports a SQLSTATE");
            (sqlstate, information.message().to_owned())
        });
        let on_replica: Answer = run!(&mut sqlite, step, |error: DieselError| {
            let DieselError::DatabaseError(_, information) = error else {
                panic!("{step:?} failed on the replica with {error}");
            };
            let refusal = postgres_error(information.message())
                .unwrap_or_else(|| panic!("{:?} is no replica refusal", information.message()));
            (refusal.sqlstate(), refusal.message().to_owned())
        });
        assert_eq!(on_postgres, expected, "PostgreSQL under {step:?}");
        assert_eq!(on_replica, expected, "the replica under {step:?}");
    }
    // Reading the storage as its owner is a session command the query DSL
    // has no form for.
    diesel::sql_query("RESET ROLE").execute(postgres.connection()).expect("reset the role");
    let stored: Vec<Stored> = procedures::table
        .order(procedures::id)
        .load(postgres.connection())
        .expect("read PostgreSQL");
    let replicated: Vec<Stored> =
        procedures::table.order(procedures::id).load(&mut sqlite).expect("read the replica");
    assert_eq!(replicated, stored);
}
