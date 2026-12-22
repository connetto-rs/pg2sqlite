//! Semantic fidelity tests for date/time and string functions translated from
//! PostgreSQL to SQLite.
//!
//! Each test executes translated SQL against an in-memory SQLite connection
//! and compares the result to the value documented by PostgreSQL semantics.
//! Where SQLite cannot express a construct faithfully the translation is
//! expected to return a typed translation refusal rather
//! than silently returning a wrong answer.
//!
//! The emitted SQL runs through diesel as runtime text.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

/// DDL for date/time tests: a TIMESTAMP and a DATE column.
const DT_DDL: &str = "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP, d DATE);";
/// Seed row used by all date/time tests.
/// 2024-03-05 is a Tuesday (DOW 2, 0=Sunday), day-of-year 65 in a leap year.
const DT_ROW: &str = "INSERT INTO t (id, ts, d) VALUES (1, '2024-03-05 14:07:09', '2024-03-05');";

/// DDL for string tests: a TEXT column and an INT column (used for NULL tests).
const STR_DDL: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT);";

/// Translate a PostgreSQL SQL fragment through `Pg2Sqlite` under `options`.
/// Panics on either a parse error or a translation error.
fn translate_sql(pg: &str, options: &Pg2SqliteOptions) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parses")
        .translate_to_sql(options)
        .expect("translates")
        .into_vec()
}

/// Translate a PostgreSQL SQL fragment and return the error string. Handles
/// both parse errors (from `sql()`) and translation errors (from
/// `translate_to_sql()`). Panics when the fragment translates successfully
/// because the caller expected a rejection.
fn translate_err(pg: &str) -> String {
    let parsed = match Pg2Sqlite::default().sql(pg) {
        Err(e) => return e.to_string(),
        Ok(t) => t,
    };
    parsed
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err(&format!("expected a translation error for: {pg}"))
        .to_string()
}

/// Applies the translated DDL of `ddl`, seeds `seed`, and probes the last
/// emitted statement, returning its first column as `Option<T>`. The script
/// is led by the role declaration `role` and translated under `options`.
fn eval_row<T: crate::helpers::raw_query::FromCell>(
    ddl: &str,
    seed: &str,
    select_list: &str,
    role: &str,
    options: &Pg2SqliteOptions,
) -> Option<T> {
    let script =
        translate_sql(&format!("{role}{ddl}\nSELECT {select_list} FROM t WHERE id = 1;"), options);
    eval_row_script(&script, seed)
}

/// Applies every statement of `script` but the last, seeds `seed`, and probes
/// the last one, returning its first column as `Option<T>`.
fn eval_row_script<T: crate::helpers::raw_query::FromCell>(
    script: &[String],
    seed: &str,
) -> Option<T> {
    let mut conn = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for stmt in &script[..script.len() - 1] {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("DDL failed: {e}\n{stmt}"));
    }
    conn.batch_execute(seed).expect("seed row");
    let probe = script.last().expect("a query");
    crate::helpers::raw_query::query_value::<Option<T>>(&mut conn, probe, [])
        .unwrap_or_else(|e| panic!("query failed: {e}\n{probe}"))
}

/// Run the translated form of `select_list` against the date/time table.
/// Returns the first column of the single result row as a string.
fn eval_dt(select_list: &str) -> Option<String> {
    eval_row::<String>(DT_DDL, DT_ROW, select_list, "", &Pg2SqliteOptions::default())
}

/// Like `eval_dt` but returns the first column as a 64-bit integer.
fn eval_dt_i64(select_list: &str) -> Option<i64> {
    eval_row::<i64>(DT_DDL, DT_ROW, select_list, "", &Pg2SqliteOptions::default())
}

/// Like `eval_dt` but returns the first column as an f64.
fn eval_dt_f64(select_list: &str) -> Option<f64> {
    eval_row::<f64>(DT_DDL, DT_ROW, select_list, "", &Pg2SqliteOptions::default())
}

/// Run the translated form of `select_list` against the string table, seeded
/// with `row` (a raw SQLite INSERT statement). Returns the first column as a
/// string.
fn eval_str(row: &str, select_list: &str) -> Option<String> {
    let options =
        crate::helpers::case_fold_functions::with_ascii_builtins(Pg2SqliteOptions::default());
    eval_row::<String>(STR_DDL, row, select_list, "", &options)
}

