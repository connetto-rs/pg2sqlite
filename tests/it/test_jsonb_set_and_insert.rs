//! `jsonb_set` and `jsonb_insert` need their arguments translated, not just
//! their names.
//!
//! Two defects came from the name-only rename, and the second is worse than the
//! one the review found. PostgreSQL takes a `text[]` path where SQLite takes a
//! JSONPath string, so `json_set(payload, '{a}', '2')` fails with `bad JSON
//! path: '{a}'`. And PostgreSQL's value argument is `jsonb`, so `'2'` is the
//! NUMBER 2, while SQLite's `json_set` treats a text argument as a STRING:
//! measured, `json_set('{"a":1}', '$.a', '2')` yields `{"a":"2"}` where
//! PostgreSQL yields `{"a": 2}`. The value has to be wrapped in `json(...)`.
//!
//! The mapping of the fourth argument was measured against both databases:
//!
//! | PostgreSQL | SQLite |
//! | --- | --- |
//! | `jsonb_set(t, p, v)` | `json_set` |
//! | `jsonb_set(t, p, v, false)` | `json_replace`, which leaves a missing path alone exactly as PostgreSQL does |
//! | `jsonb_insert(t, p, v)` | `json_insert` |
//! | `jsonb_insert(t, p, v, true)` | no equivalent, since SQLite cannot insert after an array element |

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

fn translate(pg: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    Pg2Sqlite::default()
        .sql(pg)?
        .translate_to_sql(&crate::helpers::jsonb_functions::with_functions(
            Pg2SqliteOptions::default(),
        ))
        .map(pg2sqlite::script::Script::into_vec)
}

