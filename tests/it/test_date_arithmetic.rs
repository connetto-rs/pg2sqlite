//! F1: date and timestamp arithmetic that carries no INTERVAL.
//!
//! Without an INTERVAL operand PostgreSQL still has a whole operator family
//! over `date`, `timestamp` and `time`, and SQLite holds all three as text.
//! Left alone, `date '2026-08-07' - date '2026-08-01'` reaches SQLite as text
//! minus text and answers 0. Every expectation below was read off PostgreSQL
//! 17 and is asserted by running the translator's own output.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

#[test]
fn literal_interval_shifts_outside_supported_ranges_are_refused() {
    for (expression, message) in [
        ("TIMESTAMP '2024-01-01' + INTERVAL '300000 years'", "out of range"),
        ("TIMESTAMP '0001-01-01' - INTERVAL '10000 years'", "out of range"),
        ("TIMESTAMP '9999-12-31' + INTERVAL '1 day'", "year 10000"),
    ] {
        let error = refusal_parserdb(expression);
        assert!(error.contains(message), "{expression} {error}");
    }
}

#[test]
fn invalid_interval_shift_operand_is_refused() {
    let error = refusal_parserdb("'not a timestamp' + INTERVAL '1 day'");
    assert!(error.contains("invalid"), "{error}");
}

const DDL: &str = "CREATE TABLE dt (id INT PRIMARY KEY, d1 DATE, d2 DATE, ts1 TIMESTAMP, \
                   ts2 TIMESTAMP, tm1 TIME, tm2 TIME, n INT, s TEXT);";

/// Row 1 carries values, row 2 is all NULL so NULL propagation is observable.
const ROWS: &str = "INSERT INTO dt (id, d1, d2, ts1, ts2, tm1, tm2, n, s) VALUES \
                    (1, '2026-08-01', '2026-08-07', '2026-08-01 10:00:00', \
                    '2026-08-07 12:00:00', '12:00:00', '14:00:00', 7, 'x');
                    INSERT INTO dt (id) VALUES (2);";

/// Translate and run `SELECT <select_list> FROM dt WHERE id = <id>` under
/// `options`, the script led by the role declaration `role`, returning the
/// single value it projects.
fn eval_with(select_list: &str, id: u8, role: &str, options: &Pg2SqliteOptions) -> Option<String> {
    let pg = format!("{role}{DDL}\n{ROWS}\nSELECT {select_list} FROM dt WHERE id = {id};");
    run_translated_with(&pg, options).into_iter().next().expect("the probe should project one row")
}

/// [`eval_with`] with default options.
fn eval(select_list: &str, id: u8) -> Option<String> {
    eval_with(select_list, id, "", &Pg2SqliteOptions::default())
}

