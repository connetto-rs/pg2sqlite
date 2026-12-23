//! Reverse translation must refuse SQLite-specific database qualifiers and
//! system catalog names that have no PostgreSQL equivalent.
//!
//! Measured on PostgreSQL 17.3:
//!   SELECT * FROM main.t;       → ERROR: relation "main.t" does not exist
//!   SELECT * FROM temp.t;       → ERROR: relation "temp.t" does not exist
//!   SELECT * FROM otherdb.t;    → ERROR: relation "otherdb.t" does not exist
//!   SELECT name FROM sqlite_master WHERE type='table';
//!                               → ERROR: relation "sqlite_master" does not
//! exist
//!
//! The INSERT path already refused main./temp. (via the schema resolver) but
//! with a misleading message; SELECT/UPDATE/DELETE passed through silently.
//! This test covers both the consistent refusal and the improved messages.

use helpers::reverse_sql_err as reverse_err;

use crate::helpers;

const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);";

// ─── main. prefix
// ─────────────────────────────────────────────────────────────

#[test]
fn reverse_select_with_main_prefix_is_refused() {
    let err = reverse_err(SCHEMA, "SELECT * FROM main.t");
    assert!(err.to_lowercase().contains("main"), "error must mention 'main': {err}");
}

// ─── sqlite_master
// ────────────────────────────────────────────────────────────

#[test]
fn reverse_select_from_sqlite_master_is_refused() {
    let err = reverse_err(SCHEMA, "SELECT name FROM sqlite_master WHERE type = 'table'");
    assert!(
        err.to_lowercase().contains("sqlite_master"),
        "error must mention sqlite_master: {err}"
    );
}
