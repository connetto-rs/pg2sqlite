//! Temporal semantic fidelity tests measuring the six findings from the
//! TemporalSemantics scout. Each test executes the crate's emitted SQL against
//! an in-memory SQLite and compares against the PostgreSQL reference value
//! measured in Docker under `SET TIME ZONE 'UTC'`.
//!
//! The emitted SQL runs through diesel as runtime text.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::{run_translated_utc, run_translated_with};

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

/// 'floor' month-end clamp still works alongside 'subsec'.
/// PostgreSQL: timestamp '2024-01-31 10:30:45.123456' + interval '1 month'
///           = 2024-02-29 10:30:45.123456  (leap year)
#[test]
fn interval_floor_clamp_with_subsec() {
    let result = run_translated_with(
        "SELECT timestamp '2024-01-31 10:30:45.123456' + interval '1 month';",
        &Pg2SqliteOptions::default(),
    )
    .remove(0)
    .expect("result must not be NULL");
    assert!(result.starts_with("2024-02-29 10:30:45.12"), "got '{result}'");
}

// ── Finding 3: DATE vs TIMESTAMP comparison ─────────────────────────────────
//
// PostgreSQL implicitly casts DATE to midnight TIMESTAMP for comparisons;
// SQLite compares text and 'YYYY-MM-DD' ≠ 'YYYY-MM-DD HH:MM:SS'.
// The fix wraps the DATE side with strftime('%Y-%m-%d 00:00:00', d).
// PostgreSQL reference (UTC session, SET TIME ZONE 'UTC'):
//   COUNT(*) WHERE ts = d → 1 (midnight row matches its date)

const DT_DDL: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, ts TIMESTAMP, d DATE);";

/// WHERE ts = d returns midnight timestamp rows (not zero).
#[test]
fn date_equals_midnight_timestamp() {
    let script = format!(
        "{DT_DDL}\n\
         INSERT INTO t VALUES \
           (1, '2024-12-31 00:00:00', '2024-12-31'),\
           (2, '2024-12-31 12:00:00', '2024-12-31');\n\
         SELECT COUNT(*) FROM t WHERE ts = d;"
    );
    let count: i64 = run_translated_with(&script, &Pg2SqliteOptions::default())
        .remove(0)
        .expect("COUNT must not be NULL")
        .parse()
        .expect("COUNT must be integer");
    // PG: 1 (only midnight row); our fix must also answer 1
    assert_eq!(count, 1, "midnight timestamp must match its date");
}

#[test]
fn leap_second_typed_string_is_normalized() {
    assert_eq!(
        run_translated_with("SELECT time '23:59:60';", &Pg2SqliteOptions::default()),
        [Some("24:00:00".to_string())]
    );
}

// ── Finding 6: epoch functions render UTC only (documented limitation) ─────
//
// to_timestamp(epoch) and now() render in UTC on the SQLite side. This matches
// a UTC PostgreSQL session but diverges for non-UTC sessions. SQLite has no
// session zone; the UTC assumption is inherent and cannot be fixed.
// Test: to_timestamp(0) returns the Unix epoch in UTC (matches PG UTC session).

/// to_timestamp(0) returns the Unix epoch string, matching a UTC PG session.
#[test]
fn to_timestamp_zero_matches_utc_epoch() {
    let result = run_translated_with("SELECT to_timestamp(0);", &Pg2SqliteOptions::default())
        .remove(0)
        .expect("to_timestamp(0) must not be NULL");
    assert_eq!(result, "1970-01-01 00:00:00", "to_timestamp(0) must be Unix epoch in UTC");
}

const TIMETZ_DDL: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, v TIMETZ);";

/// The shift wraps at the day boundary in both directions.
#[test]
fn time_plus_interval_wraps_past_midnight() {
    let opts = Pg2SqliteOptions::default();
    // PostgreSQL: 00:00:00, 23:30:00, 23:59:59.5, 00:00:00.
    assert_eq!(
        run_translated_with("SELECT time '23:00' + interval '1 hour';", &opts),
        vec![Some("00:00:00".to_string())],
    );
    assert_eq!(
        run_translated_with("SELECT time '00:30' - interval '1 hour';", &opts),
        vec![Some("23:30:00".to_string())],
    );
    assert_eq!(
        run_translated_with("SELECT time '00:00:00.5' - interval '1 second';", &opts),
        vec![Some("23:59:59.5".to_string())],
    );
    assert_eq!(
        run_translated_with("SELECT time '23:59:59.5' + interval '0.5 seconds';", &opts),
        vec![Some("00:00:00".to_string())],
    );
}

