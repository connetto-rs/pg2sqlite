//! `AT TIME ZONE`, which is two operations sharing one syntax.
//!
//! Measured on PostgreSQL 16 with the session zone at UTC, over the wall clock
//! `2023-01-15 12:00:00`:
//!
//! | expression | answer | shift |
//! |---|---|---|
//! | `TIMESTAMP ... AT TIME ZONE '+05:30'` | 17:30 | plus |
//! | `TIMESTAMPTZ ... AT TIME ZONE '+05:30'` | 06:30 | minus |
//! | `TIMESTAMP ... AT TIME ZONE 'UTC'` | 12:00 | none |
//! | `TIMESTAMPTZ ... AT TIME ZONE 'UTC'` | 12:00 | none |
//! | `TIMESTAMP ... AT TIME ZONE 'utc+02:30'` | 14:30 | plus |
//!
//! The plus on the first row is not a typo. PostgreSQL reads a bare `'+05:30'`
//! STRING as a POSIX zone specification, where the sign is the opposite of the
//! ISO one, so that zone is UTC-5:30 and reading 12:00 as local to it gives
//! 17:30 UTC. `AT TIME ZONE INTERVAL '05:30'` and `AT TIME ZONE 'Asia/Kolkata'`
//! both answer 06:30 instead, and neither spelling reaches SQLite.
//!
//! SQLite's `'utc'` modifier is not a no-op either: it reads the value as local
//! time and converts, so it shifts by whatever offset the machine running the
//! query happens to have.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::helpers::{run_translated as run_translated_helper, translate::assert_refused};

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, naive TIMESTAMP, aware TIMESTAMPTZ);
     INSERT INTO t VALUES (1, '2023-01-15 12:00:00', '2023-01-15 12:00:00+00');";

/// A timestamptz that carries a sub-second fraction, so a conversion into the
/// local zone must keep the fraction rather than drop it to whole seconds.
const FRACTIONAL_TABLE: &str = "CREATE TABLE f (id INT PRIMARY KEY, tz TIMESTAMPTZ);
     INSERT INTO f VALUES
       (1, '2024-01-02 03:04:05.5+00'),
       (2, '2024-01-02 03:04:05+00'),
       (3, '2024-01-02 03:04:05.123456+00');";

/// A text column, which declares nothing timestamp-like.
const TEXT_TABLE: &str = "CREATE TABLE d (id INT PRIMARY KEY, txt TEXT);";

fn evaluate(expression: &str) -> Option<String> {
    run_translated_with(
        &format!("{TABLE} SELECT {expression} FROM t;"),
        &Pg2SqliteOptions::default(),
    )
    .into_iter()
    .next()
    .expect("one row")
}

/// Reverse translates `sqlite` against `schema` and returns the refusal.
fn refuse_reverse_with(schema: &str, sqlite: &str) -> String {
    let translator = Pg2Sqlite::default().sql(schema).expect("parse schema");
    let db = translator.build_schema().expect("schema");
    translator
        .reverse_sql(sqlite, &db, &Pg2SqliteOptions::default())
        .expect_err("an operand of unknown type has no determinable zone")
        .to_string()
}

/// Forward translates a whole script and returns its last emitted statement.
fn translate_ok(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("at least one statement")
}

