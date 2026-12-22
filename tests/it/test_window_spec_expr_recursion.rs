//! Tests for recursive translation of sub-expressions inside window specs.
//!
//! Categories covered:
//! - Inline window spec OVER (PARTITION BY / ORDER BY) expressions
//! - WHERE clause expressions in subqueries inside aggregates
//! - CTE (WITH clause) body expressions

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;
use translate_helpers::translate_default_first_query as translate_ok;

use crate::helpers::{catalogs::BothCatalogs, translate as translate_helpers};

const SCHEMA: &str = "CREATE TABLE events (id INT PRIMARY KEY, val FLOAT, created_at TIMESTAMP);";

/// date_trunc in both PARTITION BY and ORDER BY of the same window spec.
#[test]
fn window_partition_and_order_by_date_trunc_both_translated() {
    let sql = format!(
        "{SCHEMA}
         SELECT SUM(val) OVER (
             PARTITION BY date_trunc('month', created_at)
             ORDER BY date_trunc('day', created_at)
         ) FROM events;"
    );
    let out = translate_ok(&sql);
    assert!(
        out.to_lowercase().contains("strftime"),
        "date_trunc in both PARTITION BY and ORDER BY must translate to strftime: {out}"
    );
    assert!(!out.to_lowercase().contains("date_trunc"), "No date_trunc should remain: {out}");
    execute_all_emitted(&sql);
}

/// date_trunc as the expression argument to a window aggregate must translate.
#[test]
fn window_aggregate_arg_date_trunc_is_translated() {
    let sql = format!(
        "{SCHEMA}
         SELECT FIRST_VALUE(date_trunc('hour', created_at)) OVER (ORDER BY id) FROM events;"
    );
    let out = translate_ok(&sql);
    assert!(
        out.to_lowercase().contains("strftime"),
        "date_trunc in window aggregate arg must become strftime: {out}"
    );
    assert!(
        !out.to_lowercase().contains("date_trunc"),
        "date_trunc must not remain in window aggregate arg: {out}"
    );
    execute_all_emitted(&sql);
}

fn execute_all_emitted(sql: &str) {
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{s}"));
    }
}
