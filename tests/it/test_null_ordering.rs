//! Where NULLs sort in an `ORDER BY`.
//!
//! The two databases default oppositely: PostgreSQL is ASC NULLS LAST and DESC
//! NULLS FIRST, SQLite is ASC NULLS FIRST and DESC NULLS LAST. Stripping the
//! clause therefore does not preserve the order, it inverts it.
//!
//! Measured on PostgreSQL 16 over `(1,'b',NULL)`, `(2,NULL,'x')`,
//! `(3,'a','y')`:
//!
//! | ordering | ids |
//! |---|---|
//! | `ORDER BY s` | 3, 1, 2 |
//! | `ORDER BY s DESC` | 2, 1, 3 |
//! | `ORDER BY s ASC NULLS FIRST` | 2, 3, 1 |
//! | `ORDER BY s DESC NULLS LAST` | 1, 3, 2 |
//! | `ORDER BY s LIMIT 1` | 3 |
//! | `ORDER BY t, s` | 2, 3, 1 |

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, u TEXT);
     INSERT INTO t VALUES (1, 'b', NULL), (2, NULL, 'x'), (3, 'a', 'y');";

/// The ids in the order the emitted query returns them.
fn order(ordering: &str) -> Option<String> {
    run_translated_with(
        &format!("{TABLE} SELECT group_concat(id) FROM (SELECT id FROM t ORDER BY {ordering});"),
        &Pg2SqliteOptions::default(),
    )
    .into_iter()
    .next()
    .expect("one row")
}

#[test]
fn ordering_uses_postgresql_null_defaults_and_explicit_overrides() {
    for (ordering, expected) in [
        ("s", "3,1,2"),
        ("s ASC", "3,1,2"),
        ("s DESC", "2,1,3"),
        ("s ASC NULLS FIRST", "2,3,1"),
        ("s DESC NULLS LAST", "1,3,2"),
    ] {
        assert_eq!(order(ordering), Some(expected.to_string()), "{ordering}");
    }
}
