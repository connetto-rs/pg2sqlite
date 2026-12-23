//! `quote_literal` and `quote_nullable`, which differ only on NULL.
//!
//! Measured on PostgreSQL 16:
//!
//! | argument | `quote_literal` | `quote_nullable` |
//! |---|---|---|
//! | `NULL` | NULL | the four characters `NULL` |
//! | `a'b` | `'a''b'` | `'a''b'` |
//! | `42` | `'42'` | `'42'` |
//!
//! Measured on SQLite 3.51.1: `quote(NULL)` is the text `NULL`, which is the
//! `quote_nullable` answer, and `quote(42)` is a bare `42`, which is neither,
//! since PostgreSQL casts to text before quoting.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT);
     INSERT INTO t VALUES (1, 'a''b', 42), (2, NULL, NULL);";

fn evaluate(expression: &str, id: u8) -> Option<String> {
    run_translated_with(
        &format!("{TABLE} SELECT {expression} FROM t WHERE id = {id};"),
        &Pg2SqliteOptions::default(),
    )
    .into_iter()
    .next()
    .expect("one row")
}

#[test]
fn quoting_preserves_text_and_distinguishes_null_handling() {
    for &(expression, identifier, expected) in &[
        ("quote_literal(s)", 2, None),
        ("quote_nullable(s)", 2, Some("NULL")),
        ("quote_literal(s)", 1, Some("'a''b'")),
        ("quote_nullable(s)", 1, Some("'a''b'")),
        ("quote_literal(n)", 1, Some("'42'")),
        ("quote_nullable(n)", 1, Some("'42'")),
    ] {
        std::panic::catch_unwind(|| {
            assert_eq!(
                evaluate(expression, identifier).as_deref(),
                expected,
                "{expression} row {identifier}"
            );
        })
        .unwrap_or_else(|_| panic!("{expression} row {identifier}"));
    }
}
