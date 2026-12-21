//! Tests for ordered-set and statistical aggregate functions.
//!
//! Covers:
//! - WITHIN GROUP ordered-set aggregates (percentile_cont, percentile_disc,
//!   mode)
//! - regr_* regression aggregate functions
//! - xmlagg, range_agg, multirange_agg
//! - string_agg with nested expressions and ORDER BY clause
//! - COUNT/SUM DISTINCT passthrough

use translate_helpers::translate_default_err as translate_err;

use crate::helpers::translate as translate_helpers;

const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, val FLOAT, label TEXT, flag BOOLEAN);";
/// percentile_cont uses WITHIN GROUP syntax unsupported by SQLite.
#[test]
fn percentile_cont_within_group_causes_error() {
    let err = translate_err(&format!(
        "{SCHEMA} SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY val) FROM t;"
    ));
    assert!(
        err.to_lowercase().contains("percentile"),
        "Error should mention percentile_cont: {err}"
    );
}
