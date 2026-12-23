//! `to_json` and `to_jsonb` convert a value INTO JSON, which is the opposite of
//! what SQLite's `json()` does.
//!
//! `json(x)` requires x to already be valid JSON text and fails otherwise, so
//! the name-only rename turned `to_json(s)` over `'hello'` into `malformed
//! JSON`. `json_quote` is the conversion, measured on SQLite 3.51.1: `'hello'`
//! becomes `"hello"`, `42` stays `42`, and a value that already carries the
//! JSON subtype passes through unchanged.
//!
//! One behaviour needs more than the rename. PostgreSQL's `to_json(NULL)` is
//! SQL NULL, while `json_quote(NULL)` is the three-character text `null`, so
//! the translation has to preserve NULL itself.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{catalogs::BothCatalogs, translate::translate_default_on_server};

fn translate_err(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&crate::helpers::jsonb_functions::with_functions(
            Pg2SqliteOptions::default(),
        ))
        .expect_err("expected a translation error")
        .to_string()
}

/// `to_json` takes exactly one argument, and the two-argument `to_json(x, y)`
/// PostgreSQL does not have must not translate to something that runs.
#[test]
fn to_json_with_the_wrong_arity_is_rejected() {
    let error = Pg2Sqlite::default()
        .sql("SELECT to_json('a', 'b');")
        .expect("parse")
        .translate_to_sql(&crate::helpers::jsonb_functions::with_functions(
            Pg2SqliteOptions::default(),
        ))
        .expect_err("expected a translation error")
        .to_string();
    assert!(!error.is_empty(), "expected a rejection");
}

/// A vector is stored as packed floats, which has no text form in SQL, so the
/// statement is refused rather than failing on SQLite's BLOB refusal.
#[test]
fn a_json_constructor_over_a_vector_is_refused() {
    let error = translate_default_on_server(
        "CREATE EXTENSION vector;
         CREATE TABLE e (id INT PRIMARY KEY, v vector(3));
         SELECT json_build_array(v) FROM e;",
    )
    .expect_err("expected a translation error")
    .to_string();
    assert!(error.contains("vector"), "the refusal must name the type: {error}");
}

/// PostgreSQL refuses a document as an object key.
#[test]
fn a_json_document_as_an_object_key_is_refused() {
    let error = translate_err(
        "CREATE TABLE t (id INT PRIMARY KEY, doc JSONB);
         SELECT json_build_object(doc, 1) FROM t;",
    );
    assert!(error.contains("key"), "the refusal must say the key is the problem: {error}");
}

/// Rendering a bytea reads it twice, and a scalar subquery may answer
/// differently each time, so it is refused rather than read twice.
#[test]
fn a_bytea_read_by_a_scalar_subquery_is_refused() {
    let error = translate_err(
        "CREATE TABLE t (id INT PRIMARY KEY, b BYTEA);
         SELECT json_build_array((SELECT b FROM t LIMIT 1)) FROM t;",
    );
    assert!(error.contains("json_build_array"), "the refusal must name the call: {error}");
}

/// A subquery over a table function declares no type, so the conversion is
/// refused rather than guessed, as it is for a column of such a relation.
#[test]
fn a_scalar_subquery_with_no_declared_type_is_refused() {
    let error = translate_err(
        "CREATE TABLE t (id INT PRIMARY KEY);
         SELECT json_build_array((SELECT n FROM generate_series(1, 2) AS g(n) LIMIT 1)) FROM t;",
    );
    assert!(error.contains("inspectable definition"), "the refusal must name the cause: {error}");
}
