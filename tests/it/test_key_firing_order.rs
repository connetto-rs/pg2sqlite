//! PostgreSQL runs the foreign keys into a table as `AFTER` row triggers named
//! `RI_ConstraintTrigger_a_<oid>`, in name order with the table's own `AFTER`
//! row triggers, so keys run in creation order between the triggers named
//! below that prefix and those named above it. Each expected outcome was
//! measured on PostgreSQL 18.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

diesel::table! {
    /// What the logging triggers saw.
    log (rowid) {
        /// SQLite's row id.
        rowid -> Integer,
        /// The count the trigger recorded.
        seen -> Integer,
    }
}

diesel::table! {
    /// The table referencing `users` in the trigger fixtures.
    sessions (id) {
        /// Primary key.
        id -> Integer,
        /// The referenced user.
        user_id -> Integer,
    }
}

diesel::define_sql_function! {
    /// Whether the connection applies rows the server delivers.
    fn delivery_exempt() -> diesel::sql_types::Bool;
}

fn apply(connection: &mut SqliteConnection, script: Vec<String>) {
    for statement in script {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
}

/// A replica of `pg`, translated without options.
fn replica(pg: &str) -> SqliteConnection {
    replica_with(pg, &Pg2SqliteOptions::default())
}

/// A replica of `pg`, translated under `options`, applying none of the rows
/// the server delivers.
fn replica_with(pg: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    delivery_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("register the delivery function");
    script.register_functions(&mut connection).expect("register the helper functions");
    apply(&mut connection, script.into_vec());
    connection
}

fn delivering() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_delivery_function("delivery_exempt")
}

/// Runs `sql` as the server applies the rows it delivers.
fn deliver(connection: &mut SqliteConnection, sql: &str) {
    delivery_exempt_utils::register_nondeterministic_impl(connection, || true)
        .expect("start the delivery");
    connection.batch_execute(sql).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    delivery_exempt_utils::register_nondeterministic_impl(connection, || false)
        .expect("end the delivery");
}

/// Every session as `(id, user_id)`, in key order.
fn sessions(connection: &mut SqliteConnection) -> Vec<(i32, i32)> {
    sessions::table
        .select((sessions::id, sessions::user_id))
        .order(sessions::id)
        .load(connection)
        .expect("read the sessions")
}

fn seen(connection: &mut SqliteConnection) -> Vec<i32> {
    log::table.select(log::seen).order(log::rowid).load(connection).expect("read the log")
}

/// `users`, `sessions` referencing them under `key`, and `trigger` running
/// `body` after each delete of a user.
fn with_trigger(key: &str, trigger: &str, body: &str) -> String {
    format!(
        "CREATE TABLE log (seen INT);
         CREATE TABLE users (id INT PRIMARY KEY);
         CREATE TABLE sessions (id INT PRIMARY KEY, user_id INT REFERENCES users {key});
         CREATE FUNCTION on_delete() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {body} RETURN NULL; END $$;
         CREATE TRIGGER {trigger} AFTER DELETE ON users FOR EACH ROW EXECUTE FUNCTION on_delete();"
    )
}

const SESSIONS: &str = "INSERT INTO users (id) VALUES (1); INSERT INTO sessions VALUES (1, 1);";

#[test]
fn a_cascade_runs_between_the_triggers_named_around_the_keys() {
    let count = "INSERT INTO log SELECT count(*) FROM sessions WHERE user_id = OLD.id;";
    let mut pg = with_trigger("ON DELETE CASCADE", "\"Audit\"", count);
    pg.push_str(
        "CREATE TRIGGER zaudit AFTER DELETE ON users FOR EACH ROW EXECUTE FUNCTION on_delete();",
    );
    let mut connection = replica(&pg);
    connection.batch_execute(SESSIONS).expect("seed");
    connection.batch_execute("DELETE FROM users").expect("delete");
    assert_eq!(seen(&mut connection), [1, 0]);
}

#[test]
fn a_cycle_of_cascades_beside_a_trigger_is_refused() {
    let refusal = BothCatalogs::default()
        .sql(
            "CREATE TABLE log (seen INT);
             CREATE TABLE nodes (id INT PRIMARY KEY, a INT UNIQUE, b INT UNIQUE,
               FOREIGN KEY (b) REFERENCES nodes (a) ON UPDATE CASCADE,
               FOREIGN KEY (a) REFERENCES nodes (b) ON UPDATE CASCADE);
             CREATE FUNCTION on_update() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO log VALUES (1); RETURN NULL; END $$;
             CREATE TRIGGER \"Audit\" AFTER UPDATE ON nodes
               FOR EACH ROW EXECUTE FUNCTION on_update();",
        )
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("SQLite fires a trigger once in a chain")
        .to_string();
    assert!(
        refusal.contains("runs in PostgreSQL's order with its referenced table's triggers"),
        "{refusal}"
    );
}

#[test]
fn a_delivered_delete_runs_the_cascade_beside_its_trigger_alone() {
    let count = "INSERT INTO log SELECT count(*) FROM sessions WHERE user_id = OLD.id;";
    let pg = with_trigger("ON DELETE CASCADE", "\"Audit\"", count);
    let mut connection = replica_with(&pg, &delivering());
    deliver(&mut connection, SESSIONS);
    deliver(&mut connection, "DELETE FROM users");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![], vec![]));
    deliver(&mut connection, SESSIONS);
    connection.batch_execute("DELETE FROM users").expect("delete");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![1], vec![]));
}
