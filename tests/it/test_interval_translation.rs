//! Red tests for PG INTERVAL arithmetic to SQLite date modifiers.
//!
//! `ts + INTERVAL 'N unit'` becomes `datetime(ts, '+N unit')`, and minus
//! becomes `'-N unit'`. Multi-unit intervals emit one modifier per unit.
//! Standalone INTERVAL stays unsupported (no SQLite target). Every request
//! runs in UTC, whose calendar SQLite's modifiers compute.

use diesel::connection::SimpleConnection;
use pg2sqlite::prelude::Pg2Sqlite;

use crate::helpers::{
    self,
    catalogs::BothCatalogs,
    deployment::{utc_request, utc_script},
};

fn translate(sql: &str) -> String {
    try_translate(sql).unwrap_or_else(|e| panic!("translation failed: {e}"))
}

fn try_translate(sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(&utc_script(sql))
        .and_then(|t| t.translate(&utc_request()).map(pg2sqlite::script::Script::into_vec))
        .map(|stmts| stmts.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n"))
}

// Phase 1: single-unit arithmetic

#[test]
fn p1_apply_roundtrip_seven_days_default() {
    use diesel::Connection;
    let script = translate(
        "CREATE TABLE jobs (id INTEGER PRIMARY KEY, deadline TIMESTAMP NOT NULL DEFAULT (NOW() + INTERVAL '7 days'));\n\
         INSERT INTO jobs (id) VALUES (1);",
    );
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute(&script).expect("apply");
    let days: f64 = helpers::raw_query::query_value(
        &mut conn,
        "SELECT julianday(deadline) - julianday('now') FROM jobs WHERE id = 1",
        [],
    )
    .unwrap();
    assert!((6.9..7.1).contains(&days), "deadline ~7 days, got {days}");
}

// Phase 2: multi-unit intervals

/// A year and a month are one count of months to PostgreSQL, which clamps
/// the overflowed day once over the total. Two clamped steps land a day
/// earlier, so the merge is the behaviour and not a tidying up. The dates it
/// produces are in `test_interval_arithmetic.rs`.
#[test]
fn p2_year_and_months() {
    let out = translate("SELECT NOW() + INTERVAL '1 year 2 months' AS future;");
    assert!(out.contains("+14 months") && out.contains("floor"), "{out}");
    execute_translated("SELECT NOW() + INTERVAL '1 year 2 months' AS future;");
}

#[test]
fn p2_days_and_hours() {
    let out = translate("SELECT NOW() + INTERVAL '3 days 4 hours' AS future;");
    assert!(out.contains("+3 day") && out.contains("+4 hour"), "{out}");
    execute_translated("SELECT NOW() + INTERVAL '3 days 4 hours' AS future;");
}

#[test]
fn p2_minus_propagates_to_each_modifier() {
    let out = translate("SELECT NOW() - INTERVAL '1 day 2 hours' AS past;");
    assert!(out.contains("-1 day") && out.contains("-2 hour"), "{out}");
    execute_translated("SELECT NOW() - INTERVAL '1 day 2 hours' AS past;");
}

// Other parse shapes the helper handles

#[test]
fn leading_field_form_uses_unit_from_field() {
    let out = translate("SELECT NOW() + INTERVAL '7' DAY AS deadline;");
    assert!(out.contains("datetime(") && out.contains("+7 day"), "{out}");
    execute_translated("SELECT NOW() + INTERVAL '7' DAY AS deadline;");
}

#[test]
fn parenthesized_interval_is_unwrapped() {
    let out = translate("SELECT NOW() + (INTERVAL '5 days') AS later;");
    assert!(out.contains("datetime(") && out.contains("+5 day"), "{out}");
    execute_translated("SELECT NOW() + (INTERVAL '5 days') AS later;");
}

#[test]
fn non_literal_interval_value_stays_unsupported() {
    // `INTERVAL (col || 'days')` is a non-literal body; the helper returns
    // None and the standalone-INTERVAL error path takes over.
    let res = Pg2Sqlite::default()
        .sql(&utc_script("SELECT NOW() + INTERVAL (col) DAY FROM t;"))
        .and_then(|batch| batch.translate(&utc_request()));
    assert!(res.is_err(), "non-literal interval body should fall through, got: {res:?}");
}

// Guards (green now, must stay green)

#[test]
fn standalone_interval_stays_unsupported() {
    assert!(try_translate("SELECT INTERVAL '1 day' AS d;").is_err());
}

/// Translates `pg` and executes every emitted statement against in-memory
/// SQLite.
fn execute_translated(pg: &str) {
    helpers::execute_all(&utc_script(pg), &utc_request());
}
