//! Tests for function translation edge cases in
//! `src/impls/translator_impls/function.rs`.
//!
//! Covers:
//! - CONCAT with zero args -> error
//! - CONCAT_WS with <2 args -> error
//! - CONCAT with single arg -> passthrough
//! - CONCAT_WS with separator + single value -> just the value
//! - FILTER clause on aggregate -> CASE WHEN transformation
//! - string_agg -> group_concat
//! - strpos -> INSTR
//! - chr -> char

use diesel::RunQueryDsl;
use helpers::translate_sql;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

const SIMPLE_TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, val INT, flag BOOLEAN);";

/// Helper: translate SQL and return the output or error string.
fn translate(sql: &str) -> Result<String, String> {
    translate_sql(
        sql,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

fn translate_parserdb(sql: &str) -> Result<String, String> {
    helpers::translate_sql_parserdb(
        sql,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

/// Executes all statements emitted by translating `sql` against a real
/// in-memory SQLite. Use after a substring assert to prove the output is
/// accepted by SQLite, not just parseable.
fn execute_all(sql: &str) {
    helpers::execute_all(
        sql,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    );
}

#[test]
fn concat_zero_args_produces_error() {
    let sql = "CREATE TABLE t(id INT PRIMARY KEY);
               SELECT concat() FROM t;";
    let result = translate_parserdb(sql);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.contains("CONCAT requires at least one argument"),
        "Expected CONCAT args error, got: {err}"
    );
}

#[test]
fn scalar_extrema_translate_to_min_and_max() {
    for (name, input, expected_name, expected_value) in &[
        (
            "least",
            "CREATE TABLE le_test (id INT PRIMARY KEY, a INTEGER NOT NULL, b INTEGER NOT NULL);
                   SELECT LEAST(a, b) AS result FROM le_test;",
            "MIN(",
            Some(3),
        ),
        (
            "greatest",
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT);
                      SELECT greatest(a, b) FROM t;",
            "MAX",
            None,
        ),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            if let Some(expected_value) = expected_value {
                let (translated, select_sql) =
                    helpers::translate::translate_default_statements_and_first_query(input);
                assert!(select_sql.to_uppercase().contains(*expected_name), "{name} {select_sql}");
                let mut connection = helpers::apply_statements(&translated);
                diesel::sql_query("INSERT INTO le_test VALUES (1, 3, 7)")
                    .execute(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                #[derive(diesel::QueryableByName)]
                struct Row {
                    #[diesel(sql_type = diesel::sql_types::Integer)]
                    result: i32,
                }
                let rows = diesel::sql_query(select_sql)
                    .load::<Row>(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(rows[0].result, *expected_value, "{name}");
            } else {
                let output = translate(input).unwrap_or_else(|error| panic!("{name} {error}"));
                assert!(output.contains(*expected_name), "{name} {output}");
                execute_all(input);
            }
        });
        if let Err(failure) = outcome {
            panic!("{name} {failure:?}");
        }
    }
}

#[test]
fn jsonb_object_agg_is_refused() {
    // jsonb_object_agg deduplicates to last-value-per-key; json_group_object
    // keeps all values producing invalid JSON. No faithful translation exists.
    let result = translate(&format!("{SIMPLE_TABLE} SELECT jsonb_object_agg(id, val) FROM t;"));
    assert!(result.is_err(), "jsonb_object_agg must be refused: {result:?}");
    let err = result.unwrap_err();
    assert!(err.contains("jsonb_object_agg"), "refusal must name the function: {err}");
}

// ── H2: json_object_agg over an empty set ────────────────────────────────────

use crate::helpers::run_translated as run_translated_helper;

/// json_object_agg (non-jsonb) over an empty set must still return NULL.
#[test]
fn json_object_agg_over_empty_set_returns_null() {
    let rows = run_translated_helper::run_translated_with(
        "CREATE TABLE kv (k TEXT NOT NULL, v INT NOT NULL);
         SELECT json_object_agg(k, v) FROM kv;",
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    );
    assert_eq!(rows, vec![None], "json_object_agg over empty set should be NULL, got: {rows:?}");
}

/// Non-empty json_object_agg returns a JSON object.
#[test]
fn json_object_agg_over_nonempty_set_returns_json_object() {
    let rows = run_translated_helper::run_translated_with(
        "CREATE TABLE kv (k TEXT NOT NULL, v INT NOT NULL);
         INSERT INTO kv VALUES ('answer', 42);
         SELECT json_object_agg(k, v) FROM kv;",
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    );
    let text = rows.into_iter().next().flatten().expect("non-empty result must not be NULL");
    assert!(text.contains("answer"), "result must contain the key: {text}");
}

// ── R2-7: FILTER on json_agg/json_object_agg must not collect NULLs ─────────

/// json_agg(x) FILTER (WHERE x > 0) over (1, -1) must give [1], not [1,null].
/// CASE WHEN lowering stuffs a NULL for the excluded row into json_group_array.
#[test]
fn json_agg_filter_does_not_collect_nulls() {
    let rows = run_translated_helper::run_translated_with(
        "CREATE TABLE t (x INT);
         INSERT INTO t VALUES (1), (-1);
         SELECT json_agg(x) FILTER (WHERE x > 0) FROM t;",
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    );
    assert_eq!(
        rows,
        vec![Some("[1]".to_string())],
        "json_agg FILTER must exclude -1, got: {rows:?}",
    );
}
