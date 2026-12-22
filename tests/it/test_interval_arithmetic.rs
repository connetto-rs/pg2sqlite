//! F3: `timestamp + interval` must land where PostgreSQL lands.
//!
//! PostgreSQL holds an interval as three independent counts, months, days and
//! microseconds, and applies them in that order, clamping an overflowed
//! day-of-month to the end of the target month. SQLite has a date modifier per
//! unit, applies them left to right, rolls an overflowed day forward instead
//! of clamping, and knows only six unit words.
//!
//! Every expected value below was read off PostgreSQL 17 before the fix, and
//! every case runs the crate's own emitted SQL, because what this guards is a
//! date, not a keyword.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

/// The instant `expression` evaluates to, through the emitted SQLite.
fn shift(expression: &str) -> String {
    let script = format!("SELECT {expression};");
    run_translated_with(&script, &Pg2SqliteOptions::default())
        .remove(0)
        .unwrap_or_else(|| panic!("{expression} evaluated to NULL"))
}

fn refusal(expression: &str) -> String {
    BothCatalogs::default()
        .sql(&format!("SELECT {expression};"))
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("this shape has no SQLite form")
        .to_string()
}

#[test]
fn timestamp_shifts_clamp_combined_months_before_days_and_time() {
    for (expression, expected) in &[
        ("timestamp '2024-02-29' + interval '1 year 1 month'", "2025-03-29 00:00:00"),
        ("timestamp '2026-01-31' + interval '1 month'", "2026-02-28 00:00:00"),
        ("timestamp '2026-03-31' - interval '1 month'", "2026-02-28 00:00:00"),
        ("timestamp '2024-02-29' + interval '1 year'", "2025-02-28 00:00:00"),
        ("timestamp '2026-01-15' + interval '1 month'", "2026-02-15 00:00:00"),
        ("timestamp '2026-01-31' + interval '2 months'", "2026-03-31 00:00:00"),
        ("timestamp '2026-01-30' + interval '1 day 1 month'", "2026-03-01 00:00:00"),
        ("timestamp '2026-01-30' + interval '1 month 1 day'", "2026-03-01 00:00:00"),
        ("timestamp '2026-03-31' - interval '1 month -1 day'", "2026-03-01 00:00:00"),
        (
            "timestamp '2026-01-31 08:00:00' + interval '1 year 2 mons 3 days 4 hours'",
            "2027-04-03 12:00:00",
        ),
    ] {
        assert_eq!(shift(expression), *expected, "{expression}");
    }
}

/// PostgreSQL has no `WEEK`, `DAYS` or `DECADE` qualifier: the word is a
/// column alias and the bare count is seconds.
#[test]
fn a_word_postgresql_has_no_qualifier_for_is_an_alias() {
    for (expression, instant) in [
        ("timestamp '2026-01-31' + interval '1' week", "2026-01-31 00:00:01"),
        ("timestamp '2026-01-31' + interval '2' days", "2026-01-31 00:00:02"),
        ("timestamp '2026-01-31' + interval '3' decade", "2026-01-31 00:00:03"),
    ] {
        assert_eq!(shift(expression), instant, "{expression}");
    }
}

/// SQLite's date functions answer NULL outside the years 1 to 9999, where
/// PostgreSQL answers a value, so arithmetic whose operands are all literals
/// and whose result leaves that range is refused rather than emitted.
#[test]
fn literal_arithmetic_leaving_the_four_digit_years_is_refused() {
    for expression in [
        "timestamp '9999-12-31' + interval '1 day'",
        "timestamp '9000-01-01' + interval '2000 years'",
        "timestamp '9999-12-31 23:59:59.5' + interval '0.5 seconds'",
        "timestamp '9999-06-01' + 2 * interval '6 months'",
        "timestamp '0001-01-01' - interval '1 day'",
        "date '9999-12-31' + 1",
        "date '0001-01-01' - 1",
    ] {
        let error = refusal(expression);
        assert!(error.contains("years 1 to 9999"), "{expression}: {error}");
    }
}

/// Each step is emitted on its own, so a literal step that leaves the range is
/// refused even when a later step would bring PostgreSQL's answer back inside.
#[test]
fn a_literal_step_leaving_the_range_is_refused_before_a_later_step() {
    let error = refusal("timestamp '9999-06-01' + interval '12 months' - interval '1 year'");
    assert!(error.contains("years 1 to 9999"), "{error}");
}