/// Forward translates `SELECT <expression> FROM t` and reverses the emitted
/// SELECT back to PostgreSQL.
fn reverse_of(expression: &str) -> sqlparser::ast::Statement {
    let emitted = Pg2Sqlite::default()
        .sql(&format!("{TABLE} SELECT {expression} FROM t;"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("the SELECT");

    let translator = Pg2Sqlite::default().sql(TABLE).expect("parse schema");
    let schema = translator.build_schema().expect("schema");
    translator
        .reverse_sql(&emitted, &schema, &Pg2SqliteOptions::default())
        .expect("reverse")
        .into_iter()
        .next()
        .expect("one statement")
        .statement
}

#[test]
fn zone_offsets_follow_timestamp_awareness_and_leave_utc_unchanged() {
    for (expression, expected) in &[
        ("naive AT TIME ZONE '+05:30'", "2023-01-15 17:30:00.000000+00:00"),
        ("naive AT TIME ZONE '-05:30'", "2023-01-15 06:30:00.000000+00:00"),
        ("aware AT TIME ZONE '+05:30'", "2023-01-15 06:30:00"),
        ("aware AT TIME ZONE '-05:30'", "2023-01-15 17:30:00"),
        ("naive AT TIME ZONE 'UTC'", "2023-01-15 12:00:00.000000+00:00"),
        ("naive AT TIME ZONE 'GMT'", "2023-01-15 12:00:00.000000+00:00"),
        ("naive AT TIME ZONE '+00:00'", "2023-01-15 12:00:00.000000+00:00"),
        ("aware AT TIME ZONE 'UTC'", "2023-01-15 12:00:00"),
    ] {
        assert_eq!(evaluate(expression), Some((*expected).to_string()), "{expression}");
    }
}

/// Guessing the direction is wrong half the time, so an operand not known to be
/// either kind of timestamp is refused rather than shifted one way and hoped
/// for. A column declared as text lands here too, since its type is known and
/// is not a timestamp.
#[test]
fn an_operand_of_unknown_type_is_refused() {
    assert_refused(
        &format!("{TABLE} SELECT (SELECT max(naive) FROM t) AT TIME ZONE '+05:30' FROM t;"),
        "AT TIME ZONE",
    );
}

/// A named zone still has no SQLite equivalent.
#[test]
fn a_named_zone_is_refused() {
    assert_refused(
        &format!("{TABLE} SELECT naive AT TIME ZONE 'America/New_York' FROM t;"),
        "AT TIME ZONE",
    );
}

/// The value tests above cannot see this one: pg2sqlite's own forward direction
/// accepts `datetime`, so a reversal that hands the SQLite call straight back
/// still round trips through SQLite. PostgreSQL has no `datetime` function at
/// all, measured on 16: `function datetime(unknown) does not exist`. So the
/// reversal is compared as a tree against the PostgreSQL it claims to be.
#[test]
fn the_reversal_is_the_expression_it_came_from() {
    for expression in [
        "naive AT TIME ZONE '+05:30'",
        "aware AT TIME ZONE '+05:30'",
        "naive AT TIME ZONE 'UTC'",
        "aware AT TIME ZONE 'UTC'",
        // Nested, because sqlparser's Display adds no parentheses and
        // PostgreSQL reads AT TIME ZONE left to right, so the reversal has to
        // come back associating the same way it went out.
        "naive AT TIME ZONE 'UTC' AT TIME ZONE 'UTC'",
    ] {
        let expected =
            Parser::parse_sql(&PostgreSqlDialect {}, &format!("SELECT {expression} FROM t"))
                .expect("the expected PostgreSQL parses")
                .pop()
                .expect("one statement");
        assert_eq!(reverse_of(expression), expected, "reversing {expression}");
    }
}

/// A shifted offset over a `TEXT` operand is refused with the cast that
/// resolves it.
#[test]
fn reversing_a_shifted_offset_over_a_text_operand_is_refused() {
    let error = refuse_reverse_with(TEXT_TABLE, "SELECT datetime(d.txt, '+05:00') FROM d");
    assert!(
        error.contains("shifts a bare timestamp and a timestamptz"),
        "the sign question is the reason here, got: {error}"
    );
    assert!(error.contains("d.txt::timestamptz"), "the cast is the remedy, got: {error}");
}

/// The local-text shape with an appended modifier is refused instead of
/// restored.
#[test]
fn an_appended_modifier_keeps_the_local_text_shape_unrestored() {
    let error = refuse_reverse_with(
        FRACTIONAL_TABLE,
        "SELECT datetime(substr(f.tz, 1, 19), '-05:00', 'weekday 1') || \
         rtrim(rtrim(replace(substr(f.tz, 20, 7), '+00:00', ''), '0'), '.') FROM f",
    );
    assert!(
        error.contains("no PostgreSQL form"),
        "the unmatchable call is the reason here, got: {error}"
    );
}

/// The forward direction deliberately does NOT take this rule, and the reason
/// is the two type systems rather than an oversight. SQLite is dynamically
/// typed, so `datetime(txt, '+05:30')` over a text column answers `2023-01-15
/// 17:30:00` rather than complaining, measured. PostgreSQL is not, so only the
/// reverse direction has to establish the type. The forward direction keeps its
/// own refusal for the sign, which is a different question.
#[test]
fn the_forward_direction_still_accepts_a_text_operand_for_a_zone_with_no_sign() {
    let sqlite = translate_ok(
        "CREATE TABLE d (id INT PRIMARY KEY, txt TEXT);
         SELECT txt AT TIME ZONE 'UTC' FROM d;",
    );
    assert_eq!(
        sqlite,
        "SELECT CASE txt WHEN 'infinity' THEN 'infinity' WHEN '-infinity' THEN '-infinity' ELSE \
         datetime(txt) END FROM d"
    );
}
