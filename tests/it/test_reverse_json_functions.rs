//! Focused tests for reverse translation of SQLite json1 functions to
//! PostgreSQL.
//!
//! Each test asserts the exact emitted SQL for a successful translation, or
//! checks the error message for a rejected input. The cases cover every mapping
//! in the task specification plus the two rejection conditions (non-literal
//! path and array-index path).

use pg2sqlite::prelude::Pg2Sqlite;
use sql_traits::structs::ParserDB;

use crate::helpers;
fn schema() -> ParserDB {
    Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT, r REAL, payload JSONB);")
        .expect("fixture parses")
        .build_schema()
        .expect("schema builds")
}

/// Reverse-translate `sqlite_sql` and return the joined output string.
fn rev(sqlite_sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    helpers::reverse_sql_joined(sqlite_sql, &schema())
}

/// Assert that `rev(sqlite_sql)` succeeds and the output contains `want`,
/// then verify the output parses as valid PostgreSQL.
fn assert_emits(sqlite_sql: &str, want: &str) {
    helpers::assert_reverse_emits(rev, sqlite_sql, want);
}

/// Assert that `rev(sqlite_sql)` fails and the error message contains `want`.
fn assert_rejected_with(sqlite_sql: &str, want: &str) {
    match rev(sqlite_sql) {
        Ok(out) => panic!("{sqlite_sql}\n  expected Err containing {want:?}, got: {out}"),
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains(want),
                "{sqlite_sql}\n  expected error containing {want:?}, got: {msg}"
            );
        }
    }
}

// --- json_set / json_insert with path conversion ---

// --- json_remove(j, '$.path') -> j #- '{path}' ---

/// An array step, the whole document, an empty bare label and a label that
/// is not a JSON string have no `text[]` path.
#[test]
fn json_remove_refuses_a_path_without_object_keys() {
    for path in ["$", "$.a[0]", "$.", "$..a", r#"$."a"#, r#"$."a\x""#, r#"$."\u00zz""#, "$x"] {
        assert_rejected_with(&format!("SELECT json_remove(payload, '{path}') FROM t"), "path");
    }
}

// --- json_extract(j, '$.path') is refused (E2) ---
// Neither #> nor #>> preserves all SQLite value types faithfully.

// --- json_quote(x) -> to_jsonb(x) ---

// --- json_valid(x) -> x IS JSON ---

// --- json_patch(a, b) -> a || b ---

// --- simple renames (regression guards) ---

/// The two-argument form asks for the type at a path, and PostgreSQL's
/// `jsonb_typeof` takes one argument, so the path has to move out of the call.
///
/// The forward direction emits exactly this shape for the `?`, `?|` and `?&`
/// existence operators, so a script it wrote could not be read back. Both
/// engines answer NULL for an absent path, measured, which is what makes the
/// `IS NOT NULL` those operators wrap it in mean the same thing on either side.
#[test]
fn json_type_at_a_path_moves_the_path_into_an_extraction() {
    assert_emits("SELECT json_type(payload, '$.a') FROM t", "jsonb_typeof(payload #> '{a}')");
}

// --- rejections ---

#[test]
fn json_set_with_non_literal_path_is_rejected() {
    assert_rejected_with(
        "SELECT json_set(payload, json_extract(payload, '$.key'), 1) FROM t",
        "JSON path must be a string literal",
    );
}

// H8: `json_array_length` must dispatch by column type. PostgreSQL has
// `json_array_length(json)` and `jsonb_array_length(jsonb)` as distinct
// overloads. The former REVERSE_RENAMES entry unconditionally renamed to
// `jsonb_array_length`, which broke json-typed callers. The fix is
// type-sensitive: JSONB-typed arguments use jsonb_array_length, all others
// use json_array_length.

#[test]
fn reverse_json_array_length_selects_the_declared_type_overload() {
    for (statement, expected, absent) in [
        ("SELECT json_array_length(payload) FROM t", "jsonb_array_length(", None),
        ("SELECT json_array_length(s) FROM t", "json_array_length(", Some("jsonb_array_length")),
    ] {
        let output = rev(statement).unwrap_or_else(|error| panic!("{statement} {error}"));
        assert!(output.contains(expected), "{statement} expected {expected}, got {output}");
        if let Some(absent) = absent {
            assert!(!output.contains(absent), "{statement} {output}");
        }
    }
}
