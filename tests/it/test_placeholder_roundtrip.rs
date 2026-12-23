//! Placeholder translation must round trip between the dialects without losing
//! the bind index. The number a placeholder carries is what a bind vector keys
//! on, so translating SQLite to PostgreSQL and back (or the reverse) must
//! recover the same indices. The canonical numbered forms `?N` and `$N` map to
//! each other byte for byte; a bare `?` canonicalizes to `?N` on its first loop
//! (the index SQLite itself would assign it) and then stays fixed.

use crate::helpers;
const SCHEMA: &str = "CREATE TABLE t (a INT, b INT, c INT, d INT);";

/// SQLite SQL text to PostgreSQL SQL text.
fn reverse(sqlite_sql: &str) -> String {
    helpers::reverse_translate_against(sqlite_sql, SCHEMA)
}

/// PostgreSQL SQL text to SQLite SQL text.
fn forward(pg_sql: &str) -> String {
    helpers::forward_translate_against(pg_sql, SCHEMA)
}

#[test]
fn mixed_assignment_rule_is_stable_after_first_loop() {
    // The SQLite bare-`?` rule assigns 1, 5, 6. After one loop the SQL is fully
    // explicit and every later loop preserves those exact indices.
    let original = "SELECT * FROM t WHERE a = ? AND b = ?5 AND c = ?";
    let postgres_1 = reverse(original);
    assert_eq!(postgres_1, "SELECT * FROM t WHERE a = $1 AND b = $5 AND c = $6");

    let sqlite_1 = forward(&postgres_1);
    assert_eq!(sqlite_1, "SELECT * FROM t WHERE a = ?1 AND b = ?5 AND c = ?6");

    // Re-entering reverse recovers the identical PostgreSQL parameters.
    assert_eq!(reverse(&sqlite_1), postgres_1);
}
