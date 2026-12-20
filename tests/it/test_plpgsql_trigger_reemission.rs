//! A trigger body resolves against the schema at the point each run happens.
//!
//! PostgreSQL resolves a PL/pgSQL body's names when a run reaches them, so a
//! relation created or a function replaced after the trigger changes what the
//! next run does. Each scenario below was measured on PostgreSQL 18.7.

use diesel::{
    Connection, QueryDsl, RunQueryDsl, SqliteConnection, connection::SimpleConnection,
    result::Error as DieselError,
};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SqlState, postgres_error};
use sqlstate::pg;

diesel::table! {
    audit (id) {
        id -> Integer,
        note -> Nullable<Text>,
    }
}

/// `docs`, `audit`, and an `AFTER INSERT` trigger on `docs` running `body`.
fn with_body(body: &str) -> String {
    format!(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, body TEXT);
         CREATE TABLE audit (id INTEGER, note TEXT);
         CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           {body}
           RETURN NEW;
         END $$;
         CREATE TRIGGER audit AFTER INSERT ON docs FOR EACH ROW EXECUTE FUNCTION audit();"
    )
}

/// The trigger's body copying `NEW.body` into `audit`.
const COPY_BODY: &str = "INSERT INTO audit (id, note) VALUES (NEW.id, NEW.body);";

/// The trigger's body writing into a table `later`.
const INTO_LATER: &str = "INSERT INTO later (id) VALUES (NEW.id);";

/// `source` translated as one batch and run on SQLite with its default flags.
fn replica(source: &str) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    let script = Pg2Sqlite::default()
        .sql(source)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("{error}"));
    script.register_functions(&mut connection).expect("register helper functions");
    connection.batch_execute(&script.into_vec().join(";\n")).unwrap();
    connection
}

fn run(connection: &mut SqliteConnection, sql: &str) -> Result<usize, DieselError> {
    diesel::sql_query(sql).execute(connection)
}

/// Asserts that `outcome` failed with `sqlstate` and `message`.
fn assert_refused(outcome: Result<usize, DieselError>, sqlstate: SqlState, message: &str) {
    let Err(DieselError::DatabaseError(_, information)) = outcome else {
        panic!("the statement answered {outcome:?}");
    };
    let refused = postgres_error(information.message())
        .unwrap_or_else(|| panic!("{:?} is no replica refusal", information.message()));
    assert_eq!((refused.sqlstate(), refused.message()), (sqlstate, message));
}

fn audited(connection: &mut SqliteConnection) -> Vec<(i32, Option<String>)> {
    audit::table.order(audit::id).load(connection).unwrap()
}

/// A relation the body names fails each run while no relation holds that
/// name, and resolves once a statement after the trigger creates it.
#[test]
fn a_relation_the_body_names_resolves_when_a_run_reaches_it() {
    let schema = with_body(INTO_LATER);
    let insert = "INSERT INTO docs (id, owner) VALUES (1, 'alice')";
    let mut connection = replica(&schema);
    assert_refused(
        run(&mut connection, insert),
        pg::UNDEFINED_TABLE,
        r#"relation "later" does not exist"#,
    );
    let mut connection = replica(&(schema + "CREATE TABLE later (id INTEGER);"));
    run(&mut connection, insert).unwrap();
}

/// A trigger runs the body its function holds when the run happens, with the
/// function replaced after the trigger was created.
#[test]
fn a_replaced_function_runs_its_new_body() {
    let replacement = "CREATE OR REPLACE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO audit (id, note) VALUES (NEW.id * 10, NEW.owner);
           RETURN NEW;
         END $$;";
    let schema = with_body(COPY_BODY);
    let mut connection = replica(&(schema.clone() + replacement));
    run(&mut connection, "INSERT INTO docs (id, owner) VALUES (1, 'alice')").unwrap();
    assert_eq!(audited(&mut connection), [(10, Some("alice".to_owned()))]);
    let broken = replacement.replace("NEW.owner", r#""nosuch""#);
    let mut connection = replica(&(schema + &broken));
    assert_refused(
        run(&mut connection, "INSERT INTO docs (id, owner) VALUES (1, 'alice')"),
        pg::UNDEFINED_COLUMN,
        r#"column "nosuch" does not exist"#,
    );
    assert_eq!(audited(&mut connection), []);
}

/// `note` with `values` as the row it writes into `audit`.
fn note(values: &str) -> String {
    format!(
        "CREATE OR REPLACE FUNCTION note(item integer) RETURNS void LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO audit (id, note) VALUES ({values}); END $$;"
    )
}

/// A helper the trigger calls runs the body it holds when the run happens,
/// replaced after the trigger was created, and fails a run on a column it
/// names that is missing then.
#[test]
fn a_helper_the_trigger_calls_resolves_when_a_run_reaches_it() {
    let schema = note("item, 'v1'") + &with_body("PERFORM note(NEW.id);");
    let insert = "INSERT INTO docs (id, owner) VALUES (2, 'alice')";
    let mut connection = replica(&(schema.clone() + &note("item * 10, 'v2'")));
    run(&mut connection, insert).unwrap();
    assert_eq!(audited(&mut connection), [(20, Some("v2".to_owned()))]);
    let mut connection = replica(&(schema + &note(r#"item, "nosuch""#)));
    assert_refused(
        run(&mut connection, insert),
        pg::UNDEFINED_COLUMN,
        r#"column "nosuch" does not exist"#,
    );
}

/// `labels` returning `label` as the note of every row it returns.
fn labels(label: &str) -> String {
    format!(
        "CREATE OR REPLACE FUNCTION labels(item integer) RETURNS TABLE (note text)
         LANGUAGE sql IMMUTABLE AS $$ SELECT '{label}' $$;"
    )
}

/// A trigger reading rows from a `LANGUAGE sql` function in `FROM` runs the
/// body that function holds when the run happens, replaced after the trigger
/// was created.
#[test]
fn a_function_the_trigger_reads_rows_from_runs_its_body_when_the_run_happens() {
    let schema = with_body(
        "INSERT INTO audit (id, note) SELECT NEW.id, labelled.note FROM labels(NEW.id) labelled;",
    ) + &labels("v1");
    let mut connection = replica(&(schema + &labels("v2")));
    run(&mut connection, "INSERT INTO docs (id, owner) VALUES (2, 'alice')").unwrap();
    assert_eq!(audited(&mut connection), [(2, Some("v2".to_owned()))]);
}

/// A trigger reading rows from a function whose body is `BEGIN ATOMIC` runs
/// the body of the function that one calls as it is when the run happens.
#[test]
fn a_function_an_atomic_body_calls_runs_its_body_when_the_run_happens() {
    let label = |label: &str| {
        format!(
            "CREATE OR REPLACE FUNCTION label() RETURNS text LANGUAGE sql IMMUTABLE
             AS $$ SELECT '{label}' $$;"
        )
    };
    let schema = label("v1")
        + "CREATE FUNCTION labels(item integer) RETURNS TABLE (note text) LANGUAGE sql IMMUTABLE
           BEGIN ATOMIC SELECT label(); END;"
        + &with_body(
            "INSERT INTO audit (id, note) SELECT NEW.id, labelled.note FROM labels(NEW.id) labelled;",
        );
    let mut connection = replica(&(schema + &label("v2")));
    run(&mut connection, "INSERT INTO docs (id, owner) VALUES (2, 'alice')").unwrap();
    assert_eq!(audited(&mut connection), [(2, Some("v2".to_owned()))]);
}
