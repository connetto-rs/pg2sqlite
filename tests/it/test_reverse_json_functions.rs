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

// --- json(x) -> CAST(x AS JSONB) ---

#[test]
fn json_validates_and_casts_to_jsonb() {
    assert_emits("SELECT json(s) FROM t", "CAST(s AS JSONB)");
}

// --- json_set / json_insert with path conversion ---

#[test]
fn json_set_single_key_path() {
    // The value must be typed as jsonb for jsonb_set.
    assert_emits("SELECT json_set(payload, '$.a', 1) FROM t", "to_jsonb(1)");
}

#[test]
fn json_set_nested_path() {
    assert_emits("SELECT json_set(payload, '$.a.b', 1) FROM t", "to_jsonb(1)");
}

#[test]
fn json_insert_single_key_path() {
    assert_emits("SELECT json_insert(payload, '$.a', 1) FROM t", "to_jsonb(1)");
}

#[test]
fn json_insert_nested_path() {
    assert_emits("SELECT json_insert(payload, '$.a.b', 1) FROM t", "to_jsonb(1)");
}

// --- json_remove(j, '$.path') -> j #- '{path}' ---

#[test]
fn json_remove_single_key() {
    assert_emits("SELECT json_remove(payload, '$.a') FROM t", "#- '{a}'");
}

#[test]
fn json_remove_nested_path() {
    assert_emits("SELECT json_remove(payload, '$.a.b') FROM t", "#- '{a,b}'");
}

