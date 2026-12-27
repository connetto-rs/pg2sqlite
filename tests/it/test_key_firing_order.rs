//! PostgreSQL runs the foreign keys into a table as `AFTER` row triggers named
//! `RI_ConstraintTrigger_a_<oid>`, in name order with the table's own `AFTER`
//! row triggers, so keys run in creation order between the triggers named
//! below that prefix and those named above it. Each expected outcome was
//! measured on PostgreSQL 18.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs, deployment::deployment};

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

/// `users`, `zebra` and `apple` referencing them with a cascade once `keys`
/// ran, and a trigger on each logging 1 for a deleted `zebra` and 2 for a
/// deleted `apple`.
fn with_logged_cascades(keys: &str) -> String {
    format!(
        "CREATE TABLE log (seen INT);
         CREATE TABLE users (id INT PRIMARY KEY);
         {keys}
         CREATE FUNCTION log_zebra() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log VALUES (1); RETURN NULL; END $$;
         CREATE FUNCTION log_apple() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log VALUES (2); RETURN NULL; END $$;
         CREATE TRIGGER logged_zebra AFTER DELETE ON zebra
           FOR EACH ROW EXECUTE FUNCTION log_zebra();
         CREATE TRIGGER logged_apple AFTER DELETE ON apple
           FOR EACH ROW EXECUTE FUNCTION log_apple();"
    )
}

#[test]
fn cascades_run_in_the_order_their_keys_were_created() {
    let mut connection = replica(&with_logged_cascades(
        "CREATE TABLE zebra (id INT REFERENCES users ON DELETE CASCADE);
         CREATE TABLE apple (id INT REFERENCES users ON DELETE CASCADE);",
    ));
    connection
        .batch_execute(
            "INSERT INTO users VALUES (1); INSERT INTO apple VALUES (1);
             INSERT INTO zebra VALUES (1); DELETE FROM users;",
        )
        .expect("delete");
    assert_eq!(seen(&mut connection), [1, 2]);
}

#[test]
fn cascades_past_hidden_rows_run_in_the_order_their_keys_were_created() {
    for (tables, added, expected) in [
        (
            "CREATE TABLE zebra (id INT REFERENCES users ON DELETE CASCADE);
             CREATE TABLE apple (id INT REFERENCES users ON DELETE CASCADE);",
            "",
            [1, 2],
        ),
        (
            "CREATE TABLE apple (id INT REFERENCES users ON DELETE CASCADE);
             CREATE TABLE zebra (id INT);",
            "ALTER TABLE zebra ADD FOREIGN KEY (id) REFERENCES users ON DELETE CASCADE;",
            [2, 1],
        ),
        (
            "CREATE TABLE apple (id INT);
             CREATE TABLE zebra (id INT REFERENCES users ON DELETE CASCADE);",
            "ALTER TABLE apple ADD FOREIGN KEY (id) REFERENCES users ON DELETE CASCADE;",
            [1, 2],
        ),
    ] {
        let secured = format!(
            "CREATE ROLE app; ALTER TABLE users ENABLE ROW LEVEL SECURITY;
             CREATE POLICY held ON users TO app USING (id <> 0); {tables}
             GRANT SELECT, INSERT, DELETE ON users, zebra, apple, log TO app; {added}"
        );
        let options = delivering()
            .with_deployment(deployment(["app"], []))
            .with_rls_audit_table_name("rls_audit")
            .with_rls_exemption_function("delivery_exempt")
            .acting_as("app");
        let mut connection = replica_with(&with_logged_cascades(&secured), &options);
        deliver(&mut connection, "INSERT INTO users_rls (id) VALUES (1)");
        connection
            .batch_execute(
                "INSERT INTO apple VALUES (1); INSERT INTO zebra VALUES (1); DELETE FROM users;",
            )
            .unwrap_or_else(|error| panic!("{error}\n{tables} {added}"));
        assert_eq!(seen(&mut connection), expected, "{tables} {added}");
    }
}

#[test]
fn a_key_added_again_after_a_rollback_cascades() {
    for table in ["sessions", "users"] {
        let added = format!(
            "ALTER TABLE {table} ADD COLUMN owner INT REFERENCES users (id) ON DELETE CASCADE;"
        );
        let mut connection = replica(&format!(
            "CREATE TABLE users (id INT PRIMARY KEY);
             CREATE TABLE sessions (id INT PRIMARY KEY, user_id INT);
             BEGIN; {added} ROLLBACK; {added}"
        ));
        connection
            .batch_execute(&format!(
                "PRAGMA foreign_keys = ON; INSERT INTO users (id) VALUES (1);
                 INSERT INTO sessions (id, user_id) VALUES (2, 1);
                 INSERT INTO {table} (id, owner) VALUES (3, 1); DELETE FROM users WHERE id = 1;"
            ))
            .unwrap_or_else(|error| panic!("{error}\n{table}"));
        let left: i64 = diesel::dsl::sql::<diesel::sql_types::BigInt>(&format!(
            "SELECT count(*) FROM {table} WHERE id = 3"
        ))
        .get_result(&mut connection)
        .expect("count");
        assert_eq!(left, 0, "{table}");
    }
}
