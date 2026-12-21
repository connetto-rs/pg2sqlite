//! A replica holds every `timestamptz` as UTC text with microseconds and an
//! explicit zero offset, `YYYY-MM-DD HH:MM:SS.ffffff+00:00`.
//!
//! The upload adapter refuses text without an offset, and a snapshot and a
//! live change of one row have to be byte-identical, so every write the
//! translation emits into a `timestamptz` column produces that one form.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::{run_translated_utc, run_translated_with};

use crate::helpers::run_translated as run_translated_helper;

fn rows(pg: &str) -> Vec<Option<String>> {
    run_translated_with(pg, &Pg2SqliteOptions::default())
}

#[test]
fn a_timestamptz_literal_is_written_in_utc_with_microseconds() {
    for (literal, stored) in [
        ("2026-09-23 13:42:07.957522+00", "2026-09-23 13:42:07.957522+00:00"),
        ("2026-09-23 15:42:07+02", "2026-09-23 13:42:07.000000+00:00"),
        ("2026-09-23 19:12:07.5+05:30", "2026-09-23 13:42:07.500000+00:00"),
        ("2026-09-23T13:42:07Z", "2026-09-23 13:42:07.000000+00:00"),
        // PostgreSQL rounds the seventh digit with rint over the parsed
        // double, so 0.0000025 lands on 2 and 0.9999995 carries into the
        // second. Measured on PostgreSQL 16.
        ("2026-09-23 13:42:07.9999995+00", "2026-09-23 13:42:08.000000+00:00"),
        ("2026-09-23 13:42:07.0000025+00", "2026-09-23 13:42:07.000002+00:00"),
        ("2026-09-23 13:42:07.1234567+00", "2026-09-23 13:42:07.123457+00:00"),
        // Across midnight, the month and the year.
        ("2027-01-01 01:00:00+02", "2026-12-31 23:00:00.000000+00:00"),
        ("2024-02-28 22:00:00-03", "2024-02-29 01:00:00.000000+00:00"),
    ] {
        assert_eq!(
            rows(&format!(
                "CREATE TABLE t (at timestamptz);
                 INSERT INTO t (at) VALUES ('{literal}');
                 SELECT at FROM t;"
            )),
            vec![Some(stored.to_string())],
            "{literal}"
        );
    }
    // Text without an offset reads in the request's zone.
    assert_eq!(
        run_translated_utc(
            "CREATE TABLE t (at timestamptz);
             INSERT INTO t (at) VALUES ('2026-09-23 13:42:07');
             SELECT at FROM t;"
        ),
        vec![Some("2026-09-23 13:42:07.000000+00:00".to_string())]
    );
}

#[test]
fn a_value_crossing_between_zoned_and_zoneless_columns_takes_the_target_form() {
    for (write, stored) in [
        ("INSERT INTO t (id, at) SELECT 2, naive FROM t", "2026-09-23 13:42:07.500000+00:00"),
        (
            "INSERT INTO t (id, at) SELECT 2, naive::timestamptz FROM t",
            "2026-09-23 13:42:07.500000+00:00",
        ),
        ("UPDATE t SET at = naive", "2026-09-23 13:42:07.500000+00:00"),
        (
            "INSERT INTO t (id, at) VALUES (1, now()) ON CONFLICT (id) DO UPDATE SET at = t.naive",
            "2026-09-23 13:42:07.500000+00:00",
        ),
        ("UPDATE t SET naive = at", "2026-09-23 13:42:07"),
        ("INSERT INTO t (id, naive) SELECT 2, at FROM t", "2026-09-23 13:42:07"),
    ] {
        let column = if stored.ends_with("+00:00") { "at" } else { "naive" };
        let written = run_translated_utc(&format!(
            "CREATE TABLE t (id int PRIMARY KEY, at timestamptz, naive timestamp);
             INSERT INTO t (id, at, naive)
                 VALUES (1, '2026-09-23 13:42:07+00', '2026-09-23 13:42:07.5');
             {write};
             SELECT {column} FROM t ORDER BY id DESC LIMIT 1;"
        ));
        assert_eq!(written, vec![Some(stored.to_string())], "{write}");
    }
}

#[test]
fn the_canonical_form_reverses_to_now_or_a_timestamptz_cast() {
    let translator = Pg2Sqlite::default().sql("CREATE TABLE t (at timestamptz);").expect("parse");
    let schema = translator.build_schema().expect("schema");
    for (sqlite, postgres) in [
        ("SELECT strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now')", "SELECT NOW()"),
        (
            "SELECT strftime('%Y-%m-%d %H:%M:%f000+00:00', at) FROM t",
            "SELECT at::TIMESTAMPTZ FROM t",
        ),
    ] {
        let reversed =
            translator.reverse_sql(sqlite, &schema, &Pg2SqliteOptions::default()).expect("reverse");
        assert_eq!(
            reversed.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [postgres],
            "{sqlite}"
        );
    }
    // A trailing modifier shifts the instant, so it cannot collapse to NOW().
    translator
        .reverse_sql(
            "SELECT strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now', '+1 day')",
            &schema,
            &Pg2SqliteOptions::default(),
        )
        .expect_err("the modifier has no PostgreSQL form here");
}
