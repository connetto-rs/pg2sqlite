//! An oversized trigger runs as several SQLite programs, in the order and with
//! the outcome PostgreSQL gives.

use std::fmt::Write;

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::raw_query::query;

/// `items` with `loggers` triggers after an `UPDATE`, each logging its number
/// with the old and new values, enough of them making one trigger oversized.
fn schema(loggers: usize) -> String {
    let mut sql = String::from(
        "CREATE TABLE items (id INT PRIMARY KEY, label TEXT, amount INT);
         CREATE TABLE log (id INTEGER PRIMARY KEY, seen TEXT);\n",
    );
    for logger in 0..loggers {
        writeln!(
            sql,
            "CREATE FUNCTION log_{logger:03}() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.amount = {logger} + 1000 THEN
                     RAISE EXCEPTION 'refused by {logger}';
                 END IF;
                 INSERT INTO log (seen)
                     VALUES ('{logger}:' || OLD.label || '>' || NEW.label || ':' || NEW.amount);
                 RETURN NULL;
             END $$;
             CREATE TRIGGER items_log_{logger:03} AFTER UPDATE ON items
                 FOR EACH ROW EXECUTE FUNCTION log_{logger:03}();"
        )
        .expect("write to a string");
    }
    sql
}

/// Enough triggers to need several steps.
const OVERSIZED: usize = 150;

fn translated(sql: &str) -> Vec<String> {
    Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
}

