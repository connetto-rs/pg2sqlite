//! PostgreSQL runs the foreign keys into a table as `AFTER` row triggers named
//! `RI_ConstraintTrigger_a_<oid>`, in name order with the table's own `AFTER`
//! row triggers, so keys run in creation order between the triggers named
//! below that prefix and those named above it. Each expected outcome was
//! measured on PostgreSQL 18.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::support::refusal::refusal;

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
    /// The referencing table.
    memberships (id) {
        /// Primary key.
        id -> Integer,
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
    let script =
        Pg2Sqlite::default().sql(pg).expect("parse").translate_to_sql(options).expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    delivery_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("register the delivery function");
    script.register_functions(&mut connection).expect("register the helper functions");
    apply(&mut connection, script.into_vec());
    connection
}

/// Applies `migration`, translated under `options` onto the schema `source`
/// declares, to `connection`.
fn migrate(
    connection: &mut SqliteConnection,
    source: &str,
    migration: &str,
    options: &Pg2SqliteOptions,
) {
    let schema = Pg2Sqlite::default().sql(source).expect("parse").build_schema().expect("schema");
    let script = Pg2Sqlite::default()
        .sql(migration)
        .expect("parse")
        .translate_to_sql_with_schema(&schema, options)
        .expect("translate the migration");
    script.register_functions(connection).expect("register the helper functions");
    apply(connection, script.into_vec());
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

/// `users`, and `memberships` declaring `first` and then `second`.
fn two_keys(first: &str, second: &str) -> String {
    format!(
        "CREATE TABLE users (id INT PRIMARY KEY, organization_id INT NOT NULL DEFAULT 1,
           archived BOOLEAN NOT NULL DEFAULT FALSE, UNIQUE (organization_id, id),
           UNIQUE (id, archived));
         CREATE TABLE memberships (id INT PRIMARY KEY, organization_id INT NOT NULL,
           user_id INT NOT NULL, user_archived BOOLEAN NOT NULL DEFAULT FALSE, {first}, {second});"
    )
}

const ARCHIVE: &str =
    "FOREIGN KEY (user_id, user_archived) REFERENCES users (id, archived) ON UPDATE CASCADE";
const CASCADE: &str = "FOREIGN KEY (organization_id, user_id) REFERENCES users (organization_id, \
                       id) ON DELETE CASCADE";
const ARCHIVE_REFUSAL: &str = "23503: update or delete on table \"users\" violates foreign key \
                               constraint \"memberships_user_id_user_archived_fkey\" on table \
                               \"memberships\"";

fn seeded(pg: &str) -> SqliteConnection {
    let mut connection = replica(pg);
    connection
        .batch_execute(
            "INSERT INTO users (id) VALUES (1);
             INSERT INTO memberships (id, organization_id, user_id) VALUES (1, 1, 1);",
        )
        .expect("seed");
    connection
}

#[test]
fn a_check_declared_before_a_cascade_refuses_the_delete() {
    let mut connection = seeded(&two_keys(ARCHIVE, CASCADE));
    assert_eq!(refusal(&mut connection, "DELETE FROM users WHERE id = 1"), ARCHIVE_REFUSAL);
}

