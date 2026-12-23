//! Tests for statement-level filtering/passthrough in
//! `src/impls/translator_impls/statement.rs`.
//!
//! Covers:
//! - Passthrough statements: VACUUM, COMMIT, ROLLBACK, START TRANSACTION,
//!   SAVEPOINT, RELEASE
//! - DROP INDEX passes through
//! - DROP TRIGGER -> strips table name and option
//! - Filtered/skipped statements: ALTER TABLE, CREATE FUNCTION, GRANT, etc.
//! - DROP of unsupported object type -> empty

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

/// Helper: translate SQL and return the output or error string.
fn translate(sql: &str) -> Result<String, String> {
    helpers::translate_sql(sql, &Pg2SqliteOptions::default())
}

/// Helper: translate SQL and return the count of resulting statements.
fn translate_count(sql: &str) -> Result<usize, String> {
    helpers::translate_count(sql, &Pg2SqliteOptions::default())
}

#[test]
fn drop_trigger_strips_table_name() {
    let sql = "DROP TRIGGER IF EXISTS my_trigger ON my_table;";
    let output = translate(sql).unwrap();
    assert!(output.contains("DROP TRIGGER"), "DROP TRIGGER should be present, got: {output}");
    // The ON my_table should be removed for SQLite
    assert!(!output.contains("ON my_table"), "ON table_name should be stripped, got: {output}");
    {
        // The translator leads with a dialect pragma; use exec_stmts which
        // handles each line.
        exec_stmts(&output);
    }
}

#[test]
fn set_search_path_is_consumed() {
    assert_eq!(translate_count("SET search_path TO myschema;").unwrap(), 0);
}

/// A setting that only governs how long a statement may run cannot change its
/// result, so it is dropped rather than refused. This is the pg_dump preamble,
/// which must keep translating.
#[test]
fn set_statement_timeout_is_dropped() {
    let count = translate_count("SET statement_timeout = 0;").unwrap();
    assert_eq!(count, 0, "a result-neutral SET emits nothing");
}

#[test]
fn mixed_statements_filters_correctly() {
    let sql = "
        CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
        CREATE EXTENSION IF NOT EXISTS pgcrypto;
        CREATE INDEX idx_name ON t (name);
        ALTER TABLE t ADD COLUMN email TEXT;
        DROP INDEX idx_name;
    ";
    let stmts = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    // one pragma + CREATE TABLE + CREATE INDEX + ALTER TABLE + DROP INDEX = 5
    // statements. Only CREATE EXTENSION is filtered: ALTER TABLE ADD COLUMN
    // is now translated.
    assert_eq!(
        stmts.len(),
        5,
        "Expected 5 statements, got: {} - {:?}",
        stmts.len(),
        stmts.iter().map(ToString::to_string).collect::<Vec<_>>()
    );
}

fn exec_stmts(sql_str: &str) {
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    for line in sql_str.lines().filter(|l| !l.trim().is_empty()) {
        conn.batch_execute(&format!("{line};"))
            .unwrap_or_else(|e| panic!("SQLite rejected translated statement: {line}\n{e}"));
    }
}
