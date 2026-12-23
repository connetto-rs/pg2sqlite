//! Tests for boolean check expression translation (IS TRUE, IS FALSE, etc.)
//!
//! These expressions pass through directly as SQLite supports them.

use diesel::{connection::SimpleConnection, prelude::*};

use crate::helpers;

#[test]
fn test_is_true_translation() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE flags (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            active BOOLEAN
        );
        SELECT * FROM flags WHERE active IS TRUE;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    assert!(
        select_stmt.to_uppercase().contains("IS TRUE"),
        "Should contain IS TRUE, got: {select_stmt}"
    );

    // Execute all translated statements to verify the output is valid SQLite.
    {
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:")?;
        for stmt in &translated {
            conn.batch_execute(&format!("{stmt};"))?;
        }
    }
    Ok(())
}
