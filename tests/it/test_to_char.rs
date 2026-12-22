//! Tests for `to_char` translation to SQLite `strftime`.

use diesel::Connection;
use helpers::{
    assert_translated_statements_run as assert_all_stmts_parse_as_sqlite,
    translate_default_joined as translate,
};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP);";

#[test]
fn to_char_formats_calendar_clock_and_iso_week_fields() {
    for (template, expected, execution) in [
        ("YYYY-MM-DD HH24:MI:SS", "strftime('%Y-%m-%d %H:%M:%S'", None),
        ("HH12:MI", "strftime('%I:%M'", None),
        ("IYYY-IW-ID", "strftime('%G-%V-%u'", Some("2025-01-1")),
    ] {
        let sql = format!("{TABLE} SELECT to_char(ts, '{template}') FROM t;");
        let output = translate(&sql).unwrap_or_else(|error| panic!("{template} {error}"));
        assert!(output.contains(expected), "{template} {output}");
        if let Some(expected_value) = execution {
            let select_statement = BothCatalogs::default()
                .sql(&format!("SELECT to_char(TIMESTAMP '2024-12-30 00:00:00', '{template}');"))
                .unwrap_or_else(|error| panic!("{template} {error}"))
                .translate(&Pg2SqliteOptions::default())
                .unwrap_or_else(|error| panic!("{template} {error}"))
                .into_vec()
                .into_iter()
                .find(|statement| !statement.to_string().starts_with("PRAGMA"))
                .unwrap_or_else(|| panic!("{template}"))
                .to_string();
            let mut connection = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
            let value: String =
                crate::helpers::raw_query::query_value(&mut connection, &select_statement, [])
                    .unwrap_or_else(|error| panic!("{template} {error}"));
            assert_eq!(value, expected_value, "{template} {select_statement}");
        } else {
            assert_all_stmts_parse_as_sqlite(&sql);
        }
    }
}

// Error cases

#[test]
fn to_char_number_format_causes_error() {
    let sql = format!("{TABLE} SELECT to_char(id, '999') FROM t;");
    let result = translate(&sql);
    assert!(result.is_err(), "Number format '999' should produce an error");
    let err = result.unwrap_err();
    assert!(
        err.to_lowercase().contains("unsupported") || err.contains("printf"),
        "Error should mention unsupported or printf, got: {err}"
    );
}

#[test]
fn to_char_dynamic_format_causes_error() {
    // Format is a column reference, not a string literal
    let sql = "CREATE TABLE t (id INT, ts TIMESTAMP, fmt TEXT);
               SELECT to_char(ts, fmt) FROM t;";
    let result = translate(sql);
    assert!(result.is_err(), "Dynamic format should produce an error");
    let err = result.unwrap_err();
    assert!(err.to_lowercase().contains("literal"), "Error should mention 'literal', got: {err}");
}

// to_char refuses a window OVER clause, R120

/// Flipped R120 pin. `to_char(...) OVER (...)` is not PostgreSQL, which
/// accepts OVER only on a window or aggregate function, and the old
/// passthrough emitted `strftime(...) OVER (...)`, which SQLite refuses with
/// `may not be used as a window function`. The translator now refuses.
#[test]
fn to_char_with_an_over_clause_is_refused() {
    let sql = "CREATE TABLE events(id INT PRIMARY KEY, ts TIMESTAMP, user_id INT); \
               SELECT to_char(ts, 'YYYY-MM-DD') OVER (PARTITION BY user_id) FROM events;";
    let err = helpers::translate_default_joined_parserdb(sql)
        .expect_err("OVER on to_char() is not PostgreSQL");
    assert!(
        err.contains("to_char") && err.contains("OVER"),
        "the refusal should name the function and OVER: {err}"
    );
}

#[test]
fn to_char_wrong_arg_count_causes_error() {
    let sql = "SELECT to_char(NOW());";
    let result = helpers::translate_default_joined_parserdb(sql);
    assert!(result.is_err(), "to_char with 1 argument should produce an error");
    let err = result.unwrap_err();
    assert!(
        err.contains('2') || err.to_lowercase().contains("argument"),
        "Error should mention argument count, got: {err}"
    );
}
