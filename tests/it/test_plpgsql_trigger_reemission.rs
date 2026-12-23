//! A trigger body resolves against the schema at the point each run happens.
//!
//! PostgreSQL resolves a PL/pgSQL body's names when a run reaches them, so a
//! relation created or a function replaced after the trigger changes what the
//! next run does. Each scenario below was measured on PostgreSQL 18.7.

use diesel::{
    Connection, QueryDsl, RunQueryDsl, SqliteConnection, connection::SimpleConnection,
    result::Error as DieselError,
};
use pg2sqlite::prelude::{Pg2SqliteOptions, SqlState, postgres_error};
use sqlstate::pg;

use crate::helpers::catalogs::BothCatalogs;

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
    let script = BothCatalogs::default()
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

/// A replaced function reaches what its new body names, so a relation created
/// afterwards resolves in it, whatever its earlier body reached.
#[test]
fn a_relation_only_the_new_body_names_resolves_once_created() {
    let schema = with_body(COPY_BODY)
        + "CREATE TABLE apart (id INTEGER PRIMARY KEY);"
        + &format!(
            "CREATE OR REPLACE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               {INTO_LATER}
               RETURN NEW;
             END $$;"
        );
    let insert = "INSERT INTO docs (id, owner) VALUES (1, 'alice')";
    assert_refused(
        run(&mut replica(&schema), insert),
        pg::UNDEFINED_TABLE,
        r#"relation "later" does not exist"#,
    );
    run(&mut replica(&(schema + "CREATE TABLE later (id INTEGER);")), insert).unwrap();
}

/// `CREATE OR REPLACE` giving the trigger's function a body that notes `note`.
fn noting(note: &str) -> String {
    format!(
        "CREATE OR REPLACE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO audit (id, note) VALUES (NEW.id, '{note}');
           RETURN NEW;
         END $$;"
    )
}

/// How often the script of `source` creates and drops the trigger `audit`.
fn creations_and_drops(source: &str) -> (usize, usize) {
    let script = BothCatalogs::default()
        .sql(source)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("{error}"))
        .into_vec();
    let starting = |prefix: &str| {
        script
            .iter()
            .filter(|statement| {
                statement.starts_with(prefix)
                    && statement.split_whitespace().any(|word| word.trim_matches('"') == "audit")
            })
            .count()
    };
    (starting("CREATE TRIGGER"), starting("DROP TRIGGER"))
}

/// A version of a trigger replaced before a statement could fire it stays out
/// of the script.
#[test]
fn only_the_last_of_the_versions_nothing_fires_is_created() {
    let schema = with_body(COPY_BODY)
        + &noting("first")
        + "CREATE TABLE apart (id INTEGER PRIMARY KEY);
           CREATE INDEX apart_docs ON docs (owner);"
        + &noting("second");
    assert_eq!(creations_and_drops(&schema), (1, 0));
    let mut connection = replica(&schema);
    run(&mut connection, "INSERT INTO docs (id, owner) VALUES (1, 'alice')").unwrap();
    assert_eq!(audited(&mut connection), [(1, Some("second".to_owned()))]);
}

/// A row the batch writes runs the version in force at that point.
#[test]
fn a_seed_runs_the_version_in_force() {
    let schema = with_body(COPY_BODY)
        + &noting("first")
        + "INSERT INTO docs (id, owner) VALUES (1, 'alice');"
        + &noting("second")
        + "INSERT INTO docs (id, owner) VALUES (2, 'bob');";
    assert_eq!(creations_and_drops(&schema), (2, 1));
    assert_eq!(
        audited(&mut replica(&schema)),
        [(1, Some("first".to_owned())), (2, Some("second".to_owned()))]
    );
}

/// A transaction can be undone past the drop of a version created before it,
/// so that version stays.
#[test]
fn a_version_created_before_a_transaction_stays() {
    let schema = with_body(COPY_BODY) + "BEGIN;" + &noting("first") + "COMMIT;";
    assert_eq!(creations_and_drops(&schema), (2, 1));
}