/// The interval's day and month counts do not move a time of day.
#[test]
fn time_interval_ignores_days_and_months() {
    let opts = Pg2SqliteOptions::default();
    // PostgreSQL: 00:00:00, 00:00:00, 03:00:00.
    assert_eq!(
        run_translated_with("SELECT time '23:00' + interval '1 day 1 hour';", &opts),
        vec![Some("00:00:00".to_string())],
    );
    assert_eq!(
        run_translated_with("SELECT time '23:00' + interval '1 month 1 hour';", &opts),
        vec![Some("00:00:00".to_string())],
    );
    assert_eq!(
        run_translated_with("SELECT time '03:00:00' + interval '1.5 months';", &opts),
        vec![Some("03:00:00".to_string())],
    );
}

/// Subtracting an interval from a timetz wraps the local time and keeps the
/// offset.
#[test]
fn timetz_column_minus_interval_keeps_the_offset() {
    let rows = run_translated_with(
        &format!(
            "{TIMETZ_DDL}\n\
             INSERT INTO t VALUES (1, '03:04:05.5+02');\n\
             SELECT v - interval '5 hours' FROM t;"
        ),
        &Pg2SqliteOptions::default(),
    );
    // PostgreSQL: 22:04:05.5+02.
    assert_eq!(rows, vec![Some("22:04:05.5+02:00".to_string())]);
}

/// A scaled interval on the right shifts a time as if folded into it.
#[test]
fn scaled_interval_over_time() {
    let opts = Pg2SqliteOptions::default();
    // PostgreSQL: 05:04:05 for both orderings of the scalar.
    assert_eq!(
        run_translated_with("SELECT time '03:04:05' + 2 * interval '1 hour';", &opts),
        vec![Some("05:04:05".to_string())],
    );
    assert_eq!(
        run_translated_with("SELECT time '03:04:05' + interval '1 hour' * 2;", &opts),
        vec![Some("05:04:05".to_string())],
    );
}

// ── Casts between temporal kinds over non-literal values ──────────────────
//
// A temporal column holds its own text, so a kind change rewrites that text
// into the target kind's form, or refuses what PostgreSQL 18.6 refuses
// under a UTC session. Each row carries a fraction, a whole second and a
// six-digit fraction.

const KIND_CAST_DDL: &str = "CREATE TABLE k (
    id INTEGER PRIMARY KEY,
    d DATE NOT NULL,
    tm TIME NOT NULL,
    tt TIMETZ NOT NULL,
    ts TIMESTAMP NOT NULL,
    tzs TIMESTAMPTZ NOT NULL,
    x TEXT NOT NULL
);
INSERT INTO k (id, d, tm, tt, ts, tzs, x) VALUES
    (1, '2024-01-02', '03:04:05.5', '03:04:05.5+02', '2024-01-02 03:04:05.5', '2024-01-02 03:04:05.5+02', '2024-01-02 03:04:05.5'),
    (2, '2024-12-31', '03:04:05', '03:04:05-05', '2024-12-31 23:59:59', '2024-12-31 23:59:59+00', '2024-12-31 23:59:59'),
    (3, '2025-02-28', '03:04:05.123456', '03:04:05.123456+00', '2025-02-28 00:00:00.123456', '2025-02-28 00:00:00.123456-03', '2025-02-28 00:00:00.123456');";

fn kind_cast_rows(query: &str) -> Vec<Option<String>> {
    run_translated_utc(&format!("{KIND_CAST_DDL}\nSELECT {query} FROM k ORDER BY id;"))
}

fn text_rows(values: &[&str]) -> Vec<Option<String>> {
    values.iter().map(|value| Some(value.to_string())).collect()
}

