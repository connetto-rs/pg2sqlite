//! Translations that SQLite accepts but that mean something different from the
//! PostgreSQL they came from.
//!
//! A construct that fails to parse is caught by
//! `test_emitted_sql_is_valid_sqlite.rs`. This file covers the worse case: SQL
//! that runs and quietly returns the wrong answer. Each test states the value
//! PostgreSQL produces and asserts that the translated SQLite produces the
//! same.
//!
//! The expected PostgreSQL values are from the documented semantics of each
//! function, noted per test.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

const DDL: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT);";

fn translate(pg: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parses")
        .translate_to_sql(&crate::helpers::case_fold_functions::with_ascii_builtins(
            Pg2SqliteOptions::default(),
        ))
        .expect("translates")
        .into_vec()
}

/// Apply the translated DDL, seed one row, then evaluate the translated form of
/// `select_list` and return it as text.
fn eval_on(row: &str, select_list: &str) -> Option<String> {
    let script = translate(&format!("{DDL}\nSELECT {select_list} FROM t WHERE id = 1;"));
    let mut conn = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for stmt in &script[..script.len() - 1] {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted DDL failed: {e}\n{stmt}"));
    }
    conn.batch_execute(row).expect("seed row");
    let probe = script.last().expect("a query");
    crate::helpers::raw_query::query_value::<Option<String>>(&mut conn, probe, [])
        .unwrap_or_else(|e| panic!("emitted query failed: {e}\n{probe}"))
}

/// A pattern computed at runtime cannot be rewritten at translation time, so
/// this is the case that proves the fix is not merely a literal-pattern trick.
#[test]
fn like_against_a_column_pattern_is_case_sensitive() {
    let script = translate(&format!(
        "{DDL}\nSELECT a.s FROM t AS a JOIN t AS b ON a.s LIKE b.s WHERE b.id = 2 ORDER BY a.id;"
    ));
    let mut conn = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for stmt in &script[..script.len() - 1] {
        conn.batch_execute(&format!("{stmt};")).expect("emitted DDL");
    }
    conn.batch_execute("INSERT INTO t (id, s) VALUES (1, 'Alpha'), (2, 'alpha');")
        .expect("seed rows");
    let probe = script.last().expect("a query");
    let got: Vec<String> = crate::helpers::raw_query::query(&mut conn, probe, [])
        .expect("runs")
        .into_iter()
        .map(|row| row.get::<String>(0))
        .collect();
    assert_eq!(got, vec!["alpha".to_string()], "only the exact-case row matches in PostgreSQL");
}

/// A runtime count has to be handled too, so the fix cannot just fold literals.
#[test]
fn left_and_right_handle_a_computed_count() {
    let row = "INSERT INTO t (id, s, n) VALUES (1, 'Alpha', -1);";
    assert_eq!(eval_on(row, "left(s, n)").as_deref(), Some("Alph"));
    assert_eq!(eval_on(row, "right(s, n)").as_deref(), Some("lpha"));
}
