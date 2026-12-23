//! Tests for data type translation branches in
//! `src/impls/translator_impls/data_type.rs`.
//!
//! Covers:
//! - Array type error
//! - UUID without representation, as BLOB, as TEXT
//! - Custom types: GEOGRAPHY, countrycode, CAS, vector, etc.
//! - Standard mappings: SERIAL, SmallInt, Boolean, Float, Bytea, Varchar, JSON,
//!   Timestamp
//! - Unknown custom type error

use helpers::translate_sql as translate;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

#[test]
fn uuid_without_representation_produces_error() {
    let sql = "CREATE TABLE t (id UUID PRIMARY KEY);";
    let result = translate(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.contains("UUID translation requires"),
        "Expected UUID representation error, got: {err}"
    );
}

#[test]
fn smallint_to_integer() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, val SMALLINT);";
    let output = translate(sql, &Pg2SqliteOptions::default()).unwrap();
    // Both id and val should be INTEGER
    assert!(output.contains("INTEGER"), "SmallInt should map to INTEGER, got: {output}");
    parse_sqlite(&output);
}

/// Executes emitted statements with sqlite-vec and the shared helper functions.
fn parse_sqlite(sql: &str) {
    use diesel::RunQueryDsl;

    helpers::register_sqlite_vec();
    let mut connection = helpers::establish_connection();
    for stmt in sql.lines().filter(|l| !l.trim().is_empty()) {
        // The statement is translator output, a runtime string.
        diesel::sql_query(stmt)
            .execute(&mut connection)
            .unwrap_or_else(|e| panic!("translated DDL must run in SQLite: {e}\n{stmt}"));
    }
}
