//! Tests for SQL data type alias mappings from PostgreSQL to SQLite.
//!
//! Covers integer, float, numeric, binary, text, bit, and temporal type
//! aliases, typed string literals, and a Diesel end-to-end integration test.

use diesel::{connection::SimpleConnection, prelude::*};
use helpers::translate_sql;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

fn translate_ok(sql: &str) -> String {
    translate_sql(sql, &Pg2SqliteOptions::default()).expect("should translate")
}

fn translate_err(sql: &str) -> String {
    translate_sql(sql, &Pg2SqliteOptions::default()).expect_err("should fail")
}

#[test]
fn bigint_maps_to_integer() {
    let pg = "CREATE TABLE t (id INT PRIMARY KEY, col BIGINT);";
    let out = translate_ok(pg);
    assert!(out.contains("INTEGER"), "BIGINT should map to INTEGER, got: {out}");
    assert!(!out.contains("BIGINT"), "Output should not contain BIGINT, got: {out}");
    execute_pg(pg);
}

/// NUMERIC and DECIMAL are emitted as an INTEGER holding minor units rather
/// than a REAL, which is what keeps decimal arithmetic exact. See decision D1
/// and `tests/it/test_numeric_scaled_integer.rs` for the values.
#[test]
fn numeric_maps_to_a_scaled_integer() {
    let pg = "CREATE TABLE t (id INT PRIMARY KEY, col NUMERIC(10,2));";
    let out = translate_ok(pg);
    assert!(out.contains("col INTEGER"), "NUMERIC should map to INTEGER, got: {out}");
    assert!(!out.contains("NUMERIC"), "Output should not contain NUMERIC, got: {out}");
    execute_pg(pg);
}

#[test]

fn tsvector_maps_to_text() {
    let pg = "CREATE TABLE t (id INT PRIMARY KEY, col TSVECTOR);";
    let out = translate_ok(pg);
    assert!(out.contains("TEXT"), "TSVECTOR should map to TEXT, got: {out}");
    assert!(!out.contains("TSVECTOR"), "Output should not contain TSVECTOR, got: {out}");
    execute_pg(pg);
}

#[test]

fn date_typed_string_translates() {
    let pg = "SELECT DATE '1999-01-01';";
    let out = translate_ok(pg);
    assert!(!out.is_empty(), "DATE typed string should translate, got: {out}");
    execute_pg(pg);
}

#[test]
fn array_type_errors_without_a_representation() {
    let err = translate_err("CREATE TABLE t (id INT PRIMARY KEY, arr INT[]);");
    assert!(err.contains("with_array_representation"), "Expected Array error, got: {err}");
}

/// PostgreSQL resolves `FLOAT(p)` to `real` up to p of 24 and to `double
/// precision` above it, verified on PostgreSQL 16 through
/// `information_schema`, and refuses p of 54 or more. SQLite has one floating
/// type, so every width lands on `REAL` and nothing is lost.
///
/// Asserted through `pragma_table_info` rather than the emitted text, and the
/// emitted table is STRICT, so a width that failed to map would be refused at
/// CREATE time.
#[test]
fn float_with_a_precision_maps_to_real() {
    let statements = BothCatalogs::default()
        .sql(
            "CREATE TABLE widths (
                 id INT PRIMARY KEY,
                 narrow FLOAT(1),
                 single FLOAT(24),
                 wide FLOAT(25),
                 widest FLOAT(53),
                 bare FLOAT
             );",
        )
        .expect("script should parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("every FLOAT width should translate: {error}"))
        .into_vec();

    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        // Emitted DDL is the artifact under test, so it runs as text.
        diesel::sql_query(statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("emitted DDL failed: {error}\n{statement}"));
    }

    #[derive(QueryableByName)]
    struct ColumnInfo {
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        declared: String,
    }

    // A pragma has no diesel DSL form, so the column types are read as text.
    let columns = diesel::sql_query(
        "SELECT name, type AS declared FROM pragma_table_info('widths') WHERE name <> 'id'",
    )
    .load::<ColumnInfo>(&mut connection)
    .expect("pragma should read");

    assert_eq!(columns.len(), 5, "every declared width should reach the table");
    for column in columns {
        assert_eq!(column.declared, "REAL", "{} should be stored as REAL", column.name);
    }
}
fn execute_pg(pg_sql: &str) {
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql(pg_sql)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{s}"));
    }
}
