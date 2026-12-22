//! `infinity` and `-infinity` in `date`, `timestamp` and `timestamptz`
//! columns, compared against PostgreSQL 18 over a finite, an infinite, a
//! negatively infinite and a NULL row.

use diesel::{
    PgConnection, QueryableByName, RunQueryDsl,
    sql_types::{Nullable, Text},
};

use crate::helpers::{
    deployment::{utc_request, utc_script},
    postgres as postgres_harness,
    run_translated::run_translated_with,
};

const SCHEMA: &str = "CREATE TABLE moments (id integer PRIMARY KEY, d date, ts timestamp, \
                      tstz timestamptz, iv interval);
INSERT INTO moments VALUES
    (1, '2024-02-29', '2024-02-29 23:59:59.25', '2024-02-29 23:59:59.25+00', '3 days'),
    (2, 'infinity', 'Infinity', '+infinity', '1 month 2 hours'),
    (3, '-infinity', ' -INFINITY ', '-infinity', '-1 day'),
    (4, NULL, NULL, NULL, '1 day');";

#[derive(QueryableByName)]
struct TextRow {
    #[diesel(sql_type = Nullable<Text>)]
    value: Option<String>,
}

/// Every row `select` answers on PostgreSQL, read as text.
fn postgresql(connection: &mut PgConnection, select: &str) -> Vec<Option<String>> {
    // The probe is an arbitrary expression under test, which the typed DSL
    // cannot express.
    diesel::sql_query(format!("SELECT CAST(({select}) AS text) AS value FROM moments ORDER BY id"))
        .load::<TextRow>(connection)
        .unwrap_or_else(|error| panic!("{select}: {error}"))
        .into_iter()
        .map(|row| row.value)
        .collect()
}

/// Every row `select` answers on the replica, read as text.
fn replica(select: &str) -> Vec<Option<String>> {
    run_translated_with(
        &utc_script(&format!(
            "{SCHEMA}\nSELECT CAST(({select}) AS text) AS value FROM moments ORDER BY id;"
        )),
        &utc_request(),
    )
}

fn replica_parserdb(select: &str) -> Vec<Option<String>> {
    crate::helpers::run_translated::run_translated_with_parserdb(
        &utc_script(&format!(
            "{SCHEMA}\nSELECT CAST(({select}) AS text) AS value FROM moments ORDER BY id;"
        )),
        &utc_request(),
    )
}

fn utc_postgresql() -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database_in_zone("UTC");
    postgres_harness::apply(connection.connection(), SCHEMA).expect("PostgreSQL takes the schema");
    connection
}

/// Whether two printed answers are the same value. PostgreSQL prints a
/// boolean as `true` and a numeric at its scale, the replica as `1` and the
/// shortest float, `Inf` for an infinity.
fn same_answer(postgresql: Option<&str>, replica: Option<&str>) -> bool {
    match (postgresql, replica) {
        (Some("true"), Some("1")) | (Some("false"), Some("0")) => true,
        (Some(expected), Some(got)) => {
            expected == got
                || matches!(
                    (expected.parse::<f64>(), got.parse::<f64>()),
                    (Ok(expected), Ok(got)) if expected.total_cmp(&got).is_eq()
                )
        }
        (expected, got) => expected == got,
    }
}

/// Asserts each expression answers on the replica what PostgreSQL answers.
fn assert_parity(expressions: &[&str]) {
    assert_parity_with(expressions, replica);
}

fn assert_parity_parserdb(expressions: &[&str]) {
    assert_parity_with(expressions, replica_parserdb);
}

