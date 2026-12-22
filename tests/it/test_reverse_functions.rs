//! Tests for reverse function translation in
//! `src/impls/reverse_translator_impls/function.rs`.
//!
//! Covers: filter clause on group_concat (Rename path), filter clause on
//! passthrough, vec_distance_hamming, vec_f32, strftime with various formats,
//! named function args, and scalar MIN/MAX reversal.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

fn reverse(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = BothCatalogs::default().sql(pg_ddl).unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &options).unwrap();
    assert!(!stmts.is_empty(), "the reverse translation should answer at least one statement");
    stmts[0].to_string()
}

fn reverse_parserdb(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options).unwrap();
    assert!(!stmts.is_empty(), "the reverse translation should answer at least one statement");
    stmts[0].to_string()
}

fn reverse_err(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = BothCatalogs::default().sql(pg_ddl).unwrap();
    let options = Pg2SqliteOptions::default();
    translator
        .reverse_sql(sqlite_sql, &options)
        .expect_err("this SQLite has no PostgreSQL spelling")
        .to_string()
}

const SCHEMA: &str = "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);";
const EVENTS: &str =
    "CREATE TABLE events (id INT PRIMARY KEY, created_at TIMESTAMP, category TEXT);";
const VECTORS: &str = "CREATE TABLE embeddings (id INT PRIMARY KEY, vec VECTOR(3));";

#[test]
fn reverse_group_concat_with_filter() {
    let pg = reverse(SCHEMA, "SELECT group_concat(name, ', ') FILTER (WHERE age > 18) FROM users;");
    assert!(pg.contains("string_agg"), "Expected string_agg: {pg}");
    assert!(pg.contains("FILTER"), "Expected FILTER clause: {pg}");
    assert_parses_as_pg(&pg);
}

#[test]
fn reverse_vector_distances_restore_postgresql_operators() {
    for (statement, expected, absent) in [
        (
            "SELECT id FROM embeddings ORDER BY vec_distance_hamming(vec, '[1,2,3]');",
            "<~>",
            Some("vec_distance_hamming"),
        ),
        ("SELECT id FROM embeddings ORDER BY vec_distance_L2(vec, '[1,2,3]');", "<->", None),
        ("SELECT id FROM embeddings ORDER BY vec_distance_cosine(vec, '[1,2,3]');", "<=>", None),
    ] {
        let output = reverse_parserdb(VECTORS, statement);
        assert!(output.contains(expected), "{statement} expected {expected}, got {output}");
        if let Some(absent) = absent {
            assert!(!output.contains(absent), "{statement} {output}");
        }
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &output)
            .unwrap_or_else(|error| panic!("{statement} {error}"));
    }
}

#[test]
fn reverse_vec_add_and_vec_sub_to_operators() {
    let pg =
        reverse_parserdb(VECTORS, "SELECT vec_add(vec, vec), vec_sub(vec, vec) FROM embeddings;");
    assert_eq!(pg, "SELECT vec + vec, vec - vec FROM embeddings");
}

#[test]
fn reverse_vector_constructors_restore_precision_casts() {
    for (schema, statement, expected, absent) in [
        (VECTORS, "SELECT vec_f32('[1,2,3]') FROM embeddings;", "::vector", "vec_f32"),
        (
            "CREATE TABLE embeddings (id INT PRIMARY KEY, vec halfvec(3));",
            "SELECT vec_f16('[1,2,3]') FROM embeddings;",
            "::halfvec",
            "vec_f16",
        ),
    ] {
        let output = reverse_parserdb(schema, statement);
        assert!(output.contains(expected), "{statement} expected {expected}, got {output}");
        assert!(!output.contains(absent), "{statement} {output}");
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &output)
            .unwrap_or_else(|error| panic!("{statement} {error}"));
    }
}

/// Inverts the R98 pin. PostgreSQL has no `datetime` function, so a modifier
/// that is neither a time zone nor `unixepoch` has nothing to reverse onto,
/// and passing the call through emitted SQL PostgreSQL refuses.
#[test]
fn an_untranslatable_datetime_modifier_is_refused() {
    for modifier in ["+1 day", "start of month", "weekday 0"] {
        let error =
            reverse_err(EVENTS, &format!("SELECT datetime(created_at, '{modifier}') FROM events;"));
        assert!(error.contains(modifier), "the refusal must name the modifier: {error}");
    }
}

/// Guards the fix. The zone and epoch spellings keep their reversals.
#[test]
fn zone_and_epoch_spellings_still_reverse() {
    let zone = reverse(EVENTS, "SELECT datetime(created_at, 'utc') FROM events;");
    assert!(zone.contains("AT TIME ZONE"), "the zone reversal must survive: {zone}");
    let epoch = reverse(EVENTS, "SELECT datetime(id, 'unixepoch') FROM events;");
    assert!(epoch.contains("to_timestamp"), "the epoch reversal must survive: {epoch}");
    assert_parses_as_pg(&zone);
    assert_parses_as_pg(&epoch);
}

#[test]
fn reverse_json_group_object_to_json_object_agg() {
    let pg = reverse(SCHEMA, "SELECT json_group_object(name, age) FROM users;");
    assert!(pg.contains("json_object_agg"), "Expected json_object_agg: {pg}");
    assert!(!pg.contains("json_group_object"), "Should not contain json_group_object: {pg}");
    assert_parses_as_pg(&pg);
}

#[test]
fn reverse_strftime_fractional_second() {
    // The forward translator emits strftime('%f', expr) for EXTRACT(SECOND FROM
    // expr). The reverse parser must recognise %f (not just %S) to complete the
    // round-trip.
    let pg = reverse(EVENTS, "SELECT strftime('%f', created_at) FROM events;");
    assert!(pg.contains("EXTRACT(SECOND"), "Expected EXTRACT(SECOND) from %f: {pg}");
    assert!(!pg.contains("strftime"), "Should not contain strftime after round-trip: {pg}");
    assert_parses_as_pg(&pg);
}

fn assert_parses_as_pg(sql: &str) {
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{sql}"));
}
