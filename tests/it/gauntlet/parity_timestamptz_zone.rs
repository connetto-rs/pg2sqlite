//! Parity for `timestamptz ± interval` with months or days, which PostgreSQL
//! adds on the calendar of the session's `TimeZone`.
//!
//! Each case sets the zone on PostgreSQL and gives the same setting to the
//! deployment as the server's default, which is where pg2sqlite reads the
//! request's zone. PostgreSQL prints an instant in the session zone and the
//! replica holds it in UTC, so both answers are read back into instants and
//! compared, and PostgreSQL's own text is checked against what 18.6 answered
//! when the case was written.

use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_traits::structs::Deployment;

use super::timestamptz_harness::{Events, refusal, zoned};
use crate::helpers::acting::ActingAs;

/// The instant `at` holds.
const AT: &str = "2026-10-25 11:00:00+00";

/// The text the replica holds for [`AT`].
const AT_STORED: &str = "2026-10-25 11:00:00.000000+00:00";

const EVENTS: Events = Events::new(AT, AT_STORED);

#[test]
fn calendar_intervals_follow_the_configured_zone() {
    for (zone, expression, expected) in &[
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
        let options = zoned(zone);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            EVENTS.assert_parity(zone, &format!("({expression})::timestamptz"), &options, expected);
        }))
        .unwrap_or_else(|_| panic!("{zone} {expression}"));
    }
}

/// What needs the wall clock of a zone whose offset changes is refused.
#[test]
fn a_zone_whose_offset_changes_is_refused() {
    let options = zoned("Europe/Rome");
    for expression in [
        "at::date",
        "at::timestamp",
        "at::time",
        "at::timetz",
        "at::text",
        "extract(hour from at)",
        "extract(timezone from at)",
        "date_part('day', at)",
        "to_char(at, 'YYYY-MM-DD HH24:MI:SS')",
        "to_char(at, 'OF')",
        "to_char(at, 'TZ')",
        "to_char(date '2026-10-24', 'HH24 OF')",
        "date_trunc('day', at)",
        "localtimestamp",
        "localtime",
        "current_date",
        "current_time",
        "ts::timestamptz",
        "date '2026-10-25'::timestamptz",
        "time '12:00'::timetz",
        "timetz '12:00'",
        "ts < at",
        "at - interval '1 day'",
        "interval '1 month' + at",
        "at - 2 * interval '1 day'",
        "at - span",
        "coalesce(at, now()) - interval '1 day'",
        "to_timestamp(1792926000) - interval '1 day'",
    ] {
        let error = refusal(expression, &options);
        assert!(
            error.contains("'Europe/Rome', whose UTC offset changes")
                && error.contains("Set the request's zone to UTC or to a fixed offset"),
            "{expression}: {error}"
        );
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
                 ALTER ROLE app SET timezone = '+02';";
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
        .acting_as("app");
    EVENTS.assert_parity_with(
        roles,
        "+02",
        "timestamptz '2026-03-30 23:00+00' - interval '1 month'",
        &acting,
        "2026-02-28 01:00:00+02",
    );
}