/// Like `eval_str` but returns the first column as a 64-bit integer. Used for
/// functions that return INTEGER in SQLite (e.g. INSTR, length).
fn eval_str_i64(row: &str, select_list: &str) -> Option<i64> {
    eval_row::<i64>(STR_DDL, row, select_list, "", &Pg2SqliteOptions::default())
}

#[test]
fn extract_preserves_calendar_fields_and_epoch_units() {
    enum Expected {
        Integer(i64),
        Float(f64),
    }
    for (expression, expected) in [
        ("EXTRACT(YEAR FROM ts)", Expected::Integer(2024)),
        ("EXTRACT(DOW FROM ts)", Expected::Integer(2)),
        ("EXTRACT(DOY FROM ts)", Expected::Integer(65)),
        ("EXTRACT(EPOCH FROM ts)", Expected::Float(1_709_647_629.0)),
    ] {
        match expected {
            Expected::Integer(expected) => {
                assert_eq!(eval_dt_i64(expression), Some(expected), "{expression}");
            }
            Expected::Float(expected) => {
                assert_eq!(eval_dt_f64(expression), Some(expected), "{expression}");
            }
        }
    }
}

/// PostgreSQL 18 reads `y` and `secs` as `year` and `second`, in `date_part`
/// and in `EXTRACT` alike.
#[test]
fn field_aliases_read_as_postgresql_reads_them() {
    assert_eq!(eval_dt_i64("date_part('y', ts)"), Some(2024));
    assert_eq!(eval_dt_i64("EXTRACT(y FROM ts)"), Some(2024));
    assert_eq!(eval_dt_f64("date_part('secs', ts)"), Some(9.0));
}

/// PostgreSQL 18 refuses `weekday` with `unit "weekday" not recognized`.
#[test]
fn a_field_postgresql_does_not_recognize_is_refused() {
    let err = translate_err(&format!("{DT_DDL}\nSELECT date_part('weekday', ts) FROM t;"));
    assert!(err.contains("weekday"), "expected a refusal naming the field, got: {err}");
    let err = translate_err(&format!("{DT_DDL}\nSELECT EXTRACT(DAYOFWEEK FROM ts) FROM t;"));
    assert!(err.contains("DAYOFWEEK"), "expected a refusal naming the field, got: {err}");
}

#[test]
fn date_trunc_uses_calendar_boundaries() {
    for (expression, expected) in [
        ("date_trunc('month', ts)", "2024-03-01 00:00:00"),
        ("date_trunc('quarter', ts)", "2024-01-01 00:00:00"),
        ("date_trunc('week', ts)", "2024-03-04 00:00:00"),
        ("date_trunc('decade', ts)", "2020-01-01 00:00:00"),
    ] {
        assert_eq!(eval_dt(expression).as_deref(), Some(expected), "{expression}");
    }
}

/// PostgreSQL to_char(TIMESTAMP '2024-03-05 14:07:09', 'YYYY-MM-DD HH24:MI:SS')
/// = '2024-03-05 14:07:09'.
#[test]
fn to_char_datetime_format() {
    assert_eq!(
        eval_dt("to_char(ts, 'YYYY-MM-DD HH24:MI:SS')").as_deref(),
        Some("2024-03-05 14:07:09")
    );
}

/// now() translates to datetime('now'). The result must not be NULL and must
/// look like a timestamp string (at least 10 characters for YYYY-MM-DD).
#[test]
fn now_returns_nonnull_timestamp() {
    let result = eval_dt("now()");
    assert!(result.is_some(), "now() returned NULL");
    let s = result.unwrap();
    assert!(s.len() >= 10, "now() result too short: {s}");
}

/// to_timestamp(0) translates to datetime(0, 'unixepoch') = '1970-01-01
/// 00:00:00'. PostgreSQL to_timestamp(0) = 1970-01-01 00:00:00+00 (Unix epoch).
#[test]
fn to_timestamp_epoch_zero() {
    assert_eq!(eval_dt("to_timestamp(0)").as_deref(), Some("1970-01-01 00:00:00"));
}