fn assert_parity_with(expressions: &[&str], replica: fn(&str) -> Vec<Option<String>>) {
    let mut connection = utc_postgresql();
    let mismatches: Vec<String> = expressions
        .iter()
        .filter_map(|expression| {
            let expected = postgresql(connection.connection(), expression);
            let got = replica(expression);
            let agree = expected.len() == got.len()
                && expected
                    .iter()
                    .zip(&got)
                    .all(|(expected, got)| same_answer(expected.as_deref(), got.as_deref()));
            (!agree).then(|| format!("{expression}: PostgreSQL {expected:?}, replica {got:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn isfinite_matches_postgresql() {
    assert_parity(&["isfinite(d)", "isfinite(ts)", "isfinite(tstz)", "NOT isfinite(tstz)"]);
}

#[test]
fn comparisons_order_the_infinities_as_postgresql_does() {
    assert_parity(&[
        "ts < '2024-03-01'",
        "ts > '-infinity'",
        "tstz = 'infinity'",
        "tstz >= '-infinity'::timestamptz",
        "d BETWEEN '-infinity' AND '2024-03-01'",
        "ts IN ('infinity', '2024-02-29 23:59:59.25')",
        "d IS DISTINCT FROM 'infinity'",
        "greatest(ts, timestamp '2024-03-01')",
        "least(d, '2024-03-01')",
        "(SELECT min(ts) FROM moments)",
        "(SELECT max(tstz) FROM moments)",
        "(SELECT min(d) FROM moments WHERE id > 1)",
        "(SELECT string_agg(id::text, ',' ORDER BY ts) FROM moments)",
        "(SELECT string_agg(id::text, ',' ORDER BY d DESC) FROM moments)",
    ]);
}

#[test]
fn temporal_conversions_and_shifts_preserve_infinity() {
    assert_parity(&[
        "d::timestamp",
        "d::timestamptz",
        "ts::date",
        "ts::timestamptz",
        "tstz::timestamp",
        "tstz::date",
        "ts::timestamp(0)",
        "tstz::timestamptz(2)",
        "ts::time",
        "tstz::time",
        "tstz::timetz IS NULL",
        "ts AT TIME ZONE '+02:00'",
        "ts AT TIME ZONE 'UTC'",
        "tstz AT TIME ZONE '-05:00'",
        "tstz AT TIME ZONE 'UTC'",
        "ts + interval '1 day'",
        "ts - interval '1 month 2 hours'",
        "tstz + interval '1 day'",
        "tstz - interval '1 year'",
        "d + interval '1 day'",
        "interval '1 day' + d",
        "ts + iv",
        "d - iv",
        "tstz + iv",
        "date_trunc('second', ts)",
        "date_trunc('second', tstz)",
        "date_trunc('second', d)",
        "date_trunc('millisecond', ts)",
        "date_trunc('millisecond', tstz)",
        "date_trunc('millisecond', d)",
        "date_trunc('day', ts)",
        "date_trunc('day', tstz)",
        "date_trunc('day', d)",
        "date_trunc('week', ts)",
        "date_trunc('week', tstz)",
        "date_trunc('week', d)",
        "date_trunc('month', ts)",
        "date_trunc('month', tstz)",
        "date_trunc('month', d)",
        "date_trunc('quarter', ts)",
        "date_trunc('quarter', tstz)",
        "date_trunc('quarter', d)",
        "date_trunc('year', ts)",
        "date_trunc('year', tstz)",
        "date_trunc('year', d)",
        "date_trunc('decade', ts)",
        "date_trunc('decade', tstz)",
        "date_trunc('decade', d)",
    ]);
}

#[test]
fn extract_answers_postgresql_infinity_or_null_by_field() {
    let mut expressions = Vec::new();
    for field in ["year", "month", "day", "dow", "doy", "epoch", "isoyear", "week", "isodow"] {
        for column in ["d", "ts", "tstz"] {
            expressions.push(format!("extract({field} from {column})"));
            expressions.push(format!("date_part('{field}', {column})"));
        }
    }
    for field in ["hour", "minute", "second"] {
        for column in ["ts", "tstz"] {
            expressions.push(format!("extract({field} from {column})"));
        }
    }
    expressions.push("date_part('hour', d)".to_string());
    expressions.push("extract(timezone from tstz)".to_string());
    expressions.push("extract(timezone_hour from tstz)".to_string());
    expressions.push("extract(year from ts) > 3000".to_string());
    let expressions: Vec<&str> = expressions.iter().map(String::as_str).collect();
    assert_parity(&expressions);
}

#[test]
fn the_epoch_of_a_difference_follows_the_infinite_side() {
    assert_parity(&[
        "extract(epoch from ts - timestamp '2024-01-01')",
        "extract(epoch from timestamp '2024-01-01' - ts)",
        "extract(epoch from tstz - timestamptz '2024-01-01 00:00:00+00')",
        "date_part('epoch', timestamp '2024-01-01' - ts)",
    ]);
}

#[test]
fn to_char_answers_null_for_an_infinity() {
    assert_parity(&["to_char(ts, 'YYYY-MM-DD')", "to_char(tstz, 'HH24:MI')", "to_char(d, 'YYYY')"]);
}

#[test]
fn date_arithmetic_keeps_the_infinity_and_answers_null_where_postgresql_raises() {
    // PostgreSQL raises `cannot subtract infinite dates` on rows 2 and 3.
    assert_parity_parserdb(&["d + 1", "d - 1", "7 + d", "(d + 1) + id"]);
    assert_eq!(
        replica_parserdb("d - date '2024-01-01'"),
        [Some("59".to_string()), None, None, None]
    );
    assert_eq!(
        replica_parserdb("date '2024-01-01' - d"),
        [Some("-59".to_string()), None, None, None]
    );
}

#[test]
fn arithmetic_postgresql_raises_over_infinite_literals_is_refused() {
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT date 'infinity' - date '2024-01-01';",
        "cannot subtract infinite dates",
    );
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT extract(epoch FROM timestamp 'infinity' - timestamp 'infinity');",
        "interval out of range",
    );
}

#[test]
fn to_timestamp_of_an_infinite_epoch_is_infinite() {
    assert_parity_parserdb(&[
        "to_timestamp(extract(epoch from tstz))",
        "to_timestamp('Infinity')",
        "to_timestamp(' -Inf ')",
        "to_timestamp(-1)",
    ]);
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT to_timestamp('NaN');",
        "timestamp cannot be NaN",
    );
}

#[test]
fn a_date_shifted_by_a_volatile_count_answers_the_finite_rows() {
    assert_eq!(
        replica("d + (random() * 0)::integer"),
        [Some("2024-02-29".to_string()), None, None, None]
    );
    assert_eq!(
        replica("(d + (random() * 0)::integer) + id"),
        [Some("2024-03-01".to_string()), None, None, None]
    );
}

#[test]
fn a_float_infinity_reverses_to_one_postgresql_reads() {
    let mut connection = utc_postgresql();
    for (sqlite, printed) in [("9e999", "Infinity"), ("-9e999", "-Infinity")] {
        let reversed = crate::helpers::reverse_translate_sql(&format!("SELECT {sqlite}"))
            .expect("the REAL infinity reverses");
        let expression = reversed.strip_prefix("SELECT ").expect("a select");
        assert_eq!(
            postgresql(connection.connection(), expression),
            vec![Some(printed.to_string()); 4]
        );
    }
}

#[test]
fn a_time_of_day_has_no_infinity() {
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT 'infinity'::time;",
        "invalid input syntax for type time",
    );
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT 'infinity'::timetz;",
        "invalid input syntax for type time with time zone",
    );
}

#[test]
fn isfinite_of_an_untyped_literal_is_refused_as_postgresql_refuses_it() {
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT isfinite('infinity');",
        "isfinite(unknown) is not unique",
    );
    crate::helpers::translate::assert_refused_parserdb(
        "SELECT isfinite(NULL);",
        "isfinite(unknown) is not unique",
    );
}

#[test]
fn text_spelling_an_infinity_casts_to_it() {
    for column_type in ["date", "timestamp", "timestamptz"] {
        assert_eq!(
            crate::helpers::run_translated::run_translated_with_parserdb(
                &utc_script(&format!(
                    "CREATE TABLE spellings(id integer PRIMARY KEY, txt text);
                     INSERT INTO spellings VALUES (1, 'Infinity'), (2, ' +infinity '), \
                     (3, '-INFINITY'), (4, '++infinity');
                     SELECT CAST(txt::{column_type} AS text) FROM spellings ORDER BY id;"
                )),
                &utc_request(),
            ),
            [
                Some("infinity".to_string()),
                Some("infinity".to_string()),
                Some("-infinity".to_string()),
                None
            ],
            "{column_type}"
        );
    }
}
