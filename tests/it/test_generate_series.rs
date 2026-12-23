//! Tests that `generate_series` in a FROM clause produces an explicit
//! typed translation refusal rather than silently passing through
//! to SQLite (where it would fail at runtime with "no such table").

use helpers::translate_sql;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

#[test]
fn generate_series_in_from_produces_error() {
    let result =
        translate_sql("SELECT * FROM generate_series(1, 10)", &Pg2SqliteOptions::default());
    assert!(result.is_err(), "Expected error for generate_series, got: {result:?}");
    let err = result.unwrap_err();
    assert!(
        err.to_lowercase().contains("generate_series"),
        "Error should mention generate_series: {err}"
    );
}