#[test]
fn a_cascade_declared_before_a_check_deletes_the_children() {
    let mut connection = seeded(&two_keys(CASCADE, ARCHIVE));
    connection.batch_execute("DELETE FROM users WHERE id = 1").expect("the cascade runs first");
    let left: Vec<i32> =
        memberships::table.select(memberships::id).load(&mut connection).expect("read");
    assert!(left.is_empty(), "{left:?}");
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
fn a_check_runs_before_a_trigger_named_after_the_keys() {
    let cleanup = "DELETE FROM sessions WHERE user_id = OLD.id;";
    let mut connection = replica(&with_trigger("", "cleanup", cleanup));
    connection.batch_execute(SESSIONS).expect("seed");
    assert_eq!(
        refusal(&mut connection, "DELETE FROM users WHERE id = 1"),
        "23503: update or delete on table \"users\" violates foreign key constraint \
         \"sessions_user_id_fkey\" on table \"sessions\""
    );
    let mut connection = replica(&with_trigger("", "\"Cleanup\"", cleanup));
    connection.batch_execute(SESSIONS).expect("seed");
    connection.batch_execute("DELETE FROM users WHERE id = 1").expect("Cleanup runs first");
}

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
fn dropping_the_trigger_beside_a_cascade_keeps_the_cascade() {
    let count = "INSERT INTO log SELECT count(*) FROM sessions WHERE user_id = OLD.id;";
    let mut pg = with_trigger("ON DELETE CASCADE", "\"Audit\"", count);
    pg.push_str("DROP TRIGGER \"Audit\" ON users;");
    let mut connection = replica(&pg);
    connection.batch_execute(SESSIONS).expect("seed");
    connection.batch_execute("DELETE FROM users").expect("delete");
    assert_eq!(seen(&mut connection), Vec::<i32>::new());
    assert_eq!(sessions(&mut connection), []);
}

#[test]
fn dropping_the_referencing_table_keeps_the_trigger_beside_its_cascade() {
    let mut pg = with_trigger("ON DELETE CASCADE", "\"Audit\"", "INSERT INTO log VALUES (1);");
    pg.push_str("DROP TABLE sessions;");
    let mut connection = replica(&pg);
    connection.batch_execute("INSERT INTO users VALUES (1)").expect("seed");
    connection.batch_execute("DELETE FROM users").expect("delete");
    assert_eq!(seen(&mut connection), [1]);
}

#[test]
fn two_actions_on_one_row_run_in_declaration_order() {
    for (keys, logged) in [
        (
            "a INT REFERENCES users ON DELETE SET NULL, b INT REFERENCES users ON DELETE CASCADE",
            vec![1],
        ),
        (
            "b INT REFERENCES users ON DELETE CASCADE, a INT REFERENCES users ON DELETE SET NULL",
            vec![],
        ),
    ] {
        let mut connection = replica(&format!(
            "CREATE TABLE log (seen INT);
             CREATE TABLE users (id INT PRIMARY KEY);
             CREATE TABLE children (id INT PRIMARY KEY, {keys});
             CREATE FUNCTION updated() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO log VALUES (1); RETURN NULL; END $$;
             CREATE TRIGGER updated AFTER UPDATE ON children
               FOR EACH ROW EXECUTE FUNCTION updated();"
        ));
        connection
            .batch_execute(
                "INSERT INTO users VALUES (1); INSERT INTO children (id, a, b) VALUES (1, 1, 1);",
            )
            .expect("seed");
        connection.batch_execute("DELETE FROM users").expect("delete");
        assert_eq!(seen(&mut connection), logged, "{keys}");
    }
}

#[test]
fn a_later_migration_moves_an_earlier_cascade_after_its_trigger() {
    let source = "CREATE TABLE log (seen INT);
         CREATE TABLE users (id INT PRIMARY KEY);
         CREATE TABLE sessions (id INT PRIMARY KEY,
           user_id INT REFERENCES users ON DELETE CASCADE);";
    let migration = "CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log SELECT count(*) FROM sessions WHERE user_id = OLD.id;
         RETURN NULL; END $$;
         CREATE TRIGGER \"Audit\" AFTER DELETE ON users FOR EACH ROW EXECUTE FUNCTION audit();";
    let mut connection = replica(source);
    connection.batch_execute(SESSIONS).expect("seed");
    migrate(&mut connection, source, migration, &Pg2SqliteOptions::default());
    connection.batch_execute("DELETE FROM users").expect("delete");
    assert_eq!(seen(&mut connection), [1]);
}

#[test]
fn a_tree_deleting_its_descendants_still_translates() {
    let mut connection = replica(
        "CREATE TABLE nodes (id INT PRIMARY KEY,
           parent INT REFERENCES nodes (id) ON DELETE CASCADE);",
    );
    connection
        .batch_execute(
            "INSERT INTO nodes VALUES (1, NULL), (2, 1), (3, 2);
             DELETE FROM nodes WHERE id = 1;",
        )
        .expect("delete the tree");
}

#[test]
fn a_cycle_of_cascades_beside_a_trigger_is_refused() {
    let refusal = Pg2Sqlite::default()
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

#[test]
fn renaming_the_referenced_table_keeps_its_cascade_after_its_trigger() {
    let count = "INSERT INTO log SELECT count(*) FROM sessions WHERE user_id = OLD.id;";
    let source = with_trigger("ON DELETE CASCADE", "\"Audit\"", count);
    let rename = "ALTER TABLE users RENAME TO people;";
    let mut connection = replica_with(&format!("{source}{rename}"), &delivering());
    deliver(
        &mut connection,
        "INSERT INTO people (id) VALUES (1); INSERT INTO sessions VALUES (1, 1);",
    );
    connection.batch_execute("DELETE FROM people").expect("delete");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![1], vec![]));
    let mut connection = replica_with(&source, &delivering());
    deliver(&mut connection, SESSIONS);
    migrate(&mut connection, &source, rename, &delivering());
    connection.batch_execute("DELETE FROM people").expect("delete");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![1], vec![]));
    deliver(
        &mut connection,
        "INSERT INTO people (id) VALUES (2); INSERT INTO sessions VALUES (2, 2);",
    );
    deliver(&mut connection, "DELETE FROM people");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![1], vec![]));
}

#[test]
fn a_cascading_rekey_runs_after_a_trigger_on_another_column() {
    let mut connection = replica(
        "CREATE TABLE log (seen INT);
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE sessions (id INT PRIMARY KEY,
           user_id INT REFERENCES users ON UPDATE CASCADE);
         CREATE FUNCTION renamed() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log SELECT user_id FROM sessions WHERE user_id = OLD.id;
         RETURN NULL; END $$;
         CREATE TRIGGER \"Named\" AFTER UPDATE OF name ON users
           FOR EACH ROW EXECUTE FUNCTION renamed();",
    );
    connection.batch_execute(SESSIONS).expect("seed");
    connection.batch_execute("UPDATE users SET id = 2, name = 'b'").expect("rekey and rename");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![1], vec![(1, 2)]));
    connection.batch_execute("UPDATE users SET id = 3").expect("rekey");
    assert_eq!((seen(&mut connection), sessions(&mut connection)), (vec![1], vec![(1, 3)]));
}