// ── String functions
// ──────────────────────────────────────────────────────────

const ROW_HELLO_WORLD: &str = "INSERT INTO t (id, s) VALUES (1, 'Hello World');";

#[test]
fn position_is_one_based_or_zero_when_absent() {
    for (expression, expected) in [("position('World' IN s)", 7), ("position('xyz' IN s)", 0)] {
        assert_eq!(eval_str_i64(ROW_HELLO_WORLD, expression), Some(expected), "{expression}");
    }
}

/// SQLite replace() and PostgreSQL replace() are identical.
/// PostgreSQL replace('Hello World', 'World', 'SQLite') = 'Hello SQLite'.
#[test]
fn replace_all_occurrences() {
    assert_eq!(
        eval_str(ROW_HELLO_WORLD, "replace(s, 'World', 'SQLite')").as_deref(),
        Some("Hello SQLite")
    );
}

/// lpad is not available in standard SQLite; the translation rejects it.
#[test]
fn lpad_is_rejected() {
    let err = translate_err("SELECT lpad(s, 10, ' ') FROM t");
    assert!(
        err.contains("lpad") || err.contains("not available"),
        "expected rejection for lpad, got: {err}"
    );
}

#[test]
fn trimming_respects_selected_ends_and_characters() {
    for (row, expression, expected) in [
        ("INSERT INTO t (id, s) VALUES (1, '  hello  ');", "btrim(s)", "hello"),
        ("INSERT INTO t (id, s) VALUES (1, 'xxxhelloxxx');", "btrim(s, 'x')", "hello"),
        ("INSERT INTO t (id, s) VALUES (1, '  hello  ');", "ltrim(s)", "hello  "),
        ("INSERT INTO t (id, s) VALUES (1, 'xxhelloxx');", "ltrim(s, 'x')", "helloxx"),
        ("INSERT INTO t (id, s) VALUES (1, '  hello  ');", "rtrim(s)", "  hello"),
        ("INSERT INTO t (id, s) VALUES (1, 'xxhelloxx');", "rtrim(s, 'x')", "xxhello"),
    ] {
        assert_eq!(eval_str(row, expression).as_deref(), Some(expected), "{expression} {row}");
    }
}

/// PostgreSQL concat() skips NULL arguments; '||' propagates NULL.
/// PostgreSQL concat('Hello', NULL, ' World') = 'Hello World'.
/// Translated to COALESCE(s, '') || COALESCE(n, '') || COALESCE(' World', '').
#[test]
fn concat_skips_null_args() {
    // n is a NULL integer; concat() must skip it and produce 'Hello World'.
    let row = "INSERT INTO t (id, s, n) VALUES (1, 'Hello', NULL);";
    assert_eq!(eval_str(row, "concat(s, n, ' World')").as_deref(), Some("Hello World"));
}

/// The '||' operator propagates NULL; it differs from concat().
/// PostgreSQL: 'Hello' || NULL::text || ' World' = NULL.
#[test]
fn concat_operator_propagates_null() {
    // CAST(n AS TEXT) = NULL; the whole expression is NULL.
    let row = "INSERT INTO t (id, s, n) VALUES (1, 'Hello', NULL);";
    assert_eq!(eval_str(row, "s || CAST(n AS TEXT) || ' World'"), None);
}

/// PostgreSQL concat_ws(', ', 'a', NULL, 'b') = 'a, b'.
/// NULL value arguments are skipped and the separator is only inserted between
/// non-NULL values.
#[test]
fn concat_ws_skips_null_value_args() {
    // n is NULL; concat_ws skips it, inserting the separator only around 'b'.
    let row = "INSERT INTO t (id, s, n) VALUES (1, 'a', NULL);";
    assert_eq!(eval_str(row, "concat_ws(', ', s, n, 'b')").as_deref(), Some("a, b"));
}

/// upper() on ASCII input is faithful.
/// PostgreSQL upper('hello') = 'HELLO'. SQLite's upper() agrees for ASCII.
#[test]
fn upper_ascii_input() {
    let row = "INSERT INTO t (id, s) VALUES (1, 'hello');";
    assert_eq!(eval_str(row, "upper(s)").as_deref(), Some("HELLO"));
}
