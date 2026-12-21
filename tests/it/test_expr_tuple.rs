//! Tests for tuple/row value expression translation.
//!
//! Tuple expressions like `(a, b) = (1, 2)` pass through to SQLite.

use crate::helpers;

#[test]
fn test_tuple_equality_translation() {
    let sql = "
        CREATE TABLE points (
            id INTEGER PRIMARY KEY,
            x INTEGER NOT NULL,
            y INTEGER NOT NULL
        );
        SELECT * FROM points WHERE (x, y) = (10, 20);
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Should contain the tuple comparison
    assert!(
        select_stmt.contains("(x, y)") || select_stmt.contains("( x, y )"),
        "Should contain tuple (x, y), got: {select_stmt}"
    );

    helpers::apply_bare_statements(&translated);
}
