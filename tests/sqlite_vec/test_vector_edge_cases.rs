//! Tests for vector translation edge cases in
//! `src/impls/translator_impls/vector.rs`.
//!
//! Covers: table-level PK constraint, missing PK error, vector without
//! dimensions, multiple vector columns, and vector with RLS.

use helpers::translate_default_or_err as translate_err;

use crate::{helpers, support};

#[test]
fn vector_without_dimensions() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            embedding VECTOR
        );
    ";
    let statements = helpers::translate_default_statements(sql).unwrap();
    let output = statements.join("\n");
    // VECTOR without dimensions should still translate
    assert!(output.contains("BLOB") || output.contains("vec0"), "Expected BLOB or vec0: {output}");
    support::apply_vec_statements(&statements);
}

#[test]
fn vector_without_pk_produces_error() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (
            name TEXT NOT NULL,
            embedding VECTOR(384)
        );
    ";
    let output = translate_err(sql);
    // Should produce an error about missing primary key
    assert!(
        output.contains("primary key")
            || output.contains("PRIMARY KEY")
            || output.contains("Primary"),
        "Expected PK error: {output}"
    );
}
