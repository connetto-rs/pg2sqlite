//! What the text functions and pattern operators answer.
//!
//! `substring('Tom' for 2)` answered `om`, because the length was written
//! where SQLite expects the start position, and `substring(s from 'l+')`
//! answered the whole string, because PostgreSQL's regular-expression form
//! was read as a position too. `LIKE ANY` emitted SQL SQLite cannot run at
//! all. Every expected value is what PostgreSQL 17.3 answers, measured.

use pg2sqlite::prelude::{ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

fn arrays() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json)
}

/// The rows `pg` answers.
fn answer(pg: &str) -> Vec<Option<String>> {
    run_translated_with(pg, &Pg2SqliteOptions::default())
}

fn answer_parserdb(pg: &str) -> Vec<Option<String>> {
    run_translated_helper::run_translated_with_parserdb(pg, &Pg2SqliteOptions::default())
}

/// The rows `pg` answers under the JSON array representation.
fn answer_with_arrays(pg: &str) -> Vec<Option<String>> {
    run_translated_with(pg, &arrays())
}

/// The refusal `pg` earns.
fn refusal_with(pg: &str, options: &Pg2SqliteOptions) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(options)
        .expect_err("expected a refusal")
        .to_string()
}

fn refusal_with_parserdb(pg: &str, options: &Pg2SqliteOptions) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(options)
        .expect_err("expected a refusal")
        .to_string()
}

/// The refusal `pg` earns under the default options.
fn refusal(pg: &str) -> String {
    refusal_with(pg, &Pg2SqliteOptions::default())
}

fn refusal_parserdb(pg: &str) -> String {
    refusal_with_parserdb(pg, &Pg2SqliteOptions::default())
}

#[test]
fn the_length_only_substring_counts_from_the_start() {
    // PostgreSQL: To. The emitted SUBSTR('Tom', 2) answered om.
    assert_eq!(answer("SELECT substring('Tom' for 2);"), vec![Some("To".to_string())]);
    assert_eq!(answer("SELECT substring('Tom' for 0);"), vec![Some(String::new())]);
}

#[test]
fn a_substring_over_a_pattern_is_refused() {
    // PostgreSQL answers ll for substring('hello' from 'l+'); the emitted
    // SUBSTR read the pattern as a position and answered the whole string.
    let message = refusal("SELECT substring('hello' from 'l+');");
    assert!(message.to_lowercase().contains("regular-expression"), "{message}");
}

#[test]
fn an_overlay_starting_before_the_first_character_is_refused() {
    // PostgreSQL: ERROR: negative substring length not allowed, for both
    // spellings. The replica answered XYbcdef and XYabcdef.
    for start in ["0", "-1"] {
        let message =
            refusal_parserdb(&format!("SELECT overlay('abcdef' placing 'XY' from {start});"));
        assert!(message.to_lowercase().contains("first character"), "{start}: {message}");
    }
    // The positive starts stay as they were, measured on both engines.
    assert_eq!(
        answer_parserdb("SELECT overlay('abcdef' placing 'XY' from 3 for 2);"),
        vec![Some("abXYef".to_string())]
    );
}

#[test]
fn a_pattern_matched_against_any_element_of_an_array_runs() {
    // PostgreSQL: true, false, true. The emitted LIKE ANY (...) answered
    // `no such function: ANY`.
    assert_eq!(
        answer_with_arrays("SELECT 'a' LIKE ANY (ARRAY['a%', 'b%']);"),
        vec![Some("1".to_string())]
    );
    // `LIKE ALL` is refused: the parser carries the quantifier as a call to a
    // function named ALL, so the emitted statement would answer `no such
    // function: ALL`.
    let all = refusal_with("SELECT 'a' LIKE ALL (ARRAY['a%', 'b%']);", &arrays());
    assert!(all.contains("ALL"), "{all}");
    assert_eq!(
        answer_with_arrays("SELECT 'A' ILIKE ANY (ARRAY['a%']);"),
        vec![Some("1".to_string())]
    );
}

#[test]
fn a_null_character_is_refused() {
    // PostgreSQL: ERROR: null character not permitted. SQLite made a
    // one-byte NUL string that length() then answered 0 for.
    let message = refusal_parserdb("SELECT chr(0);");
    assert!(message.to_lowercase().contains("null character"), "{message}");
    // Every other code point still translates, measured on both engines.
    assert_eq!(answer_parserdb("SELECT chr(8364);"), vec![Some("€".to_string())]);
}

#[test]
fn a_null_separator_makes_the_whole_concatenation_null() {
    // PostgreSQL answers NULL whenever the separator is NULL, whatever the
    // values are. The replica answered an empty string for all-NULL values.
    assert_eq!(answer("SELECT concat_ws(NULL, NULL, NULL);"), vec![None]);
    assert_eq!(answer("SELECT concat_ws(NULL, 'a', 'b');"), vec![None]);
    // And the ordinary case is unchanged.
    assert_eq!(
        answer("SELECT concat_ws(',', NULL, 'a', NULL, 'b');"),
        vec![Some("a,b".to_string())]
    );
}
