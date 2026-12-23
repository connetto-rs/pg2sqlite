//! Queries and row writes translated over a server catalog held in memory.

use pg_diesel::PgDieselDatabase;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::postgres::{ServerDatabase, apply};

const TABLES: &str = "
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT,
    active BOOLEAN,
    updated_at TIMESTAMPTZ
);
CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total NUMERIC(10, 2));
";

/// The catalog of [`TABLES`], read from a server released before this
/// returns.
fn held_catalog() -> PgDieselDatabase {
    let mut database = ServerDatabase::empty();
    apply(database.connection(), TABLES).expect("the tables are created");
    database.catalog(["public"])
}

#[test]
fn queries_and_row_writes_translate_alike_over_a_held_server_catalog() {
    let options = Pg2SqliteOptions::default();
    let parsed = Pg2Sqlite::default()
        .sql(TABLES)
        .and_then(|tables| tables.build_schema())
        .expect("the tables parse");
    let held = held_catalog();
    for sql in [
        "WITH active_users AS (SELECT id, name FROM users WHERE active = true) \
         SELECT * FROM active_users WHERE name LIKE 'A%'",
        "SELECT u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id",
        "INSERT INTO users (id, name) VALUES (1, 'Alice') \
         ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name",
        "UPDATE users SET updated_at = NOW() WHERE id = 1",
        "DELETE FROM orders WHERE user_id IN (SELECT id FROM users WHERE active = false)",
        "SET standard_conforming_strings = on; SELECT id FROM users",
        "BEGIN; DELETE FROM orders",
    ] {
        let batch = Pg2Sqlite::default().sql(sql).expect("the batch parses");
        let report = batch.translate_with_report_and_schema(&held, &options).expect(sql);
        assert_eq!(
            batch.translate_with_report_and_schema(&parsed, &options).expect(sql),
            report,
            "{sql}"
        );
        assert_eq!(
            batch.translate_with_schema(&held, &options).expect(sql),
            report.script,
            "{sql}"
        );
        assert_eq!(
            batch.translate_to_sql_with_schema(&held, &options).expect(sql),
            report.script.map(|statement| statement.to_string()),
            "{sql}"
        );
    }
}

/// The held catalog resolves names on the search path it was read under, so
/// a batch moving the path would reach the wrong tables.
#[test]
fn a_search_path_change_over_a_held_server_catalog_is_refused() {
    let error = Pg2Sqlite::default()
        .sql("SET search_path TO other; SELECT id FROM users")
        .expect("the batch parses")
        .translate_with_schema(&held_catalog(), &Pg2SqliteOptions::default())
        .expect_err("the path change is refused")
        .to_string();
    assert!(error.contains("`SET search_path TO other` is refused"), "{error}");
}