/// A quoted label is a JSON string, and the key it decodes to is quoted in the
/// `text[]` path wherever PostgreSQL would read it as something else.
#[test]
fn json_remove_reads_a_quoted_label_as_a_json_string() {
    for (path, want) in [
        (r#"$."a.b".c"#, "#- '{a.b,c}'"),
        (r#"$."\u00e9\/x""#, "#- '{é/x}'"),
        (r#"$."a\"b\\c""#, r#"#- '{"a\"b\\c"}'"#),
        (r#"$."a b""#, r#"#- '{"a b"}'"#),
        (r#"$."null""#, r#"#- '{"null"}'"#),
        ("$.\"\"", r#"#- '{""}'"#),
        ("$.\"\\b\\f\\n\\r\\t\"", "#- '{\"\u{8}\u{c}\n\r\t\"}'"),
        // `array_out` quotes only the blanks `array_in` trims.
        (r#"$."a\u00a0b""#, "#- '{a\u{a0}b}'"),
    ] {
        assert_emits(&format!("SELECT json_remove(payload, '{path}') FROM t"), want);
    }
}

/// An array step, the whole document, an empty bare label and a label that
/// is not a JSON string have no `text[]` path.
#[test]
fn json_remove_refuses_a_path_without_object_keys() {
    for path in ["$", "$.a[0]", "$.", "$..a", r#"$."a"#, r#"$."a\x""#, r#"$."\u00zz""#, "$x"] {
        assert_rejected_with(&format!("SELECT json_remove(payload, '{path}') FROM t"), "path");
    }
}

/// SQLite reads an arrow's text operand starting with `$` as a path.
#[test]
fn an_arrow_path_becomes_the_path_operator() {
    assert_emits("SELECT payload -> '$.a' FROM t", "#> '{a}'");
    assert_emits("SELECT payload ->> '$.\"a,b\"' FROM t", r#"#>> '{"a,b"}'"#);
    assert_emits("SELECT payload -> 'a' FROM t", "-> 'a'");
    assert_rejected_with("SELECT payload -> '$[0]' FROM t", "path");
}

// --- json_extract(j, '$.path') is refused (E2) ---
// Neither #> nor #>> preserves all SQLite value types faithfully.

#[test]
fn json_extract_is_refused() {
    assert_rejected_with("SELECT json_extract(payload, '$.a') FROM t", "json_extract");
}

#[test]
fn json_extract_nested_path_is_also_refused() {
    assert_rejected_with("SELECT json_extract(payload, '$.a.b') FROM t", "json_extract");
}

// --- json_quote(x) -> to_jsonb(x) ---

#[test]
fn json_quote_becomes_to_jsonb() {
    assert_emits("SELECT json_quote(s) FROM t", "to_jsonb(s)");
}

// --- json_valid(x) -> x IS JSON ---

#[test]
fn json_valid_becomes_is_json() {
    assert_emits("SELECT json_valid(s) FROM t", "IS JSON");
}

// --- json_patch(a, b) -> a || b ---

#[test]
fn json_patch_becomes_concat_operator() {
    assert_emits("SELECT json_patch(payload, payload) FROM t", "||");
}

// --- simple renames (regression guards) ---

#[test]
fn json_type_one_arg_is_refused_with_vocabulary_explanation() {
    // PostgreSQL's vocabulary collapses SQLite's six type names; no static
    // rewrite is faithful.
    let err =
        rev("SELECT json_type(payload) FROM t").expect_err("json_type one-arg must be refused");
    assert!(err.to_string().contains("number"), "error must name 'number': {err}");
}

#[test]
fn json_type_one_arg_non_jsonb_column_is_also_refused() {
    let err = rev("SELECT json_type(n) FROM t")
        .expect_err("json_type one-arg must be refused regardless of column type");
    assert!(err.to_string().contains("number"), "error must name 'number': {err}");
}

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

/// A path this crate cannot convert is refused rather than dropped, which would
/// silently ask for the type of the whole document.
#[test]
fn json_type_at_an_unconvertible_path_is_refused() {
    let error = rev("SELECT json_type(payload, '$.a[0]') FROM t")
        .expect_err("an array index has no text-path form");
    assert!(error.to_string().contains("path"), "got: {error}");
}

#[test]
fn json_group_array_renames_to_json_agg() {
    assert_emits("SELECT json_group_array(s) FROM t", "json_agg(s)");
}

#[test]
fn json_array_renames_to_json_build_array() {
    assert_emits("SELECT json_array(s) FROM t", "json_build_array(s)");
}

// --- rejections ---

#[test]
fn json_set_with_non_literal_path_is_rejected() {
    assert_rejected_with(
        "SELECT json_set(payload, json_extract(payload, '$.key'), 1) FROM t",
        "JSON path must be a string literal",
    );
}

#[test]
fn json_extract_with_array_index_path_is_rejected() {
    assert_rejected_with("SELECT json_extract(payload, '$[0]') FROM t", "json_extract");
}

#[test]
fn json_remove_with_array_index_path_is_rejected() {
    assert_rejected_with("SELECT json_remove(payload, '$[0]') FROM t", "simple dotted literal");
}

// H8: `json_array_length` must dispatch by column type. PostgreSQL has
// `json_array_length(json)` and `jsonb_array_length(jsonb)` as distinct
// overloads. The former REVERSE_RENAMES entry unconditionally renamed to
// `jsonb_array_length`, which broke json-typed callers. The fix is
// type-sensitive: JSONB-typed arguments use jsonb_array_length, all others
// use json_array_length.

/// When the argument is a JSONB column, json_array_length must emit
/// jsonb_array_length so PostgreSQL finds the right overload.
#[test]
fn json_array_length_uses_jsonb_form_for_jsonb_column() {
    // The test schema declares payload as JSONB.
    let out = rev("SELECT json_array_length(payload) FROM t")
        .expect("json_array_length must reverse successfully");
    assert!(
        out.contains("jsonb_array_length("),
        "JSONB column must use jsonb_array_length, got: {out}"
    );
}

/// When the argument is not a known JSONB column, json_array_length must
/// stay as json_array_length, preserving the json overload for json-typed
/// or unknown-typed callers.
#[test]
fn json_array_length_passes_through_for_non_jsonb_column() {
    // s is declared TEXT, not JSONB, so the type check does not match.
    let out = rev("SELECT json_array_length(s) FROM t")
        .expect("json_array_length must reverse successfully for non-jsonb arg");
    assert!(
        out.contains("json_array_length("),
        "non-JSONB arg must stay as json_array_length, got: {out}"
    );
    assert!(
        !out.contains("jsonb_array_length"),
        "non-JSONB arg must not become jsonb_array_length, got: {out}"
    );
}
