//! Tests for GROUP N: Forward function renames.
//!
//! Simple PG → SQLite function name renames.

use diesel::{Connection, connection::SimpleConnection};
use helpers::translate_sql;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

fn default_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

#[test]
fn quote_nullable_renames_to_quote() {
    let sql = "SELECT quote_nullable('hello')";
    let result = translate_sql(sql, &default_opts()).unwrap();
    let lower = result.to_lowercase();
    assert!(
        lower.contains("quote(") && !lower.contains("quote_nullable"),
        "quote_nullable should rename to quote: {result}"
    );
    sqlite_accepts(&result);
}

#[test]
fn version_renames_to_sqlite_version() {
    let sql = "SELECT version()";
    let result = translate_sql(sql, &default_opts()).unwrap();
    let lower = result.to_lowercase();
    assert!(
        lower.contains("sqlite_version("),
        "version() should rename to sqlite_version(): {result}"
    );
    sqlite_accepts(&result);
}

/// `json_type` answers `integer`, `real`, `true` and `false` where
/// `jsonb_typeof` answers `number` and `boolean`, and restoring the six names
/// needs the document a second time, so the reverse direction refuses rather
/// than answering a different word.
#[test]
fn reverse_json_type_is_refused_over_the_vocabulary() {
    let error = helpers::reverse_translate_sql("SELECT json_type('\"hello\"') FROM t")
        .expect_err("json_type has no faithful PostgreSQL form");
    assert!(error.contains("json_type"), "{error}");
}

#[test]
fn reverse_sqlite_version_to_version() {
    let result = helpers::reverse_translate_sql("SELECT sqlite_version() FROM t").unwrap();
    let lower = result.to_lowercase();
    assert!(
        lower.contains("version(") && !lower.contains("sqlite_version"),
        "sqlite_version should reverse to version: {result}"
    );
    pg_parses(&result);
}

#[test]
fn reverse_quote_to_quote_nullable() {
    let result = helpers::reverse_translate_sql("SELECT quote('hello') FROM t").unwrap();
    let lower = result.to_lowercase();
    assert!(lower.contains("quote_nullable("), "quote should reverse to quote_nullable: {result}");
    pg_parses(&result);
}

/// PostgreSQL has json_array_length natively for the json type, and the
/// jsonb spelling rejects non-jsonb arguments, so a literal argument must
/// pass through under the json name. Only a column declared jsonb picks the
/// jsonb spelling.
#[test]
fn reverse_json_array_length_passes_through_for_non_jsonb_arguments() {
    let result =
        helpers::reverse_translate_sql("SELECT json_array_length('[1,2,3]') FROM t").unwrap();
    let lower = result.to_lowercase();
    assert!(
        lower.contains("json_array_length(") && !lower.contains("jsonb_array_length("),
        "a literal argument must keep the json spelling: {result}"
    );
    pg_parses(&result);
}

/// Execute the renamed SQLite output against an in-memory connection.
fn sqlite_accepts(sql: &str) {
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    for stmt in sql.split('\n').filter(|s| !s.trim().is_empty()) {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("SQLite rejected renamed output: {e}\n{stmt}"));
    }
}

/// Parse the PostgreSQL reverse-translation output to prove it is valid PG
/// syntax.
fn pg_parses(sql: &str) {
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{sql}"));
}

#[test]
fn ascii_preserves_empty_null_and_first_character_values() {
    for (input, expected) in &[
        ("SELECT ascii('')", Some(0)),
        ("SELECT ascii(NULL)", None),
        ("SELECT ascii('a')", Some(97)),
        ("SELECT ascii('ab')", Some(97)),
    ] {
        let statements = helpers::translate_pg(input, &default_opts())
            .unwrap_or_else(|error| panic!("{input} {error}"));
        let output = statements
            .into_iter()
            .find(|statement| !statement.starts_with("PRAGMA"))
            .unwrap_or_else(|| panic!("{input} missing SELECT"));
        let mut connection = diesel::sqlite::SqliteConnection::establish(":memory:")
            .unwrap_or_else(|error| panic!("{input} {error}"));
        let value: Option<i64> =
            crate::helpers::raw_query::query_value(&mut connection, &output, [])
                .unwrap_or_else(|error| panic!("{input} {error}"));
        assert_eq!(value, *expected, "{input} {output}");
    }
}