/// The refusal message for a select list the translator must not emit.
fn refusal(select_list: &str) -> String {
    let pg = format!("{DDL}\nSELECT {select_list} FROM dt;");
    BothCatalogs::default()
        .sql(&pg)
        .expect("parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err(&format!("expected a refusal for: {select_list}"))
        .to_string()
}

fn refusal_parserdb(select_list: &str) -> String {
    let pg = format!("{DDL}\nSELECT {select_list} FROM dt;");
    Pg2Sqlite::default()
        .sql(&pg)
        .expect("parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err(&format!("expected a refusal for: {select_list}"))
        .to_string()
}

/// PostgreSQL `date '2026-08-07' - date '2026-08-01'` = 6.
#[test]
fn date_minus_date_counts_whole_days() {
    assert_eq!(eval("d2 - d1", 1).as_deref(), Some("6"));
}

/// The day count may be computed. For n = 7 PostgreSQL 18 answers 2026-08-02,
/// 2026-08-08, 2026-07-31 and 2026-08-02, and NULL for the NULL row.
#[test]
fn date_plus_a_computed_integer_moves_by_its_value() {
    for (expression, expected) in [
        ("d1 + (n % 3)", "2026-08-02"),
        ("d1 + abs(n)", "2026-08-08"),
        ("d1 - (n % 3)", "2026-07-31"),
        ("d1 + (SELECT 1)", "2026-08-02"),
    ] {
        assert_eq!(eval(expression, 1).as_deref(), Some(expected), "{expression}");
        assert_eq!(eval(expression, 2), None, "{expression}");
    }
}

/// `timestamp - timestamp` is an interval in PostgreSQL and SQLite has no
/// interval, so it is refused rather than emitted as text arithmetic.
#[test]
fn timestamp_difference_is_refused() {
    let message = refusal("ts2 - ts1");
    assert!(message.contains("interval"), "the message should name the interval result: {message}");
    assert!(
        message.contains("extract(epoch"),
        "the message should name the form that does translate: {message}"
    );
}

/// PostgreSQL would accept an integer, a time or an interval on the right of a
/// date, and the three translate differently, so an operand whose type cannot
/// be resolved is refused rather than guessed. PostgreSQL 18 refuses
/// `date + NULL` as `operator is not unique` too.
#[test]
fn date_plus_an_unresolvable_operand_is_refused() {
    let message = refusal_parserdb("d1 + NULL");
    assert!(
        message.contains("whole number of days"),
        "the message should say what is missing: {message}"
    );
}

#[test]
fn epoch_differences_preserve_fractional_operands_and_division() {
    for (expression, expected) in [
        ("extract(epoch from (ts2 - ts1)) / 1000", "525.6"),
        (
            "extract(epoch from (timestamp '2026-08-07 12:00:00.25' - timestamp '2026-08-01 10:00:00'))",
            "525600.25",
        ),
    ] {
        assert_eq!(eval(expression, 1).as_deref(), Some(expected), "{expression}");
    }
}

/// Forward-translate `pg`, then reverse the emitted statement, and return the
/// PostgreSQL it comes back as.
fn round_trip(select_list: &str) -> String {
    let options = Pg2SqliteOptions::default();
    let translator =
        Pg2Sqlite::default().sql(&format!("{DDL}\nSELECT {select_list} FROM dt;")).expect("parses");
    let schema = translator.build_schema().expect("schema builds");
    let emitted = translator
        .clone()
        .translate_to_sql(&options)
        .expect("translates")
        .into_vec()
        .pop()
        .expect("a query");
    let reversed = translator
        .reverse_sql(&format!("{emitted};"), &schema, &options)
        .unwrap_or_else(|error| panic!("reversing {emitted} failed: {error}"));
    reversed[0].to_string()
}

#[test]
fn temporal_arithmetic_round_trips_to_postgresql_operators() {
    for (expression, expected) in [
        ("d2 - d1", "SELECT d2 - d1 FROM dt"),
        ("d1 + 7", "SELECT d1 + 7 FROM dt"),
        ("d1 - n", "SELECT d1 - n FROM dt"),
        ("extract(epoch from (ts2 - ts1))", "SELECT EXTRACT(EPOCH FROM (ts2 - ts1)) FROM dt"),
    ] {
        assert_eq!(round_trip(expression), expected, "{expression}");
    }
}

/// The year-1 guard is recognised only with `'0001'` in both places, so a
/// look-alike written straight in SQLite takes the ordinary reverse
/// translation, which refuses SQLite's NULL-propagating `max(a, b)`, rather
/// than reversing to `d1 + 7`.
#[test]
fn a_look_alike_of_the_year_one_guard_is_not_reversed_as_one() {
    let translator = BothCatalogs::default().sql(DDL).expect("parses");
    let reversed = translator.reverse_sql(
        "SELECT nullif(max(date(julianday(d1) + 7), '0002'), '0001') FROM dt;",
        &Pg2SqliteOptions::default(),
    );
    let error = reversed.expect_err("max(a, b) has no NULL-preserving PostgreSQL form");
    assert!(error.to_string().contains("max(a, b"), "{error}");
}

/// A field argument that is not a string literal names no part to extract, so
/// the call is refused rather than read as a column.
#[test]
fn date_part_with_a_non_literal_field_is_refused() {
    let error = refusal("date_part(s, ts1)");
    assert!(
        error.contains(
            "date_part: the field argument must be a string literal \
             (e.g., date_part('year', timestamp))"
        ),
        "the refusal should name the function and the expected form: {error}"
    );
}

/// PostgreSQL reads a bare string beside a date, a timestamp or a time as
/// the operand its operator resolution picks. PostgreSQL 18 answers 2, 6,
/// 2026-08-01 11:30:00 and 13:30:00, and NULL for the NULL row.
#[test]
fn a_bare_string_operand_reads_as_the_type_the_operator_resolves() {
    for (expression, expected) in [
        ("d1 - '2026-07-30'", "2"),
        ("'2026-08-07' - d1", "6"),
        ("ts1 + '01:30'", "2026-08-01 11:30:00"),
        ("tm1 + '01:30'", "13:30:00"),
    ] {
        assert_eq!(eval(expression, 1).as_deref(), Some(expected), "{expression}");
        assert_eq!(eval(expression, 2), None, "{expression}");
    }
}

/// PostgreSQL 18 reads each bare string as the left operand's type and
/// answers an interval, which SQLite has no type for.
#[test]
fn a_bare_string_read_as_a_timestamp_or_time_difference_is_refused() {
    for expression in [
        "ts1 - '2026-08-01 09:00'",
        "tm1 - '11:00'",
        "TIMESTAMPTZ '2026-08-01 10:00+00' - '2026-08-01 09:00+00'",
    ] {
        let message = refusal(expression);
        assert!(message.contains("yields an interval"), "{expression} {message}");
    }
}

/// PostgreSQL 18 reads `'1 day'` beside `date -` as a date and refuses it,
/// so only the parsed catalog holds the statement.
#[test]
fn a_bare_string_read_as_an_invalid_date_is_refused() {
    let message = refusal_parserdb("d1 - '1 day'");
    assert!(message.contains("1 day"), "{message}");
}

/// A bare string PostgreSQL reads as an integer keeps ordinary arithmetic.
/// PostgreSQL 18 answers 8 and -3, and NULL for the NULL row.
#[test]
fn a_bare_string_read_as_an_integer_keeps_ordinary_arithmetic() {
    for (expression, expected) in [("n + '1'", "8"), ("n - '10'", "-3")] {
        assert_eq!(eval(expression, 1).as_deref(), Some(expected), "{expression}");
        assert_eq!(eval(expression, 2), None, "{expression}");
    }
}

/// PostgreSQL 18 refuses the literal beside a computed date with
/// `date/time field value out of range: "2026-13-01"`.
#[test]
fn a_month_out_of_range_beside_a_computed_date_is_refused() {
    let message = refusal_parserdb("(d1 + 1) = '2026-13-01'");
    assert!(message.contains("out of range"), "{message}");
}
