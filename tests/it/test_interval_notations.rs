//! R2-18: Interval notation refusals and unimplemented shapes.
//!
//! Verified on postgres:18-alpine:
//!   TIMESTAMP '2024-01-01 00:00:00' + 3 * INTERVAL '1 day'   -> 2024-01-04
//!   TIMESTAMP '2024-01-01 00:00:00' + INTERVAL '1 day' * 3   -> 2024-01-04
//!   INTERVAL '1 day' + TIMESTAMP '2024-01-01 00:00:00'        -> 2024-01-04
//!
//! Refusal contract: `ts + $1 * INTERVAL '1 day'` must say the scalar cannot be
//! folded at translation time.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

fn tr_err(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("must fail")
        .to_string()
}

/// `ts + $1 * INTERVAL '1 day'` cannot be folded at translation time because
/// the scalar is a runtime parameter. The refusal must say so, not blame
/// INTERVAL.
#[test]
fn runtime_scalar_interval_refusal_names_folding_limit() {
    let err = tr_err("SELECT TIMESTAMP '2024-01-01 00:00:00' + $1 * INTERVAL '1 day' AS r");
    assert!(
        err.to_lowercase().contains("fold")
            || err.to_lowercase().contains("translation time")
            || err.to_lowercase().contains("runtime"),
        "refusal must say the scalar cannot be folded at translation time, got: {err}"
    );
}
