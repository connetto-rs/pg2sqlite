//! The PostgreSQL error a replica refuses a write with.

use diesel::{SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::postgres_error;

/// The SQLSTATE and message the replica refuses `sql` with, as `psql` prints
/// them in verbose mode.
pub fn refusal(connection: &mut SqliteConnection, sql: &str) -> String {
    let error = connection.batch_execute(sql).expect_err("the write is refused").to_string();
    let refused = postgres_error(&error).unwrap_or_else(|| panic!("no PostgreSQL error: {error}"));
    format!("{}: {}", refused.sqlstate(), refused.message())
}
