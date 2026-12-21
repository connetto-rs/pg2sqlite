//! F33 and F34: the parts of a `to_char` template the lowering read wrongly.
//!
//! Two defects, one function. SQLite has no `%y`, so the two-digit year turned
//! the whole call into NULL. And PostgreSQL reads a template `T` as the start
//! of `TH` or `TM`, so the crate answered `2026-08-08T15` where the server it
//! is replicating answers `2026-08-08THH24`.
//!
//! Fixing the second needs the quoted literal form, which is how PostgreSQL
//! spells the ISO separator and which the validator refused outright, so the
//! lowering became a left-to-right scan rather than a blind substitution.
//!
//! Every expectation was read off PostgreSQL 17 and executed on SQLite before
//! the fix, and the pairs that must agree are asserted as one value here: the
//! translated call is run and compared to the literal PostgreSQL answered.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;
const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP);";
const INSTANT: &str = "2026-08-08 15:04:05";

fn translate(pg: &str) -> Result<Vec<String>, String> {
    helpers::translate_prefixed(TABLE, pg)
}

fn translate_err(pg: &str) -> String {
    translate(pg).expect_err("translation should be refused")
}

/// Translates `to_char(ts, template)`, runs the emitted call over one fixed
/// instant, and returns what SQLite answered.
fn formatted(template: &str) -> String {
    let statements =
        translate(&format!("SELECT to_char(ts, '{template}') FROM t;")).expect("translate");
    let probe = statements.last().expect("a statement").clone();

    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements[..statements.len() - 1] {
        connection.batch_execute(&format!("{statement};")).expect("emitted setup");
    }
    crate::helpers::raw_query::execute(
        &mut connection,
        "INSERT INTO t (id, ts) VALUES (1, ?1)",
        crate::params![INSTANT],
    )
    .expect("row");
    crate::helpers::raw_query::query_value::<Option<String>>(&mut connection, &probe, [])
        .unwrap_or_else(|error| panic!("emitted probe failed: {probe}: {error}"))
        .unwrap_or_else(|| panic!("emitted probe answered NULL: {probe}"))
}

// --- F33: the two-digit year -----------------------------------------------

/// SQLite has no `%y`, so this used to emit a call answering NULL where
/// PostgreSQL answers `26`.
#[test]
fn the_two_digit_year_is_refused() {
    let error = translate_err("SELECT to_char(ts, 'YY') FROM t;");
    assert!(error.contains("YY"), "{error}");
    assert!(error.contains("YYYY"), "the message points at the four-digit year: {error}");
}

/// A code inside a quoted run is text, not a code. PostgreSQL answers `MM 08`.
#[test]
fn a_quoted_run_is_not_scanned_for_codes() {
    assert_eq!(formatted(r#""MM" MM"#), "MM 08");
}

// --- the round trip the quoted form closes ---------------------------------

/// F20's reverse direction emits the quoted separator. With the forward
/// direction accepting it, the crate can read its own reverse output.
#[test]
fn the_quoted_separator_round_trips() {
    let schema = Pg2Sqlite::default().sql(TABLE).expect("parse").build_schema().expect("schema");
    let sqlite = translate(r#"SELECT to_char(ts, 'YYYY-MM-DD"T"HH24') FROM t;"#)
        .expect("translate")
        .pop()
        .expect("a statement");
    assert!(sqlite.contains("strftime('%Y-%m-%dT%H', ts)"), "{sqlite}");

    let back = Pg2Sqlite::default()
        .reverse_sql(&sqlite, &schema, &Pg2SqliteOptions::default())
        .expect("reverse")
        .iter()
        .map(ToString::to_string)
        .collect::<String>();
    assert!(back.contains(r#"to_char(ts, 'YYYY-MM-DD"T"HH24')"#), "{back}");

    let again = translate(&format!("{back};")).expect("the reverse output translates again");
    assert!(
        again.last().expect("a statement").contains("strftime('%Y-%m-%dT%H', ts)"),
        "{again:?}"
    );
}
