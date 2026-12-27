//! Parity for the conversions PostgreSQL computes into the session's
//! `TimeZone`: a wall clock cast to an instant, a date or a timestamp
//! compared with an instant, `timestamptz` and `timetz` text written without
//! an offset, and a time of day given the zone's offset.

use diesel::{Connection, RunQueryDsl, SqliteConnection};
use pg2sqlite::prelude::ArrayRepresentation;

use super::timestamptz_harness::{
    Events, GRANT, ROLES, TABLE, expected, instant, refusal, sqlite_query, zoned, zones,
};
use crate::helpers::catalogs::BothCatalogs;

/// The instant `at` holds, 2026-10-24 23:30:00.25 UTC.
const AT: &str = "2026-10-24 23:30:00.25+00";

/// The text the replica holds for [`AT`].
const AT_STORED: &str = "2026-10-24 23:30:00.250000+00:00";

const EVENTS: Events = Events::new(AT, AT_STORED);

/// A wall clock cast to an instant names it in the zone.
#[test]
fn a_wall_clock_cast_to_an_instant_reads_in_the_zone() {
    for (expression, expectations) in [
        (
            "ts::timestamptz",
            expected(
                "2026-10-24 23:30:00+00",
                "2026-10-24 23:30:00-05:30",
                "2026-10-24 23:30:00+05:30",
            ),
        ),
        (
            "timestamp '2026-03-29 02:30'::timestamptz",
            expected(
                "2026-03-29 02:30:00+00",
                "2026-03-29 02:30:00-05:30",
                "2026-03-29 02:30:00+05:30",
            ),
        ),
        (
            "timestamp '2026-10-25 02:30:00.123456'::timestamptz",
            expected(
                "2026-10-25 02:30:00.123456+00",
                "2026-10-25 02:30:00.123456-05:30",
                "2026-10-25 02:30:00.123456+05:30",
            ),
        ),
        (
            "date '2026-10-25'::timestamptz",
            expected(
                "2026-10-25 00:00:00+00",
                "2026-10-25 00:00:00-05:30",
                "2026-10-25 00:00:00+05:30",
            ),
        ),
        (
            "ts::date::timestamptz",
            expected(
                "2026-10-24 00:00:00+00",
                "2026-10-24 00:00:00-05:30",
                "2026-10-24 00:00:00+05:30",
            ),
        ),
        (
            "(ts + interval '1 hour')::timestamptz",
            expected(
                "2026-10-25 00:30:00+00",
                "2026-10-25 00:30:00-05:30",
                "2026-10-25 00:30:00+05:30",
            ),
        ),
    ] {
        for ((zone, opts), want) in zones().iter().zip(expectations) {
            EVENTS.assert_parity(zone, expression, opts, want);
        }
    }
}

/// `timetz` text without an offset takes the zone's.
#[test]
fn a_time_without_an_offset_takes_the_zones() {
    for ((zone, opts), want) in
        zones().iter().zip(expected("12:00:00+00", "12:00:00-05:30", "12:00:00+05:30"))
    {
        EVENTS.assert_timetz(zone, "timetz '12:00'", opts, want);
    }
}

/// A wall clock a column's `DEFAULT` computes names its instant in the zone.
#[test]
fn a_wall_clock_default_of_an_instant_column_reads_in_the_zone() {
    const PLANNED: &str = "CREATE TABLE planned (id INTEGER PRIMARY KEY, at TIMESTAMPTZ NOT NULL \
                           DEFAULT (timestamp '2026-10-24 23:30' + interval '1 hour')); \
                           INSERT INTO planned (id) VALUES (1);";
    const QUERY: &str = "SELECT CAST(at AS TEXT) AS val FROM planned";
    for ((zone, opts), want) in zones().iter().zip(expected(
        "2026-10-25 00:30:00+00",
        "2026-10-25 00:30:00-05:30",
        "2026-10-25 00:30:00+05:30",
    )) {
        assert_eq!(EVENTS.postgres_query_after(zone, PLANNED, QUERY), want, "{zone}");
        let mut statements = BothCatalogs::default()
            .sql(&format!(
                "{ROLES}{TABLE}{GRANT}{PLANNED}GRANT SELECT, INSERT ON planned TO app;{QUERY};"
            ))
            .and_then(|source| source.translate(opts))
            .unwrap_or_else(|error| panic!("pg2sqlite refused the default under {zone}: {error}"))
            .into_vec();
        let query = statements.pop().expect("the translated SELECT").to_string();
        let mut replica = SqliteConnection::establish(":memory:").expect("open SQLite");
        for statement in &statements {
            // Translated DDL is runtime text no typed DSL carries.
            diesel::sql_query(statement.to_string())
                .execute(&mut replica)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
        assert_eq!(instant(&sqlite_query(&mut replica, &query)), instant(want), "{zone}");
    }
}

/// `now()` read as a `timestamp` answers the zone's wall clock.
#[test]
fn now_read_as_a_wall_clock_answers_in_the_zone() {
    for (zone, opts) in zones() {
        let (source, replica) =
            EVENTS.split_clock(zone, &opts, "CAST(now()::timestamp AS TEXT)", 1);
        let apart = instant(&source[0]) - instant(&replica[0]);
        assert!(apart.abs() < 60_000_000, "{zone}: PostgreSQL {source:?}, the replica {replica:?}");
    }
}

/// The text of an instant reads it more than once outside UTC, which a value
/// that differs on each read cannot take.
#[test]
fn a_volatile_instant_printed_outside_utc_is_refused() {
    let error = refusal("clock_timestamp()::text", &zoned("+05:30"));
    assert!(
        error.contains("clock_timestamp") && error.contains("more than one place"),
        "the duplicated-operand refusal: {error}"
    );
}

/// UTC gives a `timestamptz` and a `timestamp` one calendar, so an operand
/// whose type does not settle shifts there.
#[test]
fn an_operand_of_unsettled_type_shifts_in_utc() {
    let options = zoned("UTC").with_array_representation(ArrayRepresentation::Json);
    EVENTS.assert_parity(
        "UTC",
        "(ARRAY[at])[1] + interval '1 day'",
        &options,
        "2026-10-25 23:30:00.25+00",
    );
}
