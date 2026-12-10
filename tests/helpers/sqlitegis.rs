//! Registers SQLiteGIS spatial functions on every diesel `SqliteConnection`
//! the process opens, through diesel's `register_auto_extension`.
//!
//! Only compiled when the `sqlitegis` cargo feature is enabled.

use diesel::{
    Connection, QueryResult,
    sqlite::{BorrowedSqliteConnection, SqliteConnection, register_auto_extension},
};

/// Registers every SQLiteGIS function on a connection SQLite is opening.
fn sqlitegis_extension(connection: &mut BorrowedSqliteConnection) -> QueryResult<()> {
    // SAFETY: nothing here moves or replaces the borrowed connection. `db` is
    // the handle SQLite is opening, and no diesel statement runs on it
    // meanwhile. `register_functions` only calls `sqlite3_create_function_v2`
    // on it, which takes no ownership of `db`.
    let code = unsafe {
        connection.inner_mut().with_raw_connection(|db| sqlitegis::sqlite::register_functions(db))
    };
    if code == libsqlite3_sys::SQLITE_OK {
        return Ok(());
    }
    Err(diesel::result::Error::DatabaseError(
        diesel::result::DatabaseErrorKind::Unknown,
        Box::new(format!("SQLiteGIS registration failed with code {code}")),
    ))
}

/// Registers SQLiteGIS as an auto-extension, so every connection the process
/// opens afterwards carries its spatial functions.
///
/// # Panics
///
/// Panics when SQLite refuses the registration.
pub fn register_sqlitegis() {
    register_auto_extension(sqlitegis_extension).expect("register SQLiteGIS");
}

/// Returns a fresh in-memory `SqliteConnection` with SQLiteGIS registered.
#[must_use]
pub fn sqlitegis_connection() -> SqliteConnection {
    register_sqlitegis();
    SqliteConnection::establish(":memory:").expect("open :memory: SQLite")
}
