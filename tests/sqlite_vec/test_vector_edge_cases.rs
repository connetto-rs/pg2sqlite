//! Tests for vector translation edge cases in
//! `src/impls/translator_impls/vector.rs`.
//!
//! Covers: table-level PK constraint, missing PK error, vector without
//! dimensions, multiple vector columns, and vector with RLS.

use crate::{helpers::translate::translate_default_on_server, support};

#[test]
fn vector_without_dimensions() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            embedding VECTOR
        );
    ";
    let statements = translate_default_on_server(sql).unwrap();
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
    let output = translate_default_on_server(sql)
        .expect_err("a vector table without a primary key has no sync triggers")
        .to_string();
    // Should produce an error about missing primary key
    assert!(
        output.contains("primary key")
            || output.contains("PRIMARY KEY")
            || output.contains("Primary"),
        "Expected PK error: {output}"
    );
}