/// The document the last statement returns.
fn run_translated(pg: &str) -> String {
    run_translated_with(
        pg,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
    .pop()
    .expect("the probe should return a row")
    .expect("the probe should return a document")
}

fn translate_err(pg: &str) -> String {
    translate(pg).expect_err("expected a translation error").to_string()
}

/// The path becomes JSONPath and the document is updated.
#[test]
fn jsonb_set_updates_the_document() {
    assert_eq!(run_translated("SELECT jsonb_set('{\"a\":1}', '{a}', '2');"), r#"{"a": 2}"#);
}

/// The value is JSON, not text. Without the `json(...)` wrapper this returns
/// `{"a":"2"}`, which is a wrong result rather than a failure.
#[test]
fn jsonb_set_keeps_the_value_typed_as_json() {
    let updated = run_translated("SELECT jsonb_set('{\"a\":1}', '{a}', '2');");
    assert!(!updated.contains(r#""2""#), "the value must stay a number, got {updated}");
}

/// A nested path joins with dots.
#[test]
fn a_nested_path_is_translated() {
    assert_eq!(
        run_translated("SELECT jsonb_set('{\"a\":{\"b\":1}}', '{a,b}', '2');"),
        r#"{"a": {"b": 2}}"#
    );
}

/// `create_if_missing` defaults to true, so a missing key is added.
#[test]
fn jsonb_set_creates_a_missing_key_by_default() {
    assert_eq!(run_translated("SELECT jsonb_set('{\"a\":1}', '{b}', '2');"), r#"{"a": 1, "b": 2}"#);
}

/// `create_if_missing = false` is `json_replace`, which leaves a missing path
/// untouched, matching PostgreSQL rather than erroring.
#[test]
fn create_if_missing_false_becomes_json_replace() {
    assert_eq!(run_translated("SELECT jsonb_set('{\"a\":1}', '{b}', '2', false);"), r#"{"a": 1}"#);
    assert_eq!(run_translated("SELECT jsonb_set('{\"a\":1}', '{a}', '2', true);"), r#"{"a": 2}"#);
}

/// `jsonb_insert` adds a key that is absent.
#[test]
fn jsonb_insert_adds_a_missing_key() {
    assert_eq!(
        run_translated("SELECT jsonb_insert('{\"a\":1}', '{b}', '2');"),
        r#"{"a": 1, "b": 2}"#
    );
}

/// `insert_after` has no SQLite counterpart, so it is refused rather than
/// ignored.
#[test]
fn insert_after_is_rejected() {
    let error = translate_err("SELECT jsonb_insert('{\"a\":[1,2]}', '{a,0}', '9', true);");
    assert!(!error.is_empty(), "expected a rejection");
}

/// A numeric path element is ambiguous: PostgreSQL reads it as an array index
/// or an object key depending on the document at run time, and JSONPath has to
/// choose one at translation time. Both readings were measured against
/// PostgreSQL 16, `'{arr,0}'` indexing an array and `'{0}'` naming the key
/// `"0"`, so it is refused rather than guessed.
#[test]
fn a_numeric_path_element_is_rejected() {
    let error = translate_err("SELECT jsonb_set('{\"arr\":[1,2]}', '{arr,0}', '9');");
    assert!(
        error.contains("arr,0") || error.to_lowercase().contains("index"),
        "expected the error to explain the ambiguity, got {error}"
    );
}

/// A quoted number is the same `text[]` element as a bare one, and `-1` counts
/// from the end of an array, so both are as ambiguous as `0`.
#[test]
fn a_quoted_or_signed_numeric_path_element_is_rejected() {
    for path in ["'{arr,\"0\"}'", "'{arr,-1}'", "ARRAY['arr', '-1']"] {
        let error = translate_err(&format!("SELECT jsonb_set('{{\"arr\":[1,2]}}', {path}, '9');"));
        assert!(error.to_lowercase().contains("index"), "{path}: {error}");
    }
}

/// PostgreSQL 18.7 refuses a NULL element with `path element at position 2 is
/// null`.
#[test]
fn a_null_path_element_is_rejected() {
    for path in ["'{a,NULL}'", "ARRAY['a', NULL]"] {
        let error = translate_err(&format!("SELECT jsonb_set('{{\"a\":1}}', {path}, '9');"));
        assert!(error.contains("NULL"), "{path}: {error}");
    }
}

/// A malformed path, a bound parameter and an `ARRAY[...]` with a computed
/// element lack the literal elements the SQLite path is written from.
#[test]
fn a_path_without_literal_elements_is_rejected() {
    for path in ["'{a,}'", "$1", "ARRAY['a', upper('b')]"] {
        let error = translate_err(&format!(
            "CREATE TABLE t (d JSONB); SELECT jsonb_set(d, {path}, '2') FROM t;"
        ));
        assert!(error.contains("needs a literal text[] path"), "{path}: {error}");
    }
}

/// A path that is not a literal cannot be converted at translation time.
#[test]
fn a_non_literal_path_is_rejected() {
    let error =
        translate_err("CREATE TABLE t (p TEXT[], d TEXT); SELECT jsonb_set(d, p, '2') FROM t;");
    assert!(!error.is_empty(), "expected a rejection");
}

/// The `ARRAY['a','b']` spelling of the path is the same thing and must work
/// too.
#[test]
fn an_array_literal_path_is_translated() {
    assert_eq!(
        run_translated("SELECT jsonb_set('{\"a\":{\"b\":1}}', ARRAY['a','b'], '2');"),
        r#"{"a": {"b": 2}}"#
    );
}

/// The path is read as `array_in` reads it, explicit bounds and an escaped
/// comma included, as PostgreSQL 18.7 reads them.
#[test]
fn an_array_in_spelling_of_the_path_is_translated() {
    assert_eq!(
        run_translated("SELECT jsonb_set('{\"a\":{\"b\":1}}', '[5:6]={a,b}', '2');"),
        r#"{"a": {"b": 2}}"#
    );
    assert_eq!(
        run_translated("SELECT '{\"a\":{\"b,c\":1}}'::jsonb #- '{a,b\\,c}';"),
        r#"{"a": {}}"#
    );
}

/// A path of nested levels names no single key, which PostgreSQL 18.7 refuses
/// with `wrong number of array subscripts` for every path write.
#[test]
fn a_path_of_nested_levels_is_refused_by_every_write() {
    for write in [
        "jsonb_set('{\"a\":{\"b\":1}}', '{{a},{b}}', '2')",
        "jsonb_insert('{\"a\":{\"b\":1}}', '{{a},{c}}', '2')",
        "'{\"a\":{\"b\":1}}'::jsonb #- '{{a},{b}}'",
    ] {
        let error = translate_err(&format!("SELECT {write};"));
        assert!(error.contains("wrong number of array subscripts"), "{write}: {error}");
    }
}
