//! PostgreSQL `::` casts must translate to SQLite's `CAST(x AS type)` form.
//!
//! SQLite has no `::` operator (nor `TRY_CAST` / `SAFE_CAST`), so every cast
//! the translator emits has to use the `CAST(...)` spelling. See
//! docs/double_colon_cast_translation.md.

use diesel::connection::SimpleConnection;
use helpers::{establish_connection, translate_pg};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

/// A NUMERIC column is emitted as an INTEGER of minor units, so a cast to
/// NUMERIC has to move the point rather than change a storage class. `val` here
/// belongs to no declared table, so its scale is unknown and shifting it either
/// way would be a guess. The value cases live in
/// `tests/it/test_numeric_scaled_integer.rs`, where the columns have types.
#[test]
fn double_colon_numeric_cast_needs_a_resolvable_scale() {
    let error = translate_pg(
        "CREATE TABLE t (val TEXT); SELECT val::numeric(10, 2) FROM t",
        &Pg2SqliteOptions::default(),
    )
    .expect_err("the operand's scale cannot be resolved");
    assert!(error.to_string().contains("scale"), "got: {error}");
}

/// SQLite has no cast format clause. Cloning `FORMAT` through emitted
/// `CAST(x AS TEXT FORMAT '...')`, which SQLite rejects at parse time, so the
/// translator has to refuse the cast instead.
#[test]
fn cast_with_a_format_clause_is_rejected() {
    let err = helpers::translate_pg_parserdb(
        "SELECT CAST(a AS TEXT FORMAT 'YYYY') FROM t",
        &Pg2SqliteOptions::default(),
    )
    .expect_err("a cast format clause should be rejected");
    let msg = err.to_string();
    assert!(msg.contains("cast format"), "error should name the clause, got: {msg}");
}

/// Under the JSON representation an array cast collapses to `CAST(x AS TEXT)`,
/// matching the column type the array maps to.
#[test]
fn array_cast_target_becomes_text_under_json_arrays() {
    let opts = Pg2SqliteOptions::default()
        .with_array_representation(pg2sqlite::prelude::ArrayRepresentation::Json);
    let out = translate_pg(
        "CREATE TABLE cast_array_t (a INTEGER[]); SELECT a::int[] FROM cast_array_t",
        &opts,
    )
    .expect("array cast should translate")
    .join("\n");
    assert!(out.contains("CAST(a AS TEXT)"), "{out}");
    sqlite_accepts(&out);
}

/// Execute the emitted SQL against an in-memory SQLite to prove it is accepted.
/// Called from tests that produce standard SQLite output with no extension
/// functions.
fn sqlite_accepts(sql: &str) {
    let mut conn = establish_connection();
    conn.batch_execute("CREATE TABLE t (id INTEGER, a TEXT, n INTEGER) STRICT;").unwrap();
    // A translated script arrives as one statement per line, so each is applied
    // in turn rather than as one batch, which would join them without a
    // separator.
    for statement in sql.lines().filter(|line| !line.trim().is_empty()) {
        conn.batch_execute(&format!("{statement};"))
            .unwrap_or_else(|e| panic!("emitted SQL rejected by SQLite: {e}\n{statement}"));
    }
}
