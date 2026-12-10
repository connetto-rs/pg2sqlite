//! Tests for `CREATE VIEW` translation and refusals.

use diesel::{Connection, connection::SimpleConnection};
use helpers::translate_default_statements as translate;

use crate::helpers;

fn translate_joined(sql: &str) -> Result<String, String> {
    translate(sql).map(|v| v.join("\n"))
}

#[test]
fn basic_view_translates() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               CREATE VIEW v AS SELECT * FROM t;";
    let output = translate_joined(sql).unwrap();
    assert!(output.contains("CREATE VIEW v"), "Expected CREATE VIEW: {output}");
    sqlite_accepts_all(sql);
}

#[test]
fn view_if_not_exists_is_refused() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               CREATE VIEW IF NOT EXISTS v AS SELECT * FROM t;";
    let error = translate_joined(sql).expect_err("PostgreSQL refuses this syntax");
    assert!(error.contains("does not take `IF NOT EXISTS`"), "{error}");
}

#[test]
fn temporary_view() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               CREATE TEMPORARY VIEW v AS SELECT * FROM t;";
    let output = translate_joined(sql).unwrap();
    assert!(output.contains("VIEW"), "Expected VIEW: {output}");
    sqlite_accepts_all(sql);
}

#[test]
fn materialized_view_produces_error() {
    let result = translate("CREATE MATERIALIZED VIEW mv AS SELECT 1;");
    assert!(result.is_err(), "Expected error for MATERIALIZED VIEW");
    let err = result.unwrap_err();
    assert!(err.contains("MATERIALIZED"), "Expected MATERIALIZED in error: {err}");
}

#[test]
fn or_replace_view_emits_drop_then_create() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY);
               CREATE OR REPLACE VIEW v AS SELECT * FROM t;";
    let stmts = translate(sql).unwrap();
    // one pragma + table DDL + DROP VIEW IF EXISTS + CREATE VIEW = 4 statements
    assert_eq!(stmts.len(), 4, "Expected 4 statements, got {}: {stmts:?}", stmts.len());
    let drop = &stmts[2];
    let create = &stmts[3];
    assert!(
        drop.to_uppercase().contains("DROP VIEW IF EXISTS"),
        "Third statement should be DROP VIEW IF EXISTS, got: {drop}"
    );
    assert!(
        create.to_uppercase().contains("CREATE VIEW"),
        "Fourth statement should be CREATE VIEW, got: {create}"
    );
    assert!(
        !create.to_uppercase().contains("OR REPLACE"),
        "CREATE VIEW should not contain OR REPLACE: {create}"
    );
}

#[test]
fn materialized_view_still_errors() {
    let result = translate_joined("CREATE MATERIALIZED VIEW mv AS SELECT 1;");
    assert!(result.is_err(), "Expected error for materialized view");
    let err = result.unwrap_err();
    assert!(!err.is_empty(), "Expected error for materialized view, got empty");
}

#[test]
fn create_or_replace_view_emits_drop_and_create() {
    // CREATE OR REPLACE VIEW is now translated to DROP VIEW IF EXISTS + CREATE
    // VIEW
    let pg = "CREATE OR REPLACE VIEW v AS SELECT 1;";
    let sql = translate_joined(pg).unwrap();
    assert!(
        sql.to_uppercase().contains("DROP VIEW IF EXISTS"),
        "Expected DROP VIEW IF EXISTS in output: {sql}"
    );
    assert!(sql.to_uppercase().contains("CREATE VIEW"), "Expected CREATE VIEW in output: {sql}");
    sqlite_accepts_all(pg);
}

/// `ALTER VIEW v AS ...` is MySQL. PostgreSQL 18 answers `syntax error at or
/// near "AS"` and redefines a view only through `CREATE OR REPLACE VIEW`, so
/// the spelling is refused as the input it is not.
#[test]
fn alter_view_as_is_refused_as_mysql_syntax() {
    for statement in ["ALTER VIEW v AS SELECT n FROM t", "ALTER VIEW v (label) AS SELECT n FROM t"]
    {
        let error = translate_joined(&format!(
            "CREATE TABLE t (id INT PRIMARY KEY, n INT);
             CREATE VIEW v AS SELECT n FROM t;
             {statement};"
        ))
        .expect_err("PostgreSQL has no ALTER VIEW ... AS");
        assert!(error.contains("CREATE OR REPLACE VIEW"), "{statement}: {error}");
    }
}

/// Executes every statement emitted for `pg` against an in-memory SQLite.
fn sqlite_accepts_all(pg: &str) {
    let mut conn =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for s in translate(pg).expect("translate") {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("SQLite rejected emitted SQL: {e}\n{s}"));
    }
}
