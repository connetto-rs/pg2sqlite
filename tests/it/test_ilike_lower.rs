//! Tests for ILIKE → `lower(expr) LIKE lower(pattern)` translation.
//!
//! SQLite's built-in LIKE is case-insensitive for ASCII only when the
//! `case_sensitive_like` pragma is OFF (the default).  If any application or
//! test-runner enables that pragma, plain `LIKE` silently becomes
//! case-sensitive and ILIKE semantics are lost.  The correct translation is
//! `lower(expr) LIKE lower(pattern)`, which is pragma-independent.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

/// Default options for a server whose `LC_CTYPE` is `C`, since these tests
/// fold ASCII text.
fn ascii() -> Pg2SqliteOptions {
    helpers::case_fold_functions::with_ascii_builtins(Pg2SqliteOptions::default())
}

// ESCAPE and the lower() fold (R91)

use crate::helpers::run_translated as run_translated_helper;

/// The other direction of the same fold: `'a%bc' ILIKE 'aX%b_' ESCAPE 'X'` is
/// true in PostgreSQL, since `X%` is a literal percent, and the unlowered
/// escape turned it back into a live wildcard chased by a literal `x`.
#[test]
fn an_escaped_wildcard_survives_the_lowering() {
    let rows = run_translated_helper::run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT);
         INSERT INTO t (id, s) VALUES (1, 'a%bc');
         SELECT count(*) FROM t WHERE s ILIKE 'aX%b_' ESCAPE 'X';",
        &ascii(),
    );
    assert_eq!(rows, vec![Some("1".to_string())], "the escaped percent must stay a literal");
}

/// An escape character whose lowering is not one character would shift the
/// pattern instead of escaping in it, so it is refused rather than folded.
#[test]
fn an_escape_whose_lowering_grows_is_refused() {
    let error = BothCatalogs::default()
        .sql("SELECT 'a' ILIKE 'a' ESCAPE 'İ';")
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("a length-changing fold cannot escape anything")
        .to_string();
    assert!(error.contains("escape"), "the refusal must name the construct: {error}");
}

/// A parenthesized empty escape switches escaping off through the lowering
/// too, so the clause is dropped rather than emitted for a SQLite that rejects
/// the empty spelling.
#[test]
fn a_parenthesized_empty_ilike_escape_drops_the_clause() {
    let rows = run_translated_helper::run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT);
         INSERT INTO t (id, s) VALUES (1, 'a\\b');
         SELECT count(*) FROM t WHERE s ILIKE 'A\\B' ESCAPE ('');",
        &ascii(),
    );
    assert_eq!(
        rows,
        vec![Some("1".to_string())],
        "the backslash is a literal once escaping is off"
    );
}
