//! Fractional seconds survive `extract(epoch)`, `to_timestamp`, `make_time`
//! and `make_timestamp`.
//!
//! All four used to round to whole seconds without saying so:
//! `strftime('%s', ...)` has no fractional part, `datetime(e, 'unixepoch')`
//! renders none, and `printf('%02d', ...)` truncates the argument it is given.
//!
//! SQLite stops at milliseconds where PostgreSQL carries microseconds, so the
//! two agree to three decimal places and no further. That ceiling is pinned
//! here and documented in the README, since only the timestamp paths hit it:
//! `make_time` formats its own argument and never goes through SQLite's date
//! machinery, so it keeps a microsecond.
//!
//! Every expected value below was read off PostgreSQL 17 before the change.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::{helpers, helpers::raw_query::FromCell};
const TABLE: &str = "CREATE TABLE t (ts TIMESTAMP, n DOUBLE PRECISION);";

fn translate(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{TABLE}\n{pg}"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a probe statement")
}

fn evaluate<T: FromCell>(pg: &str) -> T {
    helpers::evaluate_probe(&translate(pg))
}

/// Reverse translates one SQLite statement back to PostgreSQL.
fn reverse(sqlite: &str) -> String {
    let translator = Pg2Sqlite::default().sql(TABLE).expect("parse the schema");
    let schema = translator.build_schema().expect("build the schema");
    translator
        .reverse_sql(sqlite, &schema, &Pg2SqliteOptions::default())
        .expect("reverse translate")
        .pop()
        .expect("a statement")
        .to_string()
}

/// PostgreSQL answers 08:15:00.000001 and 08:15:59.999999. `make_time` formats
/// its own argument, so it is exact to the microsecond where the timestamp
/// paths stop at the millisecond.
#[test]
fn make_time_keeps_a_microsecond() {
    assert_eq!(evaluate::<String>("SELECT make_time(8, 15, 0.000001);"), "08:15:00.000001");
    assert_eq!(evaluate::<String>("SELECT make_time(8, 15, 59.999999);"), "08:15:59.999999");
}

/// PostgreSQL answers 2024-03-05 14:07:09.5 and 2024-03-05 14:07:09. The item
/// named only `make_time`, and the same builder serves this one.
#[test]
fn make_timestamp_keeps_the_fraction() {
    assert_eq!(
        evaluate::<String>("SELECT make_timestamp(2024, 3, 5, 14, 7, 9.5);"),
        "2024-03-05 14:07:09.5"
    );
    assert_eq!(
        evaluate::<String>("SELECT make_timestamp(2024, 3, 5, 14, 7, 9);"),
        "2024-03-05 14:07:09"
    );
}

#[test]
fn make_date_is_unaffected() {
    assert_eq!(evaluate::<String>("SELECT make_date(2024, 3, 5);"), "2024-03-05");
}

/// PostgreSQL answers NULL when any argument is NULL. `printf` renders a NULL
/// as zero, so every one of these used to answer a plausible wrong string.
#[test]
fn a_null_argument_makes_every_make_function_null() {
    for call in [
        "make_date(2024, NULL, 5)",
        "make_date(NULL, 3, 5)",
        "make_time(8, 15, NULL)",
        "make_time(NULL, 15, 0.5)",
        "make_timestamp(2024, 3, 5, 14, 7, NULL)",
    ] {
        assert_eq!(
            evaluate::<Option<String>>(&format!("SELECT {call};")),
            None,
            "{call} must be NULL"
        );
    }
}

// ---------- the ceiling ----------

/// PostgreSQL answers 1709647629.123456 and 2024-03-05 14:07:09.123456.
/// SQLite's date functions hold milliseconds, so both stop at three decimals.
/// This is the README's caveat, pinned so it cannot go stale unnoticed.
#[test]
fn the_timestamp_paths_stop_at_the_millisecond() {
    let epoch: f64 = evaluate("SELECT extract(epoch from timestamp '2024-03-05 14:07:09.123456');");
    assert!((epoch - 1_709_647_629.123).abs() < 1e-6, "got {epoch}");
    assert_eq!(
        evaluate::<String>("SELECT to_timestamp(1709647629.123456);"),
        "2024-03-05 14:07:09.123"
    );
}

/// The shapes the crate itself emits have to come back, or it can no longer
/// read its own output. This reverses the exact emitted text rather than a
/// hand-written equivalent, so a change to either direction that forgets the
/// other fails here.
#[test]
fn the_crate_reads_back_what_it_emitted() {
    for pg in ["SELECT extract(epoch from ts) FROM t;", "SELECT to_timestamp(n) FROM t;"] {
        let emitted = translate(pg);
        let restored = reverse(&format!("{emitted};"));
        let wanted =
            if pg.contains("epoch from") { "EXTRACT(EPOCH FROM ts)" } else { "to_timestamp(n)" };
        assert!(restored.contains(wanted), "{pg}\n  emitted {emitted}\n  restored {restored}");
    }
}