#[test]
fn temporal_casts_apply_the_target_calendar_clock_and_offset() {
    for (query, expected) in [
        ("ts::time", &["03:04:05.5", "23:59:59", "00:00:00.123456"]),
        ("ts::date", &["2024-01-02", "2024-12-31", "2025-02-28"]),
        ("tzs::date", &["2024-01-02", "2024-12-31", "2025-02-28"]),
        ("tt::time", &["03:04:05.5", "03:04:05", "03:04:05.123456"]),
        ("tm::timetz", &["03:04:05.5+00:00", "03:04:05+00:00", "03:04:05.123456+00:00"]),
        (
            "d::timestamptz",
            &[
                "2024-01-02 00:00:00.000000+00:00",
                "2024-12-31 00:00:00.000000+00:00",
                "2025-02-28 00:00:00.000000+00:00",
            ],
        ),
        (
            "ts::timestamptz",
            &[
                "2024-01-02 03:04:05.500000+00:00",
                "2024-12-31 23:59:59.000000+00:00",
                "2025-02-28 00:00:00.123456+00:00",
            ],
        ),
        ("d::timestamp", &["2024-01-02 00:00:00", "2024-12-31 00:00:00", "2025-02-28 00:00:00"]),
    ] {
        assert_eq!(kind_cast_rows(query), text_rows(expected), "{query}");
    }
}

/// A cast to the value's own kind keeps the stored text.
#[test]
fn identity_temporal_casts_keep_the_stored_text() {
    for (query, stored) in [
        ("d::date", &["2024-01-02", "2024-12-31", "2025-02-28"]),
        ("tm::time", &["03:04:05.5", "03:04:05", "03:04:05.123456"]),
        ("tt::timetz", &["03:04:05.5+02:00", "03:04:05-05:00", "03:04:05.123456+00:00"]),
        (
            "ts::timestamp",
            &["2024-01-02 03:04:05.5", "2024-12-31 23:59:59", "2025-02-28 00:00:00.123456"],
        ),
        (
            "tzs::timestamptz",
            &[
                "2024-01-02 01:04:05.500000+00:00",
                "2024-12-31 23:59:59.000000+00:00",
                "2025-02-28 03:00:00.123456+00:00",
            ],
        ),
    ] {
        assert_eq!(kind_cast_rows(query), text_rows(stored), "{query}");
    }
}

/// The pairs PostgreSQL answers `cannot cast type ... to ...` for are refused
/// at translation.
#[test]
fn temporal_kind_casts_postgres_refuses_are_refused() {
    for (cast, source, target) in [
        ("d::time", "date", "time without time zone"),
        ("d::timetz", "date", "time with time zone"),
        ("tm::date", "time without time zone", "date"),
        ("tm::timestamp", "time without time zone", "timestamp without time zone"),
        ("tm::timestamptz", "time without time zone", "timestamp with time zone"),
        ("tt::date", "time with time zone", "date"),
        ("tt::timestamp", "time with time zone", "timestamp without time zone"),
        ("tt::timestamptz", "time with time zone", "timestamp with time zone"),
        ("ts::timetz", "timestamp without time zone", "time with time zone"),
    ] {
        let ddl = "CREATE TABLE k (d DATE, tm TIME, tt TIMETZ, ts TIMESTAMP, tzs TIMESTAMPTZ);";
        let error = Pg2Sqlite::default()
            .sql(&format!("{ddl}\nSELECT {cast} FROM k;"))
            .expect("parse")
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect_err("expected a translation refusal")
            .to_string();
        let expected = format!("cannot cast type {source} to {target}");
        assert!(error.contains(&expected), "{cast}: {error}");
    }
}

/// A text column is read into each temporal type the way PostgreSQL 18.6 prints
/// it, to the milliseconds SQLite's date functions hold.
#[test]
fn text_column_is_read_by_a_temporal_cast() {
    for (query, expected) in [
        ("x::date", ["2024-01-02", "2024-12-31", "2025-02-28"]),
        ("x::time", ["03:04:05.5", "23:59:59", "00:00:00.123"]),
        (
            "x::timestamp",
            ["2024-01-02 03:04:05.5", "2024-12-31 23:59:59", "2025-02-28 00:00:00.123"],
        ),
        (
            "x::timestamptz",
            [
                "2024-01-02 03:04:05.500000+00:00",
                "2024-12-31 23:59:59.000000+00:00",
                "2025-02-28 00:00:00.123000+00:00",
            ],
        ),
        ("x::date = d", ["1", "1", "1"]),
        ("x::time(0)", ["03:04:06", "23:59:59", "00:00:00"]),
        ("x::timestamp(0)", ["2024-01-02 03:04:06", "2024-12-31 23:59:59", "2025-02-28 00:00:00"]),
        (
            "x::timestamptz(1)",
            [
                "2024-01-02 03:04:05.500000+00:00",
                "2024-12-31 23:59:59.000000+00:00",
                "2025-02-28 00:00:00.100000+00:00",
            ],
        ),
    ] {
        assert_eq!(kind_cast_rows(query), text_rows(&expected), "{query}");
    }
}

