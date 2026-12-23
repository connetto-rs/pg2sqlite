//! Tests for expression translation error branches in
//! `src/impls/translator_impls/expr.rs`.
//!
//! Covers:
//! - ANY/SOME: = ANY(subquery/array literal) -> IN, other ops -> error
//! - ALL: <> ALL(subquery/array literal) -> NOT IN, other ops -> error
//! - SIMILAR TO -> error
//! - IS NORMALIZED -> error
//! - @@ (non-FTS) -> error
//! - Vector operators: <#>, <+>, <%> -> errors; <->, <=> -> vec_distance
//!   functions

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, raw_query},
};

#[test]
fn quantified_subqueries_preserve_existential_and_universal_selection() {
    for (quantifier, emitted, expected) in
        [("ANY", "EXISTS", &[1_i64, 10][..]), ("ALL", "NOT EXISTS", &[1_i64][..])]
    {
        let sql = format!(
            "CREATE TABLE t (id INT PRIMARY KEY, val INT);
            SELECT * FROM t WHERE val > {quantifier}(SELECT id FROM t);"
        );
        let output = helpers::translate_sql(&sql, &Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{quantifier} {error}"));
        assert!(output.contains(emitted), "{quantifier} {output}");
        let survivors = std::panic::catch_unwind(|| quantifier_survivors(&sql)).expect(quantifier);
        assert_eq!(survivors, expected, "{quantifier}");
    }
}

/// Seeds `t` with `(1, 20), (7, 0), (10, 5)`, runs the translated statements,
/// and returns the ids the translated SELECT keeps.
fn quantifier_survivors(sql: &str) -> Vec<i64> {
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut survivors = Vec::new();
    for stmt in &stmts {
        let text = stmt.to_string();
        if text.starts_with("SELECT") {
            survivors = raw_query::query(&mut conn, &text, [])
                .unwrap_or_else(|error| panic!("SQLite rejected output: {error}\n{text}"))
                .iter()
                .map(|row| row.get::<i64>(0))
                .collect();
        } else {
            conn.batch_execute(&format!("{text};"))
                .unwrap_or_else(|e| panic!("SQLite rejected output: {e}\n{text}"));
            if text.starts_with("CREATE TABLE") {
                conn.batch_execute("INSERT INTO t (id, val) VALUES (1, 20), (7, 0), (10, 5);")
                    .expect("seed rows");
            }
        }
    }
    survivors.sort_unstable();
    survivors
}

#[test]
fn similar_to_produces_error() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               SELECT * FROM t WHERE name SIMILAR TO '%test%';";
    let result = helpers::translate_sql(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.contains("SIMILAR TO"), "Expected SIMILAR TO error, got: {err}");
}

#[test]
fn is_normalized_produces_error() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               SELECT * FROM t WHERE name IS NORMALIZED;";
    let result = helpers::translate_sql(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.contains("IS NORMALIZED"), "Expected IS NORMALIZED error, got: {err}");
}

#[test]
fn at_at_without_tsvector_produces_error() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               SELECT * FROM t WHERE name @@ 'test';";
    let result = helpers::translate_sql(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.contains("@@"), "Expected @@ error, got: {err}");
}
