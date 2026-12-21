//! Tests for reverse translation error paths in
//! `src/impls/reverse_translator_impls/`.
//!
//! Covers:
//! - RLS table in JOIN -> error
//! - RLS table in subquery -> error
//! - RLS table in UPDATE FROM -> error
//! - RLS table in DELETE USING -> error
//! - RLS table with custom suffix -> error
//! - Multiple statements via reverse_sql() -> all translated
//! - Parser error in reverse_sql -> ParserError variant

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

#[test]
fn cte_alias_with_custom_rls_suffix_is_allowed() {
    let translator =
        Pg2Sqlite::default().sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT);").unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default().with_rls_table_suffix("_backing");

    let result = translator.reverse_sql(
        "WITH users_backing AS (SELECT id, name FROM users) SELECT * FROM users_backing;",
        &schema,
        &options,
    );

    assert!(
        result.is_ok(),
        "CTE aliases ending with custom RLS suffix should be allowed: {result:?}"
    );
}

#[test]
fn rls_table_with_custom_suffix_produces_error() {
    let translator =
        Pg2Sqlite::default().sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT);").unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default().with_rls_table_suffix("_backing");

    let result = translator.reverse_sql("SELECT * FROM users_backing;", &schema, &options);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("users_backing") && err.contains("_backing"),
        "Expected RLS table detected with custom suffix, got: {err}"
    );
}

#[test]
fn reverse_sql_translates_multiple_statements() {
    let translator =
        Pg2Sqlite::default().sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT);").unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();

    let result = translator
        .reverse_sql("SELECT * FROM users; SELECT id FROM users WHERE id = 1;", &schema, &options)
        .unwrap();
    assert_eq!(result.len(), 2, "Expected 2 translated statements, got: {}", result.len());
}

#[test]
fn reverse_sql_with_invalid_sql_produces_parser_error() {
    let translator =
        Pg2Sqlite::default().sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT);").unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();

    let result = translator.reverse_sql("NOT VALID SQL !!!", &schema, &options);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("Parser error"), "Expected parser error, got: {err}");
}
