//! Tests for four DDL constraint-clause defects, each measured against
//! PostgreSQL 17 and SQLite 3.51.
//!
//! Test order mirrors the assignment:
//!   1. UNIQUE / PRIMARY KEY … INCLUDE (…)
//!   2. CHECK … NOT ENFORCED / ENFORCED
//!   3. GENERATED ALWAYS AS IDENTITY (START WITH …)
//!   4. PRIMARY KEY / UNIQUE DEFERRABLE at column level

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};
fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

fn translate(sql: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(sql)?
        .translate_to_sql(&opts())
        .map(pg2sqlite::script::Script::into_vec)
}

use helpers::translate_with_default_warnings as translate_with_warnings;

/// Executes every statement through diesel and returns the first error.
fn sqlite_exec(stmts: &[String]) -> Result<(), diesel::result::Error> {
    let mut conn = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for s in stmts {
        conn.batch_execute(s)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. UNIQUE / PRIMARY KEY … INCLUDE (…)
// ---------------------------------------------------------------------------

/// INCLUDE adds payload columns to the backing index; it changes no constraint
/// semantics. The translator must drop the clause with a warning and emit a
/// valid CREATE TABLE that SQLite accepts.
#[test]
fn unique_include_is_dropped_with_warning_and_runs() {
    let sql = "CREATE TABLE t (a INT PRIMARY KEY, b INT, UNIQUE (a) INCLUDE (b));";
    let (stmts, warnings) = translate_with_warnings(sql).expect("UNIQUE … INCLUDE must translate");

    // The emitted DDL must not contain INCLUDE.
    for s in &stmts {
        assert!(!s.to_uppercase().contains("INCLUDE"), "emitted SQL must not contain INCLUDE: {s}");
    }

    // A warning must be emitted for the dropped clause.
    assert!(!warnings.is_empty(), "dropping INCLUDE must be reported as a warning: {warnings:?}");

    // The emitted DDL must be valid SQLite.
    sqlite_exec(&stmts).expect("emitted SQL must run in SQLite");

    // The UNIQUE constraint must still enforce uniqueness.
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    for s in &stmts {
        conn.batch_execute(s).unwrap();
    }
    conn.batch_execute("INSERT INTO t VALUES (1, 10);").expect("first row");
    let err = conn.batch_execute("INSERT INTO t VALUES (1, 20);");
    assert!(err.is_err(), "UNIQUE constraint must still fire after INCLUDE is dropped");
}

// ---------------------------------------------------------------------------
// 2. CHECK … NOT ENFORCED / ENFORCED
// ---------------------------------------------------------------------------

#[test]
fn check_not_enforced_accepts_violating_rows() {
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY CHECK (id > 0), x INT CHECK (x > 0) NOT ENFORCED)",
        "CREATE TABLE t (id INT PRIMARY KEY CHECK (id > 0), x INT, CHECK (x > 0) NOT ENFORCED)",
        "CREATE TABLE t (id INT PRIMARY KEY CHECK (id > 0), x INT); ALTER TABLE t ADD CONSTRAINT positive CHECK (x > 0) NOT ENFORCED",
    ] {
        let statements = translate(sql).expect("unenforced checks translate");
        let mut connection = SqliteConnection::establish(":memory:").unwrap();
        for statement in statements {
            connection.batch_execute(&statement).unwrap();
        }
        connection.batch_execute("INSERT INTO t VALUES (1, -1)").unwrap();
        connection.batch_execute("UPDATE t SET x = -2 WHERE id = 1").unwrap();
        let value: i64 =
            crate::helpers::raw_query::query_value(&mut connection, "SELECT x FROM t", []).unwrap();
        assert_eq!(value, -2);
        assert!(connection.batch_execute("INSERT INTO t VALUES (-1, 1)").is_err());
    }
}

/// GENERATED ALWAYS AS IDENTITY (START WITH 100) must be refused: the rowid
/// alias starts at 1, not 100, so silently dropping the option changes results.
#[test]
fn identity_with_start_with_is_refused() {
    let sql = "CREATE TABLE t (id INT GENERATED ALWAYS AS IDENTITY (START WITH 100) PRIMARY KEY);";
    let err = translate(sql).expect_err("IDENTITY (START WITH …) must be refused");
    let msg = err.to_string();
    assert!(
        msg.contains("START") || msg.contains("sequence"),
        "refusal must name the sequence option or START WITH: {msg}"
    );
}
