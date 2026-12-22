//! PostgreSQL's wire protocol sends query text as a NUL-terminated string,
//! so a NUL byte inside it can never reach the server intact; `sqlparser`
//! has no such limit, so a round trip through `Pg2Sqlite::sql` emitted a
//! NUL into the SQLite text that then truncated mid-statement at execution.

use crate::helpers::catalogs::BothCatalogs;

#[test]
fn a_nul_byte_inside_a_string_literal_is_refused() {
    let sql = "SELECT 2, '[0.4, 0.\x005, 0.6]';";
    let result = BothCatalogs::default().sql(sql);
    assert!(result.is_err(), "expected a NUL byte in the source to be refused");
}
