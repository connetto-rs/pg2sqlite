//! Parity for `timestamptz ± interval` with months or days, which PostgreSQL
//! adds on the calendar of the session's `TimeZone`.
//!
//! Each case sets the zone on PostgreSQL and gives the same setting to the
//! deployment as the server's default, which is where pg2sqlite reads the
//! request's zone. PostgreSQL prints an instant in the session zone and the
//! replica holds it in UTC, so both answers are read back into instants and
//! compared, and PostgreSQL's own text is checked against what 18.6 answered
//! when the case was written.
//!
//! A zone with transitions needs the two SQLite functions the application
//! registers, [`zone_functions::register`], backed by sql-values.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::Deployment;

use super::timestamptz_harness::{
    Events, GRANT, ROLES, TABLE, instant, options, select, sqlite_query, zoned,
};
use crate::helpers::{catalogs::CLUSTER_ROLES, zone_functions};

/// `at` is 2026-10-25 12:00 in Rome, on the day its clocks go back.
const AT: &str = "2026-10-25 11:00:00+00";

/// The text the replica holds for [`AT`].
const AT_STORED: &str = "2026-10-25 11:00:00.000000+00:00";

const EVENTS: Events = Events::new(AT, AT_STORED);

#[test]
fn calendar_intervals_follow_the_configured_zone() {
    for (zone, expression, expected) in &[
        (
            "Europe/Rome",
            "timestamptz '2026-10-25 12:00+01' - interval '1 day'",
            "2026-10-24 12:00:00+02",
        ),
        (
            "Europe/Rome",
            "timestamptz '2026-03-31 12:00+02' - interval '1 month'",
            "2026-02-28 12:00:00+01",
        ),
        (
            "Europe/Rome",
            "timestamptz '2026-03-28 12:00+01' + interval '1 day'",
            "2026-03-29 12:00:00+02",
        ),
        (
            "Europe/Rome",
            "timestamptz '2026-10-24 23:30+02' + interval '1 day 1 hour'",
            "2026-10-26 00:30:00+01",
        ),
        ("Europe/Rome", "at - interval '1 day'", "2026-10-24 12:00:00+02"),
        ("Europe/Rome", "interval '1 month' + at", "2026-11-25 12:00:00+01"),
        ("Europe/Rome", "at - span", "2026-10-24 12:00:00+02"),
        ("Europe/Rome", "at - 2 * interval '1 day'", "2026-10-23 12:00:00+02"),
        ("Europe/Rome", "coalesce(at, now()) - interval '1 day'", "2026-10-24 12:00:00+02"),
        ("Europe/Rome", "to_timestamp(1792926000) - interval '1 day'", "2026-10-24 12:00:00+02"),
        (
            "Europe/Rome",
            "CASE WHEN id = 1 THEN at END - interval '1 day'",
            "2026-10-24 12:00:00+02",
        ),
        (
            "+05:30",
            "timestamptz '2026-03-31 02:00+00' - interval '1 month'",
            "2026-02-28 20:30:00-05:30",
        ),
        (
            "+05:30",
            "timestamptz '2026-01-30 20:00+00' + interval '1 month'",
            "2026-02-28 14:30:00-05:30",
        ),
        ("+05:30", "at - span", "2026-10-24 05:30:00-05:30"),
        (
            "interval '+05:30'",
            "timestamptz '2026-03-31 02:00+00' - interval '1 month'",
            "2026-02-28 07:30:00+05:30",
        ),
        (
            "interval '+05:30'",
            "timestamptz '2026-01-30 20:00+00' + interval '1 month'",
            "2026-02-28 01:30:00+05:30",
        ),
        ("interval '+05:30'", "at - span", "2026-10-24 16:30:00+05:30"),
    ] {
        let options = if *zone == "Europe/Rome" { options(zone) } else { zoned(zone) };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            EVENTS.assert_parity(zone, &format!("({expression})::timestamptz"), &options, expected);
        }))
        .unwrap_or_else(|_| panic!("{zone} {expression}"));
    }
}

