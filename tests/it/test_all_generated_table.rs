//! Tables with generated columns require a plain SQLite storage column.

use crate::helpers::translate::assert_refused;

/// SQLite requires a non-generated column for either generated storage mode.
#[test]
fn all_generated_table_is_refused() {
    for storage in ["STORED", "VIRTUAL"] {
        assert_refused(
            &format!("CREATE TABLE g (b INTEGER GENERATED ALWAYS AS (1 + 1) {storage});"),
            "SQLite requires at least one non-generated column",
        );
    }
}

/// `LIKE` is refused before SQLite can interpret it as a column.
#[test]
fn all_generated_table_like_is_refused() {
    assert_refused(
        "CREATE TABLE g (a INTEGER, b INTEGER GENERATED ALWAYS AS (2) STORED);
         CREATE TABLE copied (LIKE g);",
        "LIKE",
    );
}
