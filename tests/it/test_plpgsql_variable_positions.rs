//! Every position a PL/pgSQL variable can be read from, proved by executing
//! the emitted trigger.
//!
//! A variable is bound once and read as a value, so the position it is read
//! from cannot change the answer. The translator used to substitute only a
//! projection item and a `WHERE` predicate, and every other position emitted a
//! bare identifier that SQLite rejects with `no such column`, which makes
//! `CREATE TRIGGER` itself fail. Each test here fires the emitted trigger and
//! reads the rows it produced.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// Translates a trigger function with `body`, applies the emitted script,
/// fires the trigger, and returns `log.total` in ascending order.
///
/// # Panics
///
/// Panics when translation fails or when an emitted statement will not
/// execute, which is the failure this file exists to catch.
fn totals_after_firing(body: &str) -> Vec<i64> {
    totals_after_declaring("v_n INTEGER := 3;", body)
}

/// As [`totals_after_firing`], with the `DECLARE` section spelled out.
///
/// # Panics
///
/// Panics when translation fails or when an emitted statement will not
/// execute.
fn totals_after_declaring(declaration: &str, body: &str) -> Vec<i64> {
    let pg = format!(
        "
CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
CREATE TABLE log (id INTEGER PRIMARY KEY, total INTEGER);
CREATE TABLE src (id INTEGER PRIMARY KEY, v INTEGER);
CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
DECLARE
    {declaration}
BEGIN
    {body}
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
"
    );

    let statements = BothCatalogs::default()
        .sql(&pg)
        .expect("fixture parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .into_vec();

    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
    }
    connection
        .batch_execute("INSERT INTO src (id, v) VALUES (1,1),(2,2),(3,3),(4,4),(5,5);")
        .expect("fixture rows");
    connection.batch_execute("INSERT INTO t (id, n) VALUES (1, 5);").expect("trigger fires");

    crate::helpers::raw_query::query(&mut connection, "SELECT total FROM log ORDER BY total", [])
        .expect("probe runs")
        .iter()
        .map(|row| row.get::<i64>(0))
        .collect()
}

#[test]
fn variable_in_a_where_predicate() {
    assert_eq!(
        totals_after_firing("INSERT INTO log (total) SELECT v FROM src WHERE v > v_n;"),
        vec![4, 5]
    );
}

/// A variable is assigned once, so every row an `UPDATE` touches sees the
/// same value even when the expression is non-deterministic.
///
/// This is why a read is emitted as a scalar subquery rather than the bare
/// expression: SQLite evaluates a subquery that reads nothing from the
/// enclosing row once per statement, and the bare expression once per row.
#[test]
fn a_non_deterministic_variable_is_evaluated_once() {
    let totals = totals_after_declaring(
        "v_r BIGINT := floor(random() * 1000000)::BIGINT;",
        "INSERT INTO log (total) VALUES (0); INSERT INTO log (total) VALUES (0); UPDATE log SET \
         total = v_r;",
    );
    assert_eq!(totals.len(), 2, "both rows should survive: {totals:?}");
    assert_eq!(totals[0], totals[1], "one assignment, so one value: {totals:?}");
}

/// The largest program SQLite compiles for an insert into `t`, whose trigger
/// counts the rows of `log` where `condition` holds.
fn largest_program(declaration: &str, condition: &str) -> usize {
    let statements = BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE t (id UUID PRIMARY KEY, n INTEGER, hits INTEGER);
             CREATE TABLE log (id UUID PRIMARY KEY, n INTEGER, hits INTEGER);
             CREATE FUNCTION f() RETURNS TRIGGER LANGUAGE plpgsql AS $$
             DECLARE {declaration}
             BEGIN
                 UPDATE log SET hits = 1 WHERE {condition};
                 RETURN NEW;
             END $$;
             CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
        ))
        .expect("fixture parses")
        .translate_to_sql(
            &Pg2SqliteOptions::default()
                .with_uuid_representation(pg2sqlite::prelude::UuidRepresentation::Blob),
        )
        .expect("fixture translates")
        .into_vec();
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection.batch_execute(statement).expect("emitted statement runs");
    }
    let rows = crate::helpers::raw_query::query(
        &mut connection,
        "EXPLAIN INSERT INTO t VALUES (zeroblob(16), 1, 0)",
        [],
    )
    .expect("explain");
    let mut sizes = vec![0];
    for row in &rows {
        if row.get::<i64>(0) == 0 {
            sizes.push(0);
        }
        *sizes.last_mut().expect("a program") += 1;
    }
    sizes.into_iter().max().expect("a program")
}

/// SQLite compiles each subquery apart, so a variable holding a key would
/// otherwise cost every statement reading it.
#[test]
fn a_variable_holding_a_key_costs_no_more_than_the_column() {
    let column = largest_program("v_unread INTEGER := 0;", "id = NEW.id AND n = NEW.n");
    for declaration in [
        "v_id UUID := NEW.id; v_n INTEGER := NEW.n;",
        "v_key UUID := NEW.id; v_id UUID := v_key; v_n INTEGER := NEW.n;",
    ] {
        assert_eq!(largest_program(declaration, "id = v_id AND n = v_n"), column, "{declaration}");
    }
}

/// A SQLite column compares text under its own collation from the left of a
/// comparison, which the variable holding it does not have.
#[test]
fn a_text_variable_compares_under_the_collation_of_the_column_beside_it() {
    let statements = BothCatalogs::default()
        .sql(
            "CREATE COLLATION \"NOCASE\"
                 (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
             CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT COLLATE \"NOCASE\", met INTEGER);
             CREATE FUNCTION f() RETURNS TRIGGER LANGUAGE plpgsql AS $$
             DECLARE v_name TEXT := NEW.name;
             BEGIN
                 UPDATE people SET met = 1 WHERE v_name = people.name;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();",
        )
        .expect("fixture parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .into_vec();
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection.batch_execute(statement).expect("emitted statement runs");
    }
    connection
        .batch_execute("INSERT INTO people VALUES (1, 'ada', 0); INSERT INTO t VALUES (1, 'ADA');")
        .expect("trigger fires");
    let met = crate::helpers::raw_query::query(&mut connection, "SELECT met FROM people", [])
        .expect("probe runs")[0]
        .get::<i64>(0);
    assert_eq!(met, 1);
}