/// A text cast is reported, since SQLite's date functions answer NULL for a
/// spelling PostgreSQL parses or refuses.
#[test]
fn text_cast_reports_the_date_function_reading() {
    use pg2sqlite::warnings::TranslationWarning;
    let report = BothCatalogs::default()
        .sql(&format!("{KIND_CAST_DDL}\nSELECT x::date FROM k;"))
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate");
    assert!(
        report.warnings.iter().any(|warning| {
            matches!(
                warning,
                TranslationWarning::LossyDowngrade { construct, reason, .. }
                    if construct == "CAST" && reason.contains("NULL")
            )
        }),
        "{:?}",
        report.warnings
    );
}

/// `ts AT TIME ZONE 'UTC'` stands the bare text on its UTC instant, so the
/// date cast reads that instant's UTC day.
#[test]
fn at_time_zone_utc_over_a_bare_timestamp_reads_the_utc_day() {
    assert_eq!(
        kind_cast_rows("(ts AT TIME ZONE 'UTC')::date"),
        text_rows(&["2024-01-02", "2024-12-31", "2025-02-28"])
    );
}

/// An interval on either side of a date widens the day to its midnight
/// timestamp, which the identity cast keeps as written.
#[test]
fn interval_plus_date_cast_reads_the_widened_midnight() {
    let expected = ["2024-01-03 00:00:00", "2025-01-01 00:00:00", "2025-03-01 00:00:00"];
    assert_eq!(kind_cast_rows("(INTERVAL '1 day' + d)::timestamp"), text_rows(&expected));
    assert_eq!(kind_cast_rows("(d + INTERVAL '1 day')::timestamp"), text_rows(&expected));
}

/// A date shifted by whole days keeps the date kind, so the identity cast
/// reads the shifted day as written.
#[test]
fn date_plus_integer_cast_keeps_the_date_kind() {
    assert_eq!(
        kind_cast_rows("(d + 1)::date"),
        text_rows(&["2024-01-03", "2025-01-01", "2025-03-01"])
    );
    assert_eq!(
        kind_cast_rows("(d - 1)::date"),
        text_rows(&["2024-01-01", "2024-12-30", "2025-02-27"])
    );
}

/// A subquery operand may answer differently on each evaluation, and a
/// TIMETZ to TIME cast would name it twice, so the cast refuses the operand
/// PostgreSQL would evaluate once.
#[test]
fn timetz_to_time_cast_over_a_subquery_is_refused() {
    let ddl = "CREATE TABLE k (tt TIMETZ);";
    let error = BothCatalogs::default()
        .sql(&format!("{ddl}\nSELECT ((SELECT tt FROM k LIMIT 1)::timetz)::time;"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("expected a translation refusal")
        .to_string();
    assert!(error.contains("a TIMETZ to TIME cast has no SQLite form"), "{error}");
}

/// A literal compared with a computed date or time reads as that type, as
/// PostgreSQL reads `'2024-1-5'` and `'9:00'`, so a spelling without leading
/// zeros compares by value rather than as text.
#[test]
fn a_literal_compared_with_a_computed_date_or_time_reads_as_its_type() {
    let script = "CREATE TABLE t (id INTEGER PRIMARY KEY, d DATE, at TIME);
                  INSERT INTO t VALUES (1, '2024-01-10', '10:00'), (2, '2024-01-04', '08:00');
                  SELECT COUNT(*) FROM t
                   WHERE COALESCE(d, d) >= '2024-1-5' AND COALESCE(at, at) >= '9:00';";
    assert_eq!(run_translated_with(script, &Pg2SqliteOptions::default()), [Some("1".to_owned())]);
}
