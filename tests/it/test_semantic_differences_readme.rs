//! F26: the README's `Semantic differences` section, held to its own claims.
//!
//! Every bullet states what one engine answers or what the crate emits.
//! Prose cannot check itself, so each claim about SQLite is executed here and
//! each claim about the emitted SQL is translated here. What is left unchecked
//! is the PostgreSQL half, which was measured on PostgreSQL 17 when the
//! section was written and is quoted in the plan.
//!
//! A README claim that stops being true is worse than no claim, because a
//! reader has no way to tell.

use diesel::Connection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

/// What SQLite answers for `expression`, rendered the way SQLite renders it,
/// with `None` for SQL NULL.
///
/// The cast matters: reading the value through a host language would render
/// the float itself, and the README quotes what SQLite prints.
fn sqlite_answers(expression: &str) -> Option<String> {
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    crate::helpers::raw_query::query_value::<Option<String>>(
        &mut connection,
        &format!("SELECT CAST({expression} AS TEXT)"),
        [],
    )
    .expect("expression")
}

fn translate(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a statement")
}

fn translate_parserdb(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a statement")
}

/// None of the three is translated away, which is why the section calls them
/// differences rather than defects.
#[test]
fn none_of_the_three_is_rewritten() {
    assert!(translate_parserdb("SELECT 1 / 0;").contains("1 / 0"));
    assert!(
        translate_parserdb("SELECT CAST('12abc' AS INTEGER);").contains("CAST('12abc' AS INTEGER)")
    );
    assert!(
        translate_parserdb("SELECT 9223372036854775807 + 1;").contains("9223372036854775807 + 1")
    );
}

// --- now() ------------------------------------------------------------------

/// What SQLite answers for the translation of the PostgreSQL `expression`.
fn translated_answer(expression: &str) -> String {
    let translated = translate(&format!("SELECT {expression};"));
    let projection = translated.strip_prefix("SELECT ").expect("a projection");
    sqlite_answers(projection).expect("a value")
}

#[test]
fn now_and_current_timestamp_answer_utc_text_with_microseconds() {
    for expression in ["now()", "CURRENT_TIMESTAMP"] {
        let answer = translated_answer(expression);
        assert!(answer.ends_with("+00:00"), "{expression}: {answer}");
        assert_eq!(
            answer.len(),
            "2026-08-08 15:08:14.123000+00:00".len(),
            "{expression}: {answer}"
        );
    }
}