/// An interval of hours alone moves the instant in every zone, so it needs no
/// zone at all, the UTC wall clock reading the result without one either.
#[test]
fn an_interval_without_months_or_days_needs_no_zone() {
    EVENTS.assert_parity(
        "Europe/Rome",
        "(at + interval '2 hours') AT TIME ZONE 'UTC'",
        &Pg2SqliteOptions::default(),
        "2026-10-25 13:00:00",
    );
}

/// The login role's own setting outranks the server's, and the acting role's
/// outranks both where the deployment applies acting-role settings.
#[test]
fn the_role_settings_choose_the_zone() {
    let roles = "CREATE ROLE app; \
                 ALTER ROLE postgres SET timezone = '+05:30'; \
                 ALTER ROLE app SET timezone = 'Europe/Rome';";
    let deployment = || {
        Deployment::new("postgres", ["app"], [])
            .and_then(|deployment| deployment.with_default_time_zone("UTC"))
            .expect("a valid deployment")
    };
    let login = Pg2SqliteOptions::default().with_deployment(deployment());
    EVENTS.assert_parity_with(
        roles,
        "+05:30",
        "timestamptz '2026-03-31 02:00+00' - interval '1 month'",
        &login,
        "2026-02-28 20:30:00-05:30",
    );
    let acting = Pg2SqliteOptions::default()
        .with_deployment(deployment().with_acting_role_settings())
        .with_acting_role("app")
        .with_time_zone_functions(zone_functions::functions());
    EVENTS.assert_parity_with(
        roles,
        "Europe/Rome",
        "at - interval '1 day'",
        &acting,
        "2026-10-24 12:00:00+02",
    );
}

/// A call to a zone function reverses to `AT TIME ZONE` in the zone it names,
/// which PostgreSQL answers alike in a session of another zone, here UTC. The
/// wall clock 02:30 on 2026-10-25 happens twice in Rome, and both engines
/// take the second, after the clocks go back.
#[test]
fn a_zone_function_reverses_to_at_time_zone() {
    let options = options("Europe/Rome");
    let schema = Pg2Sqlite::default()
        .sql(&format!("{CLUSTER_ROLES}{ROLES}{TABLE}{GRANT}"))
        .and_then(|source| source.build_schema())
        .expect("build the schema");
    let mut replica = EVENTS.replica(ROLES, &options);
    for (call, expected) in [
        (format!("{}(at, 'Europe/Rome')", zone_functions::LOCAL_CLOCK), "2026-10-25 12:00:00"),
        (
            format!("{}('2026-10-25 02:30:00', 'Europe/Rome')", zone_functions::INSTANT),
            "2026-10-25 01:30:00+00",
        ),
    ] {
        let query = select(&call);
        let reversed = Pg2Sqlite::default()
            .reverse_sql(&query, &schema, &options)
            .unwrap_or_else(|error| panic!("pg2sqlite refused to reverse {query}: {error}"))
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        let source = EVENTS.postgres_query("UTC", &reversed);
        assert_eq!(source, expected, "PostgreSQL under UTC: {reversed}");
        let answer = sqlite_query(&mut replica, &query);
        assert_eq!(instant(&answer), instant(&source), "{query} reversed to {reversed}");
    }
}

#[test]
fn a_zone_function_call_without_a_literal_zone_is_refused_in_reverse() {
    let options = options("Europe/Rome");
    let schema = Pg2Sqlite::default()
        .sql(&format!("{CLUSTER_ROLES}{ROLES}{TABLE}{GRANT}"))
        .and_then(|source| source.build_schema())
        .expect("build the schema");
    let error = Pg2Sqlite::default()
        .reverse_sql(
            &select(&format!("{}(at, span)", zone_functions::LOCAL_CLOCK)),
            &schema,
            &options,
        )
        .expect_err("the zone is not a literal");
    assert!(error.to_string().contains("with_time_zone_functions"), "{error}");
}