/// A row written to a table that leads to no write of the trigger's own keeps
/// no replaced version.
#[test]
fn a_seed_elsewhere_keeps_no_replaced_version() {
    let schema = with_body(COPY_BODY)
        + &noting("first")
        + "CREATE TABLE apart (id INTEGER PRIMARY KEY);
           INSERT INTO apart (id) VALUES (1);"
        + &noting("second")
        + "INSERT INTO docs (id, owner) VALUES (2, 'bob');";
    assert_eq!(creations_and_drops(&schema), (1, 0));
    assert_eq!(audited(&mut replica(&schema)), [(2, Some("second".to_owned()))]);
}

/// A row written to a table whose own trigger writes `docs` runs the version
/// in force at that point.
#[test]
fn a_seed_reaching_the_table_through_a_trigger_runs_the_version_in_force() {
    let schema = with_body(COPY_BODY)
        + "CREATE TABLE entries (id INTEGER PRIMARY KEY);
           CREATE FUNCTION relay() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             INSERT INTO docs (id, owner) VALUES (NEW.id, 'relay');
             RETURN NEW;
           END $$;
           CREATE TRIGGER relay AFTER INSERT ON entries FOR EACH ROW EXECUTE FUNCTION relay();"
        + &noting("first")
        + "INSERT INTO entries (id) VALUES (1);"
        + &noting("second")
        + "INSERT INTO entries (id) VALUES (2);";
    assert_eq!(creations_and_drops(&schema), (2, 1));
    assert_eq!(
        audited(&mut replica(&schema)),
        [(1, Some("first".to_owned())), (2, Some("second".to_owned()))]
    );
}

/// A row deleted from a table runs the version in force on the rows a foreign
/// key deletes with it, whether the table was created with the key or given
/// it later.
#[test]
fn a_seed_reaching_the_table_through_a_foreign_key_runs_the_version_in_force() {
    let noting = |note: &str| {
        format!(
            "CREATE OR REPLACE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               INSERT INTO audit (id, note) VALUES (OLD.id, '{note}');
               RETURN OLD;
             END $$;"
        )
    };
    for papers in [
        "CREATE TABLE papers (id INTEGER PRIMARY KEY,
                              owner INTEGER REFERENCES owners (id) ON DELETE CASCADE);",
        "CREATE TABLE papers (id INTEGER PRIMARY KEY);
         ALTER TABLE papers ADD COLUMN owner INTEGER REFERENCES owners (id) ON DELETE CASCADE;",
    ] {
        let schema = format!(
            "CREATE TABLE owners (id INTEGER PRIMARY KEY);
             {papers}
             CREATE TABLE audit (id INTEGER, note TEXT);
             INSERT INTO owners (id) VALUES (1), (2);
             INSERT INTO papers (id, owner) VALUES (1, 1), (2, 2);
             {}
             CREATE TRIGGER audit AFTER DELETE ON papers FOR EACH ROW EXECUTE FUNCTION audit();
             DELETE FROM owners WHERE id = 1;
             {}
             DELETE FROM owners WHERE id = 2;",
            noting("first"),
            noting("second"),
        );
        assert_eq!(creations_and_drops(&schema), (2, 1), "{papers}");
        assert_eq!(
            audited(&mut replica(&schema)),
            [(1, Some("first".to_owned())), (2, Some("second".to_owned()))],
            "{papers}"
        );
    }
}

/// Replacing the function of a deferred constraint trigger, which drops the
/// table queueing its rows, keeps no replaced version of another trigger.
#[test]
fn a_dropped_queue_table_keeps_no_replaced_version_of_another_trigger() {
    let refusing = |id: i32| {
        format!(
            "CREATE OR REPLACE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF NEW.id = {id} THEN RAISE EXCEPTION 'refused'; END IF;
               RETURN NEW;
             END $$;"
        )
    };
    let schema = with_body(COPY_BODY)
        + "CREATE TABLE apart (id INTEGER PRIMARY KEY);"
        + &refusing(1)
        + "CREATE CONSTRAINT TRIGGER refuse AFTER INSERT ON apart
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse();"
        + &noting("first")
        + &refusing(2)
        + &noting("second");
    assert_eq!(creations_and_drops(&schema), (1, 0));
    let mut connection = replica(&schema);
    run(&mut connection, "INSERT INTO docs (id, owner) VALUES (1, 'alice')").unwrap();
    assert_eq!(audited(&mut connection), [(1, Some("second".to_owned()))]);
}
