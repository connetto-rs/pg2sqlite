//! `CaseFoldFunctions::register` on a diesel `SqliteConnection`.

use diesel::{dsl::sql, prelude::*, sql_types::Text, sqlite::SqliteConnection};
use pg2sqlite_runtime::CaseFoldFunctions;

/// A replica naming SQLite's own `lower` and `upper`, as one of a server whose
/// `LC_CTYPE` is `C` does, keeps their ASCII fold.
#[test]
fn naming_sqlite_builtins_keeps_their_ascii_fold() {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    CaseFoldFunctions::new("LOWER", "upper").register(&mut connection).expect("register");
    let folded: String = diesel::select(sql::<Text>("lower('ÄB') || upper('äb')"))
        .get_result(&mut connection)
        .expect("fold");
    assert_eq!(folded, "ÄbäB");
}
