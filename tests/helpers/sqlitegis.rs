//! Registers SQLiteGIS spatial functions on one diesel `SqliteConnection`.
//!
//! Only compiled when the `sqlitegis` cargo feature is enabled.

use diesel::{Connection, sqlite::SqliteConnection};

/// Registers every SQLiteGIS function on `connection` alone.
///
/// # Panics
///
/// Panics when SQLite refuses a registration.
pub fn load_sqlitegis(connection: &mut SqliteConnection) {
    // SAFETY: `db` is the open handle diesel owns for the whole closure and no
    // diesel statement runs on it meanwhile. `register_functions` only calls
    // `sqlite3_create_function_v2` on it, which takes no ownership of `db`.
    let code =
        unsafe { connection.with_raw_connection(|db| sqlitegis::sqlite::register_functions(db)) };
    assert_eq!(code, libsqlite3_sys::SQLITE_OK, "SQLiteGIS registration failed with code {code}");
}

/// Returns a fresh in-memory `SqliteConnection` with SQLiteGIS's spatial
/// functions registered and nothing else.
#[must_use]
pub fn sqlitegis_connection() -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").expect("open :memory: SQLite");
    load_sqlitegis(&mut connection);
    connection
}
