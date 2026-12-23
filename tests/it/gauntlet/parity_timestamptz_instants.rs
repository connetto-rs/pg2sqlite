//! Parity for the conversions PostgreSQL computes into the session's
//! `TimeZone`: a wall clock cast to an instant, a date or a timestamp
//! compared with an instant, `timestamptz` and `timetz` text written without
//! an offset, and a time of day given the zone's offset.

use super::timestamptz_harness::{Events, expected, zones};

/// The instant `at` holds, 2026-10-24 23:30:00.25 UTC.
const AT: &str = "2026-10-24 23:30:00.25+00";

/// The text the replica holds for [`AT`].
const AT_STORED: &str = "2026-10-24 23:30:00.250000+00:00";

const EVENTS: Events = Events::new(AT, AT_STORED);

/// A wall clock cast to an instant names it in the zone, Rome's skipped
/// 02:30 taking the offset before the change and its repeated 02:30 the one
/// after.
#[test]
fn a_wall_clock_cast_to_an_instant_reads_in_the_zone() {
    for (expression, expectations) in [
        (
            "ts::timestamptz",
            expected(
                "2026-10-24 23:30:00+02",
                "2026-10-24 23:30:00+00",
                "2026-10-24 23:30:00-05:30",
                "2026-10-24 23:30:00+05:30",
            ),
        ),
        (
            "timestamp '2026-03-29 02:30'::timestamptz",
            expected(
                "2026-03-29 03:30:00+02",
                "2026-03-29 02:30:00+00",
                "2026-03-29 02:30:00-05:30",
                "2026-03-29 02:30:00+05:30",
            ),
        ),
        (
            "timestamp '2026-10-25 02:30:00.123456'::timestamptz",
            expected(
                "2026-10-25 02:30:00.123456+01",
                "2026-10-25 02:30:00.123456+00",
                "2026-10-25 02:30:00.123456-05:30",
                "2026-10-25 02:30:00.123456+05:30",
            ),
        ),
        (
            "date '2026-10-25'::timestamptz",
            expected(
                "2026-10-25 00:00:00+02",
                "2026-10-25 00:00:00+00",
                "2026-10-25 00:00:00-05:30",
                "2026-10-25 00:00:00+05:30",
            ),
        ),
        (
            "ts::date::timestamptz",
            expected(
                "2026-10-24 00:00:00+02",
                "2026-10-24 00:00:00+00",
                "2026-10-24 00:00:00-05:30",
                "2026-10-24 00:00:00+05:30",
            ),
        ),
        (
            "(ts + interval '1 hour')::timestamptz",
            expected(
                "2026-10-25 00:30:00+02",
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
