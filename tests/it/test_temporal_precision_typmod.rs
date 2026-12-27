//! Fractional-second precision typmods, `timestamp(n)`, `time(n)`,
//! `timestamptz(n)` and `timetz(n)`, rounded the way PostgreSQL rounds them.
//!
//! PostgreSQL rounds the value to the precision half away from zero, so a
//! tie like `.25` into `timestamp(1)` answers `.3` and `.499` into
//! `timestamp(0)` answers `05`, and a fraction that rounds up into the next
//! second or day carries.
//!
//! The emitted SQL runs through diesel as runtime text.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{catalogs::BothCatalogs, run_translated::run_translated_utc};

const DDL: &str = "CREATE TABLE t (
    ts0 TIMESTAMP(0), t2 TIME(2), ts3 TIMESTAMP(3),
    tstz0 TIMESTAMPTZ(0), tstz1 TIMESTAMPTZ(1), tt2 TIMETZ(2),
    ts TIMESTAMP, tstz TIMESTAMPTZ,
    t TIME, tt TIME WITH TIME ZONE, seq SERIAL PRIMARY KEY);";

/// The ten literals the insert tests write, one row per statement.
const TEN_LITERALS: &str = "INSERT INTO t VALUES (
    '2024-01-02 03:04:05.5', '03:04:05.125', '2024-01-02 03:04:05.1235',
    NULL, NULL, NULL,
    NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES (NULL, '03:04:05.135', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES (NULL, '03:04:05.999', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES (NULL, '23:59:59.996', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES ('2024-01-02 03:04:05.4', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES ('2024-01-02 03:04:05.499', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES ('2024-01-02 23:59:59.6', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);
INSERT INTO t VALUES (NULL, NULL, '2024-01-02 03:04:05.0004', NULL, NULL, NULL, NULL, NULL, NULL, NULL, DEFAULT);";

fn run(pg: &str) -> Vec<String> {
    let rows = run_translated_utc(pg);
    rows.into_iter().map(|row| row.expect("the probe must not answer NULL")).collect()
}

#[test]
fn date_epoch_literal_is_stored_as_calendar_date() {
    assert_eq!(run("SELECT DATE 'epoch';"), ["1970-01-01"]);
}

#[test]
fn timetz_offset_seconds_are_refused() {
    let error = BothCatalogs::default()
        .sql("SELECT TIMETZ '12:00:00+01:02:03';")
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .expect_err("offset seconds cannot be stored")
        .to_string();
    assert!(error.contains("offset seconds"), "{error}");
}

const INSTANT_ROWS: &str = "INSERT INTO t (tstz) VALUES ('2024-01-02 03:04:05.500000+00:00'),
        ('2024-01-02 03:04:05.123456+00:00'), ('2024-01-02 03:04:05.999499+00:00');";
const CLOCK_ROWS: &str = "INSERT INTO t (t, tt) VALUES ('03:04:05.499', '03:04:05.499+02:00'),
        ('03:04:05.999499', '23:59:59.996+02:00');";
const TIMESTAMP_ROWS: &str = "INSERT INTO t (ts) VALUES ('2024-01-02 03:04:05.5'),
        ('2024-01-02 03:04:05.25'), ('2024-12-31 23:59:59.6');";
const TEMPORAL_PRECISION_CASES: &[(&str, Option<&str>, &str, &[&str])] = &[
    (
        "insert_rounds_literals_to_the_column_precision_0",
        Some(TEN_LITERALS),
        "SELECT t2 FROM t WHERE t2 IS NOT NULL ORDER BY seq;",
        &["03:04:05.13", "03:04:05.14", "03:04:06", "24:00:00"],
    ),
    (
        "insert_rounds_literals_to_the_column_precision_1",
        Some(TEN_LITERALS),
        "SELECT ts3 FROM t WHERE ts3 IS NOT NULL;",
        &["2024-01-02 03:04:05.124", "2024-01-02 03:04:05"],
    ),
    (
        "insert_rounds_literals_to_the_column_precision_2",
        Some(TEN_LITERALS),
        "SELECT ts0 FROM t WHERE ts0 IS NOT NULL ORDER BY seq;",
        &[
            "2024-01-02 03:04:06",
            "2024-01-02 03:04:05",
            "2024-01-02 03:04:05",
            "2024-01-03 00:00:00",
        ],
    ),
    (
        "timestamp_before_epoch",
        None,
        "SELECT CAST('1999-12-31 23:59:59.5' AS timestamp(0));",
        &["1999-12-31 23:59:59"],
    ),
    (
        "a_cast_over_a_timestamptz_column_rounds_at_run_time_0",
        Some(INSTANT_ROWS),
        "SELECT CAST(tstz AS TIMESTAMPTZ(0)) FROM t ORDER BY seq;",
        &[
            "2024-01-02 03:04:06.000000+00:00",
            "2024-01-02 03:04:05.000000+00:00",
            "2024-01-02 03:04:06.000000+00:00",
        ],
    ),
    (
        "a_cast_over_a_timestamptz_column_rounds_at_run_time_1",
        Some(INSTANT_ROWS),
        "SELECT CAST(tstz AS TIMESTAMPTZ(2)) FROM t ORDER BY seq;",
        &[
            "2024-01-02 03:04:05.500000+00:00",
            "2024-01-02 03:04:05.120000+00:00",
            "2024-01-02 03:04:06.000000+00:00",
        ],
    ),
    (
        "a_cast_over_a_timestamptz_column_rounds_at_run_time_2",
        Some(INSTANT_ROWS),
        "SELECT CAST(tstz AS TIMESTAMP(1)) FROM t ORDER BY seq;",
        &["2024-01-02 03:04:05.5", "2024-01-02 03:04:05.1", "2024-01-02 03:04:06"],
    ),
    (
        "a_cast_over_a_timestamptz_column_rounds_at_run_time_3",
        Some(INSTANT_ROWS),
        "SELECT CAST(tstz AS TIME(2)) FROM t ORDER BY seq;",
        &["03:04:05.5", "03:04:05.12", "03:04:06"],
    ),
    (
        "a_cast_over_a_timestamptz_column_rounds_at_run_time_4",
        Some(INSTANT_ROWS),
        "SELECT CAST(tstz AS TIME(0)) FROM t ORDER BY seq;",
        &["03:04:06", "03:04:05", "03:04:06"],
    ),
    (
        "a_cast_over_time_and_timetz_columns_rounds_at_run_time_0",
        Some(CLOCK_ROWS),
        "SELECT CAST(t AS TIME(0)) FROM t ORDER BY seq;",
        &["03:04:05", "03:04:06"],
    ),
    (
        "a_cast_over_time_and_timetz_columns_rounds_at_run_time_1",
        Some(CLOCK_ROWS),
        "SELECT CAST(t AS TIME(2)) FROM t ORDER BY seq;",
        &["03:04:05.5", "03:04:06"],
    ),
    (
        "a_cast_over_time_and_timetz_columns_rounds_at_run_time_2",
        Some(CLOCK_ROWS),
        "SELECT CAST(tt AS TIMETZ(0)) FROM t ORDER BY seq;",
        &["03:04:05+02:00", "24:00:00+02:00"],
    ),
    (
        "a_cast_over_time_and_timetz_columns_rounds_at_run_time_3",
        Some(CLOCK_ROWS),
        "SELECT CAST(tt AS TIMETZ(2)) FROM t ORDER BY seq;",
        &["03:04:05.5+02:00", "24:00:00+02:00"],
    ),
    (
        "instant_as_TIME(0)",
        Some(TIMESTAMP_ROWS),
        "SELECT CAST(CAST(ts AS TIMESTAMPTZ) AS TIME(0)) FROM t ORDER BY seq;",
        &["03:04:06", "03:04:05", "24:00:00"],
    ),
    (
        "instant_as_TIMETZ(1)",
        Some(TIMESTAMP_ROWS),
        "SELECT CAST(CAST(ts AS TIMESTAMPTZ) AS TIMETZ(1)) FROM t ORDER BY seq;",
        &["03:04:05.5+00:00", "03:04:05.3+00:00", "23:59:59.6+00:00"],
    ),
    (
        "instant_as_TIMESTAMP(0)",
        Some(TIMESTAMP_ROWS),
        "SELECT CAST(CAST(ts AS TIMESTAMPTZ) AS TIMESTAMP(0)) FROM t ORDER BY seq;",
        &["2024-01-02 03:04:06", "2024-01-02 03:04:05", "2025-01-01 00:00:00"],
    ),
];

#[test]
fn temporal_precision_rounds_and_carries_for_the_target_type() {
    for &(name, seeds, query, expected) in TEMPORAL_PRECISION_CASES {
        let script;
        let source = if let Some(seeds) = seeds {
            script = format!("{DDL}\n{seeds}\n{query}");
            script.as_str()
        } else {
            query
        };
        assert_eq!(run(source), expected, "{name}");
    }
}

// ── UNIQUE on a precision column ───────────────────────────────────────────

/// PostgreSQL rejects '2024-01-02 03:04:05.5' as a duplicate of the stored
/// '2024-01-02 03:04:06' once both are rounded to the second.
#[test]
fn unique_rejects_a_fraction_that_rounds_to_the_stored_second() {
    let script = "CREATE TABLE u (ts TIMESTAMP(0) UNIQUE);\n\
                  INSERT INTO u VALUES ('2024-01-02 03:04:06');\n\
                  INSERT INTO u VALUES ('2024-01-02 03:04:05.5');";
    let statements: Vec<String> = Pg2Sqlite::default()
        .sql(script)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements[..statements.len() - 1] {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("the admitted statements fail: {error}\n{statement}"));
    }
    let refused = connection
        .batch_execute(&format!("{};", statements[statements.len() - 1]))
        .expect_err("the rounded duplicate must be refused");
    assert!(
        refused.to_string().contains("UNIQUE"),
        "the refusal must be the unique constraint, was: {refused}"
    );
}

// ── comparisons beside a precision column ──────────────────────────────────

/// PostgreSQL compares a literal unrounded, whatever the precision of the
/// column beside it.
#[test]
fn the_literal_beside_a_precision_column_is_not_rounded() {
    const INSERT: &str =
        "INSERT INTO t VALUES ('2024-01-02 03:04:06', '03:04:05.13', '2024-01-02 03:04:05.124',
        '2024-01-02 03:04:06.000000+00:00', NULL, '03:04:05.13+02:00', NULL, NULL, NULL, NULL, DEFAULT);";
    for (probe, expected) in [
        ("SELECT ts0 = '2024-01-02 03:04:05.5' FROM t;", "0"),
        ("SELECT t2 = '03:04:05.125' FROM t;", "0"),
        ("SELECT ts3 = '2024-01-02 03:04:05.1235' FROM t;", "0"),
        ("SELECT tstz0 = '2024-01-02 03:04:05.5' FROM t;", "0"),
        ("SELECT tt2 = '03:04:05.125+02:00' FROM t;", "0"),
        ("SELECT ts0 IN ('2024-01-02 03:04:05.5') FROM t;", "0"),
        ("SELECT t2 IN ('03:04:05.125', '03:04:05.126') FROM t;", "0"),
        ("SELECT ts0 BETWEEN '2024-01-02 03:04:05.5' AND '2024-01-02 03:04:05.6' FROM t;", "0"),
        ("SELECT tstz0 IS DISTINCT FROM '2024-01-02 03:04:05.5' FROM t;", "1"),
        ("SELECT ts0 = '2024-01-02 03:04:06' FROM t;", "1"),
        ("SELECT t2 IN ('03:04:05.13') FROM t;", "1"),
    ] {
        assert_eq!(run(&format!("{DDL}\n{INSERT}\n{probe}")), [expected], "{probe}");
    }
}

/// A precision of six or more rounds nothing, which is how PostgreSQL clamps
/// a precision above six.
#[test]
fn a_precision_of_six_or_more_rounds_nothing() {
    for (cast, expected) in [
        (
            "SELECT CAST('2024-01-02 03:04:05.123456' AS TIMESTAMP(6));",
            "2024-01-02 03:04:05.123456",
        ),
        (
            "SELECT CAST('2024-01-02 03:04:05.123456' AS TIMESTAMP(7));",
            "2024-01-02 03:04:05.123456",
        ),
        ("SELECT CAST('03:04:05.123456' AS TIME(7));", "03:04:05.123456"),
    ] {
        let rows = run(cast);
        assert_eq!(rows, vec![expected]);
    }
}

// ── operands that cannot be rounded at run time ────────────────────────────

/// `clock_timestamp()` answers a different value on each call, and rounding it
/// to the column's precision reads it more than once, so the write is refused.
/// PostgreSQL accepts the value and prints it rounded to the second, read once.
#[test]
fn a_volatile_value_into_a_precision_column_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE t (v TIMESTAMP(0));\n\
              INSERT INTO t (v) VALUES (clock_timestamp());",
        )
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("a volatile operand cannot be rounded more than once")
        .to_string();
    assert!(error.contains("clock_timestamp"), "the refusal names the operand: {error}");
    assert!(error.contains("more than one place"), "the duplicated-operand refusal: {error}");
}
