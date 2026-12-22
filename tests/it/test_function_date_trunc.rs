//! Tests for `date_trunc` translation to SQLite `strftime`.

use helpers::translate_sql;
use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::{helpers, helpers::run_translated as run_translated_helper};

#[test]
fn date_trunc_preserves_calendar_boundaries_and_fraction_text() {
    for (stamp, unit, expected) in &[
        ("2024-03-15 10:20:30", "second", "2024-03-15 10:20:30"),
        ("2024-03-15 10:20:30", "minute", "2024-03-15 10:20:00"),
        ("2024-03-15 10:20:30", "hour", "2024-03-15 10:00:00"),
        ("2024-03-15 10:20:30", "day", "2024-03-15 00:00:00"),
        ("2024-03-15 10:20:30", "month", "2024-03-01 00:00:00"),
        ("2024-03-15 10:20:30", "year", "2024-01-01 00:00:00"),
        ("2024-03-15 13:45:30", "week", "2024-03-11 00:00:00"),
        ("2023-01-01 13:45:30", "week", "2022-12-26 00:00:00"),
        ("2024-12-30 13:45:30", "week", "2024-12-30 00:00:00"),
        ("2021-01-01 13:45:30", "week", "2020-12-28 00:00:00"),
        ("2024-03-15 13:45:30", "quarter", "2024-01-01 00:00:00"),
        ("2024-12-30 13:45:30", "quarter", "2024-10-01 00:00:00"),
        ("2000-06-15 13:45:30", "quarter", "2000-04-01 00:00:00"),
        ("2024-03-15 13:45:30", "decade", "2020-01-01 00:00:00"),
        ("1999-06-15 13:45:30", "decade", "1990-01-01 00:00:00"),
        ("2000-06-15 13:45:30", "decade", "2000-01-01 00:00:00"),
        ("2024-03-15 13:45:30", "century", "2001-01-01 00:00:00"),
        ("2000-06-15 13:45:30", "century", "1901-01-01 00:00:00"),
        ("2001-01-01 00:00:00", "century", "2001-01-01 00:00:00"),
        ("2024-03-15 13:45:30", "millennium", "2001-01-01 00:00:00"),
        ("2000-06-15 13:45:30", "millennium", "1001-01-01 00:00:00"),
        ("2024-01-02 03:04:05", "millisecond", "2024-01-02 03:04:05"),
        ("2024-01-02 03:04:05.5", "millisecond", "2024-01-02 03:04:05.5"),
        ("2024-01-02 03:04:05.123", "millisecond", "2024-01-02 03:04:05.123"),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            let rows = run_translated_with(
                &format!(
                    "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP);
                     INSERT INTO t VALUES (1, '{stamp}');
                     SELECT date_trunc('{unit}', ts) FROM t;"
                ),
                &Pg2SqliteOptions::default(),
            );
            assert_eq!(rows, vec![Some(expected.to_string())], "{unit} {stamp}");
        });
        if let Err(failure) = outcome {
            panic!("{unit} {stamp} {failure:?}");
        }
    }
}

/// A granularity PostgreSQL does not have is still refused, and the message
/// lists what it accepts. It used to claim the coarse units have no strftime
/// equivalent, which was never true.
#[test]
fn date_trunc_unsupported_granularity_produces_helpful_error() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP);
               SELECT date_trunc('fortnight', ts) FROM t;";
    let result = translate_sql(sql, &Pg2SqliteOptions::default());
    assert!(result.is_err(), "date_trunc('fortnight', ...) should produce an error");
    let err = result.unwrap_err();
    for granularity in ["second", "week", "quarter", "century", "millennium"] {
        assert!(err.contains(granularity), "error should list {granularity}, got: {err}");
    }
}

/// Flipped R120 pin. `date_trunc(...) OVER (...)` is not PostgreSQL, which
/// accepts OVER only on a window or aggregate function, and the old
/// passthrough emitted `strftime(...) OVER (...)`, which SQLite refuses with
/// `may not be used as a window function`. The translator now refuses.
#[test]
fn date_trunc_with_an_over_clause_is_refused() {
    let options = Pg2SqliteOptions::default();
    let err = crate::helpers::translate_sql_parserdb(
        "SELECT date_trunc('day', created_at) OVER (PARTITION BY user_id) FROM events",
        &options,
    )
    .expect_err("OVER on date_trunc() is not PostgreSQL");
    assert!(
        err.contains("date_trunc") && err.contains("OVER"),
        "the refusal should name the function and OVER: {err}"
    );
}

/// A field argument that is not a string literal names no strftime format, so
/// the rewrite refuses instead of guessing one.
#[test]
fn date_trunc_with_a_non_literal_field_is_refused() {
    let err = crate::helpers::translate_sql_parserdb(
        "SELECT date_trunc(field, ts) FROM t",
        &Pg2SqliteOptions::default(),
    )
    .expect_err("a non-literal field has no strftime format");
    assert!(
        err.contains(
            "date_trunc: the field argument must be a string literal \
             (e.g., date_trunc('day', timestamp))"
        ),
        "the refusal should name the function and the expected form: {err}"
    );
}
