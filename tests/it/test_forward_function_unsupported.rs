//! Tests for GROUP P: Forward function unsupported errors.
//!
//! These PG functions have no SQLite equivalent and should produce clear
//! errors.

use helpers::translate_sql;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

fn expect_unsupported(sql: &str) {
    let result = translate_sql(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err(), "Expected unsupported error for: {sql}, got: {result:?}");
}

fn expect_unsupported_parserdb(sql: &str) {
    let result = helpers::translate_sql_parserdb(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err(), "Expected unsupported error for: {sql}, got: {result:?}");
}

#[test]
fn regexp_split_to_array_unsupported() {
    expect_unsupported("SELECT regexp_split_to_array('hello world', '\\s+')");
}

#[test]
fn quote_ident_unsupported() {
    expect_unsupported("SELECT quote_ident('hello')");
}

#[test]
fn convert_unsupported() {
    expect_unsupported("SELECT convert('hello', 'UTF8', 'LATIN1')");
}

#[test]
fn log_unsupported() {
    expect_unsupported("SELECT log(10)");
}

/// `sign` used to be refused here alongside the functions SQLite genuinely
/// lacks. It does not lack this one: the maths-free bundled build answers
/// `sign` and this crate's SQLite inventory lists it unconditionally, so the
/// call now passes through. `tests/it/test_math_function_capability.rs` holds
/// the positive form and executes it.
#[test]
fn sign_is_supported_because_sqlite_has_it() {
    let emitted = translate_sql("SELECT sign(-5)", &Pg2SqliteOptions::default())
        .expect("SQLite answers sign with no build flag");
    assert!(emitted.contains("sign(-5)"), "got: {emitted}");
}

#[test]
fn justify_days_unsupported() {
    expect_unsupported("SELECT justify_days(INTERVAL '35 days')");
}

#[test]
fn json_populate_record_unsupported() {
    expect_unsupported_parserdb("SELECT json_populate_record(null::record, '{\"a\": 1}')");
}

#[test]
fn row_to_json_unsupported() {
    expect_unsupported("SELECT row_to_json(row(1, 'hello'))");
}

#[test]
fn array_append_unsupported() {
    expect_unsupported("SELECT array_append(ARRAY[1,2], 3)");
}

#[test]
fn array_dims_unsupported() {
    expect_unsupported("SELECT array_dims(ARRAY[1,2])");
}

#[test]
fn array_fill_unsupported() {
    expect_unsupported("SELECT array_fill(0, ARRAY[3])");
}

#[test]
fn host_unsupported() {
    expect_unsupported("SELECT host('192.168.1.0/24')");
}

#[test]
fn current_schemas_unsupported() {
    expect_unsupported("SELECT current_schemas(true)");
}

#[test]
fn pg_table_size_unsupported() {
    expect_unsupported_parserdb("SELECT pg_table_size('my_table')");
}