fn loaded(sql: &str) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    connection.batch_execute("PRAGMA recursive_triggers = 1").expect("fire triggers recursively");
    for statement in translated(sql) {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

fn texts(connection: &mut SqliteConnection, sql: &str) -> Vec<String> {
    query(connection, sql, []).expect("query").iter().map(|row| row.get::<String>(0)).collect()
}

const STEP_VIEWS: &str = "SELECT name FROM sqlite_master WHERE type = 'view' ORDER BY name";
const STEP_TRIGGERS: &str =
    "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE '%steps%' ORDER BY name";

#[test]
fn steps_keep_the_firing_order_and_the_old_and_new_values() {
    let mut replica = loaded(&schema(OVERSIZED));
    assert!(texts(&mut replica, STEP_TRIGGERS).len() > 1, "the trigger runs several steps");
    replica
        .batch_execute(
            "INSERT INTO items VALUES (1, 'a', 1), (2, 'b', 2);
             UPDATE items SET label = label || '!', amount = 7;",
        )
        .expect("update");
    let expected: Vec<String> = ["a", "b"]
        .into_iter()
        .flat_map(|label| (0..OVERSIZED).map(move |logger| format!("{logger}:{label}>{label}!:7")))
        .collect();
    assert_eq!(texts(&mut replica, "SELECT seen FROM log ORDER BY id"), expected);
}

/// The first trigger's body alone is larger than one program holds.
#[test]
fn a_first_member_filling_a_program_alone_runs_in_order() {
    let long = "x".repeat(30_000);
    let mut replica = loaded(&format!(
        "CREATE TABLE items (id INT PRIMARY KEY);
         CREATE TABLE log (id INTEGER PRIMARY KEY, seen TEXT);
         CREATE FUNCTION log_long() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log (seen) VALUES ('{long}'); RETURN NULL; END $$;
         CREATE FUNCTION log_short() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log (seen) VALUES ('short'); RETURN NULL; END $$;
         CREATE TRIGGER a_long AFTER INSERT ON items FOR EACH ROW EXECUTE FUNCTION log_long();
         CREATE TRIGGER b_short AFTER INSERT ON items FOR EACH ROW EXECUTE FUNCTION log_short();"
    ));
    replica.batch_execute("INSERT INTO items VALUES (1)").expect("insert");
    assert_eq!(texts(&mut replica, "SELECT seen FROM log ORDER BY id"), [long.as_str(), "short"]);
}

#[test]
fn an_exception_in_a_step_undoes_the_statement() {
    let mut replica = loaded(&schema(OVERSIZED));
    replica.batch_execute("INSERT INTO items VALUES (1, 'a', 1)").expect("insert");
    // The last trigger refuses, after every other step ran.
    let refused = OVERSIZED - 1;
    let error = replica
        .batch_execute(&format!("UPDATE items SET amount = {}", refused + 1000))
        .expect_err("the last trigger refuses the row");
    assert!(error.to_string().contains(&format!("refused by {refused}")), "{error}");
    assert_eq!(texts(&mut replica, "SELECT seen FROM log"), Vec::<String>::new());
    assert_eq!(texts(&mut replica, "SELECT CAST(amount AS TEXT) FROM items"), ["1"]);
}

/// A trigger function returning `NULL` before the write skips the row and the
/// triggers after it, and keeps what the triggers before it wrote.
#[test]
fn a_member_skipping_the_row_skips_the_later_steps_and_the_write() {
    let before = schema(OVERSIZED)
        .replace("AFTER UPDATE", "BEFORE UPDATE")
        .replace("RETURN NULL", "RETURN NEW");
    let skipping = OVERSIZED / 2;
    let sql = format!(
        "{before}
         CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.amount = 5 THEN RETURN NULL; END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER items_log_{skipping:03}_skip BEFORE UPDATE ON items
             FOR EACH ROW EXECUTE FUNCTION skip();"
    );
    let mut replica = loaded(&sql);
    assert!(texts(&mut replica, STEP_TRIGGERS).len() > 1, "the trigger runs several steps");
    replica
        .batch_execute("INSERT INTO items VALUES (1, 'a', 1); UPDATE items SET amount = 5;")
        .expect("update");
    assert_eq!(texts(&mut replica, "SELECT CAST(amount AS TEXT) FROM items"), ["1"]);
    let logged: Vec<String> = (0..=skipping).map(|logger| format!("{logger}:a>a:5")).collect();
    assert_eq!(texts(&mut replica, "SELECT seen FROM log ORDER BY id"), logged);

    replica.batch_execute("DELETE FROM log; UPDATE items SET amount = 6;").expect("update");
    assert_eq!(texts(&mut replica, "SELECT seen FROM log").len(), OVERSIZED);
}

/// The statements of `script` creating a view or a trigger for steps.
fn step_creations(script: &[String]) -> usize {
    script
        .iter()
        .filter(|statement| {
            statement.starts_with("CREATE ")
                && statement.split(' ').take(4).any(|word| word.contains("_pg2sqlite_steps"))
        })
        .count()
}

#[test]
fn a_script_creates_only_the_steps_a_statement_can_fire() {
    let sql = schema(OVERSIZED);
    let script = translated(&sql);
    let steps = texts(&mut loaded(&sql), STEP_TRIGGERS).len();
    assert!(steps > 1, "the trigger runs several steps");
    assert_eq!(step_creations(&script), steps + 1, "the view and its steps are created once");
}

/// A statement writing the rows keeps the steps in force as it runs, and the
/// ones after it replace them.
#[test]
fn a_write_between_two_versions_runs_the_steps_in_force() {
    let mut sql = schema(OVERSIZED);
    let last = sql.rfind("CREATE TRIGGER").expect("the last trigger");
    let write = "INSERT INTO items VALUES (1, 'a', 1);
                 UPDATE items SET amount = 2;\n";
    sql.insert_str(last, write);
    sql.push_str("BEGIN; DROP TRIGGER items_log_000 ON items; COMMIT;\n");
    sql.push_str("DROP TRIGGER items_log_001 ON items; UPDATE items SET amount = 3;");
    let mut replica = loaded(&sql);
    let expected: Vec<String> = (0..OVERSIZED - 1)
        .map(|logger| format!("{logger}:a>a:2"))
        .chain((2..OVERSIZED).map(|logger| format!("{logger}:a>a:3")))
        .collect();
    assert_eq!(texts(&mut replica, "SELECT seen FROM log ORDER BY id"), expected);
}

#[test]
fn a_small_trigger_stays_whole() {
    let mut replica = loaded(&schema(3));
    assert_eq!(texts(&mut replica, STEP_VIEWS), Vec::<String>::new());
}

#[test]
fn a_trigger_shrunk_by_dropped_members_drops_its_steps() {
    let mut dropped = schema(OVERSIZED);
    for logger in 2..OVERSIZED {
        writeln!(dropped, "DROP TRIGGER items_log_{logger:03} ON items;")
            .expect("write to a string");
    }
    let mut replica = loaded(&dropped);
    assert_eq!(texts(&mut replica, STEP_VIEWS), Vec::<String>::new());
    replica
        .batch_execute("INSERT INTO items VALUES (1, 'a', 1); UPDATE items SET amount = 2;")
        .expect("update");
    assert_eq!(texts(&mut replica, "SELECT seen FROM log ORDER BY id"), ["0:a>a:2", "1:a>a:2"]);
}

#[test]
fn steps_follow_a_table_that_gains_a_column() {
    let mut replica =
        loaded(&format!("{}ALTER TABLE items ADD COLUMN note TEXT;", schema(OVERSIZED)));
    replica
        .batch_execute(
            "INSERT INTO items VALUES (1, 'a', 1, 'n'); UPDATE items SET label = 'b', amount = 2;",
        )
        .expect("update");
    assert_eq!(texts(&mut replica, "SELECT seen FROM log ORDER BY id").len(), OVERSIZED);
}

#[test]
fn a_temporary_table_runs_steps_of_its_own() {
    let sql = schema(OVERSIZED).replacen("CREATE TABLE items", "CREATE TEMP TABLE items", 1);
    let mut replica = loaded(&sql);
    assert_eq!(
        texts(&mut replica, "SELECT name FROM sqlite_temp_master WHERE type = 'view'").len(),
        1
    );
    replica
        .batch_execute("INSERT INTO items VALUES (1, 'a', 1); UPDATE items SET amount = 2;")
        .expect("update");
    assert_eq!(texts(&mut replica, "SELECT seen FROM log").len(), OVERSIZED);
}
