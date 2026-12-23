//! Focused tests for operator translation gaps: arithmetic, regex, ROW
//! constructor, and JSON operators.
//!
//! Each translated case asserts the exact emitted SQL and, where the result
//! does not depend on SQLITE_ENABLE_MATH_FUNCTIONS, executes the translated
//! SQL against an in-memory connection to verify the numeric or JSON value.
//!
//! Math-dependent cases (pow, sqrt) assert the SQL string only. Executing
//! them would require SQLITE_ENABLE_MATH_FUNCTIONS or a registered UDF,
//! which would test the UDF rather than the translator.

use diesel::{QueryableByName, prelude::*, sql_query, sql_types};
use helpers::{establish_connection, translate_pg};
use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions};

use crate::helpers;

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_array_representation(ArrayRepresentation::Json)
        .with_math_functions_available()
}

/// Translate `pg` with all options on and return the first user (non-PRAGMA)
/// statement.
fn tr(pg: &str) -> String {
    translate_pg(pg, &opts())
        .expect("translation must succeed")
        .into_iter()
        .find(|s| !s.starts_with("PRAGMA"))
        .expect("at least one user statement")
}

/// Translate `pg` with all options on and expect a translation error.
fn tr_err(pg: &str) -> pg2sqlite::errors::Error {
    translate_pg(pg, &opts()).expect_err("translation must fail")
}

fn tr_err_parserdb(pg: &str) -> pg2sqlite::errors::Error {
    crate::helpers::translate_pg_parserdb(pg, &opts()).expect_err("translation must fail")
}

/// Scalar integer result with column alias `r`, fetched through
/// `diesel::sql_query` because the statement under test is the translator's
/// output text.
#[derive(QueryableByName)]
struct ScalarInt {
    #[diesel(sql_type = sql_types::Integer)]
    r: i32,
}

#[test]
fn arithmetic_operators_emit_sqlite_equivalents_with_math_available() {
    for (source, expected) in [
        ("SELECT 2 ^ 3", "SELECT pow(2, 3)"),
        ("SELECT |/ 9.0", "SELECT sqrt(9.0)"),
        ("SELECT @ -5", "SELECT abs(-5)"),
        ("SELECT 5 # 3", "SELECT (5 | 3) - (5 & 3)"),
    ] {
        assert_eq!(tr(source), expected, "{source}");
    }
}

// ============================================================
// R80 phase 2: operators that used to pass through untranslated
// ============================================================

/// `^@` is PostgreSQL's starts-with operator, and the passthrough emitted
/// `s ^@ 'a'`, which SQLite refuses with `unrecognized token: "^"`. It is
/// exact prefix comparison, no pattern semantics, so it becomes substr.
#[test]
fn starts_with_operator_translates_and_answers() {
    let sql = tr("SELECT 'abc' ^@ 'ab' AS r");
    let mut conn = establish_connection();
    let hit = sql_query(&sql).load::<ScalarInt>(&mut conn).expect("^@ must run");
    assert_eq!(hit[0].r, 1, "'abc' starts with 'ab': {sql}");

    let miss = tr("SELECT 'abc' ^@ 'b' AS r");
    let rows = sql_query(&miss).load::<ScalarInt>(&mut conn).expect("^@ must run");
    assert_eq!(rows[0].r, 0, "'abc' does not start with 'b': {miss}");

    // A LIKE wildcard in the prefix is literal for ^@, which is the trap a
    // LIKE-based translation would fall into.
    let literal = tr("SELECT 'abc' ^@ '%b' AS r");
    let rows = sql_query(&literal).load::<ScalarInt>(&mut conn).expect("^@ must run");
    assert_eq!(rows[0].r, 0, "the prefix is literal, not a pattern: {literal}");
}

/// `@?` is PostgreSQL's jsonpath-exists operator. json1 has no jsonpath
/// engine, so it is refused rather than emitted as the old passthrough,
/// which failed with `unrecognized token: "@"`.
#[test]
fn jsonpath_exists_operator_is_refused() {
    let err = tr_err("SELECT '{\"a\":1}'::jsonb @? '$.a'");
    let msg = err.to_string();
    assert!(msg.contains("@?"), "the refusal should name the operator: {msg}");
}

/// The unwrap re-dispatches through the normal operator translation, so a
/// wrapped operator keeps its specific handling: `^` becomes pow and `~`
/// keeps the POSIX regex refusal.
#[test]
fn operator_syntax_redispatches_through_operator_rules() {
    let sql = tr("SELECT 2 OPERATOR(pg_catalog.^) 3");
    assert_eq!(sql, "SELECT pow(2, 3)", "wrapped ^ must become pow: {sql}");

    let err = tr_err("SELECT 'a' OPERATOR(pg_catalog.~) 'b'");
    let msg = err.to_string();
    assert!(msg.contains("POSIX regex"), "wrapped ~ keeps the regex refusal: {msg}");
}

// ============================================================
// ROW constructor
// ============================================================

#[test]
fn row_constructor_rejects_with_tuple_suggestion() {
    // ROW(a, b) as a value is unsupported; SQLite has no row type.
    let err = tr_err("SELECT ROW(1, 2)");
    let msg = err.to_string();
    assert!(msg.to_uppercase().contains("ROW"), "error must name ROW: {msg}");
    // The task requires naming the tuple-comparison workaround.
    assert!(
        msg.contains("tuple") || msg.contains("(a, b)") || msg.contains("comparison"),
        "error must suggest tuple comparison: {msg}"
    );
}

/// Historical factorial operators have no exact SQLite counterpart.
#[test]
fn historical_factorial_operators_are_refused() {
    for source in [
        "SELECT 5 !",
        "SELECT !! 5",
        "SELECT count(*)! AS n FROM (SELECT 1) AS q",
        "SELECT 1 WHERE 3 ! = 6",
    ] {
        let pg2sqlite::errors::Error::TranslationRefusal(refusal) = tr_err_parserdb(source) else {
            panic!("expected a structured translation refusal for {source}");
        };
        assert_eq!(
            refusal.direction(),
            pg2sqlite::errors::TranslationDirection::PostgreSqlToSqlite
        );
        assert_eq!(
            refusal.category(),
            pg2sqlite::errors::RefusalCategory::UnrepresentableSemantics,
            "{source}"
        );
    }
}

/// PostgreSQL geometric prefix operators have no SQLite counterpart.
#[test]
fn geometric_prefix_operators_are_refused() {
    for (source, operator) in [
        ("SELECT # NULL", "#"),
        ("SELECT @-@ NULL", "@-@"),
        ("SELECT @@ NULL", "@@"),
        ("SELECT ?- NULL", "?-"),
        ("SELECT ?| NULL", "?|"),
        ("CREATE VIEW v AS SELECT#NULL::path", "#"),
    ] {
        let pg2sqlite::errors::Error::TranslationRefusal(refusal) = tr_err_parserdb(source) else {
            panic!("expected a structured translation refusal for {source}");
        };
        assert_eq!(
            refusal.category(),
            pg2sqlite::errors::RefusalCategory::UnrepresentableSemantics,
            "{source}"
        );
        assert!(
            refusal.detail().contains(&format!("{operator} operator")),
            "{source}: {}",
            refusal.detail()
        );
    }
}
