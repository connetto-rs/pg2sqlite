//! The error a registration SQLite refuses reports.

use diesel::{Connection, sqlite::SqliteConnection};
use pg2sqlite_diesel::Register;
use pg2sqlite_runtime::JsonbFunctions;

/// Invalid function names propagate registration errors to the caller.
#[test]
fn registration_reports_a_function_name_sqlite_refuses() {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    let error = JsonbFunctions::new("invalid\0name", "unused_text", "unused_collation")
        .register(&mut connection)
        .expect_err("SQLite function names cannot contain NUL");
    assert!(error.to_string().contains("nul byte"), "{error}");
}
