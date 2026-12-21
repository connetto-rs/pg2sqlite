//! Forward translation must map PostgreSQL numbered parameters to SQLite
//! numbered placeholders. PostgreSQL emits only `$N`; SQLite's canonical
//! numbered form is `?N`. Preserving the number keeps the bind index intact so
//! the same bind vector drives both the PostgreSQL original and the SQLite
//! translation, and so a later reverse translation round trips exactly.

use sqlparser::{dialect::SQLiteDialect, parser::Parser};

use crate::helpers;

const SCHEMA: &str = "CREATE TABLE t (a INT, b INT, c INT, d INT);";

fn forward(pg_sql: &str) -> String {
    helpers::forward_translate_against(pg_sql, SCHEMA)
}

fn reparse_sqlite(sql: &str) {
    Parser::parse_sql(&SQLiteDialect {}, sql)
        .unwrap_or_else(|e| panic!("forward output must reparse under SQLiteDialect: {e}\n{sql}"));
}

#[test]
fn bind_numbers_survive_reordering_and_repeated_references() {
    for (input, expected) in &[
        ("SELECT * FROM t WHERE a > $2 AND b = $1", "SELECT * FROM t WHERE a > ?2 AND b = ?1"),
        ("SELECT * FROM t WHERE a = $1 AND b = $1", "SELECT * FROM t WHERE a = ?1 AND b = ?1"),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            let output = forward(input);
            assert_eq!(output, *expected, "{input}");
            reparse_sqlite(&output);
        });
        if let Err(failure) = outcome {
            panic!("{input} {failure:?}");
        }
    }
}

#[test]
fn statement_without_parameters_is_unchanged() {
    let out = forward("SELECT a FROM t WHERE a > 1 ORDER BY a NULLS LAST");
    assert_eq!(out, "SELECT a FROM t WHERE a > 1 ORDER BY a NULLS LAST");
    reparse_sqlite(&out);
}
