//! Tests for the five AggregateWindow scout findings.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use translate_helpers::translate_default_err as translate_err;

use crate::helpers::translate as translate_helpers;

fn translate_to_stmts(pg: &str) -> Vec<String> {
    Pg2Sqlite::default()
        .sql(pg)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec()
}

fn setup_and_query(pg: &str) -> (String, SqliteConnection) {
    let mut stmts = translate_to_stmts(pg);
    let query = stmts.pop().unwrap();
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    for stmt in &stmts {
        // Translated DDL/DML cannot be expressed through Diesel's typed DSL.
        diesel::sql_query(stmt.as_str())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("setup failed: {e}\n{stmt}"));
    }
    (query, conn)
}

#[derive(QueryableByName, Clone, Debug, PartialEq)]
struct WindowRow {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    // Window function result; diesel::sql_query required (no OVER in the typed
    // DSL).
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    total: i64,
}

#[test]
fn window_frames_preserve_numeric_offsets_row_bounds_and_endpoints() {
    for (name, script, expected) in &[
        ("numeric range", "CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount NUMERIC(10,2) NOT NULL);
         INSERT INTO ledger VALUES (1,1.00),(2,2.00),(3,3.00),(4,10.00),(5,20.00);
         SELECT id, sum(id) OVER (ORDER BY amount RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS total
         FROM ledger ORDER BY id;", &[(1, 3), (2, 6), (3, 5), (4, 4), (5, 5)][..]),
        ("row positions", "CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount NUMERIC(10,2) NOT NULL);
         INSERT INTO ledger VALUES (1,1.00),(2,2.00),(3,3.00),(4,10.00),(5,20.00);
         SELECT id, sum(id) OVER (ORDER BY amount ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS total
         FROM ledger ORDER BY id;", &[(1, 3), (2, 6), (3, 9), (4, 12), (5, 9)][..]),
        ("current row to unbounded", "CREATE TABLE rnge (id INTEGER PRIMARY KEY, amount NUMERIC(10,2) NOT NULL);
         INSERT INTO rnge VALUES (1,1.00),(2,2.00),(3,3.00);
         SELECT id, sum(id) OVER (ORDER BY amount RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS total
         FROM rnge ORDER BY id;", &[(1, 6), (2, 5), (3, 3)][..]),
    ] {
        let (query, mut connection) = setup_and_query(script);
        // Execute the emitted expression under test.
        let rows = diesel::sql_query(&query).load::<WindowRow>(&mut connection)
            .unwrap_or_else(|error| panic!("{name} {error}"));
        assert_eq!(rows, expected.iter().map(|&(id, total)| WindowRow { id, total }).collect::<Vec<_>>(), "{name}");
    }
}

#[test]
fn distinct_on_refuses_when_order_by_does_not_match() {
    let err = translate_err(
        "CREATE TABLE categories (id INTEGER PRIMARY KEY, grp TEXT, label TEXT NOT NULL);
         SELECT DISTINCT ON (grp) grp AS g, label AS lbl FROM categories ORDER BY label;",
    );
    assert!(
        err.contains("DISTINCT ON expressions must match initial ORDER BY expressions"),
        "expected PostgreSQL-worded refusal, got: {err}"
    );
}
