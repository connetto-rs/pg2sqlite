//! Tests for forward function mapping gaps.
//!
//! Covers PostgreSQL functions that were previously falling through to
//! `PassThrough` and should instead be explicitly renamed or rejected.

use translate_helpers::translate_default_err as translate_err;

use crate::helpers::translate as translate_helpers;

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, val TEXT);";

#[test]
fn test_current_database_unsupported() {
    let sql = &format!("{TABLE} SELECT current_database() FROM t;");
    let err = translate_err(sql);
    assert!(err.contains("current_database"), "Error should mention current_database, got: {err}");
}
