//! `greatest` and `least` ignore NULL arguments in PostgreSQL, where SQLite's
//! scalar `max` and `min` return NULL as soon as one argument is NULL.
//!
//! Measured on PostgreSQL 16: `greatest(1, NULL, 3)` is 3, `least(1, NULL, 3)`
//! is 1, `least('a', NULL)` is `a`, and both are NULL only when every argument
//! is. Measured on SQLite 3.51.1: `max(1, NULL, 3)` is NULL.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

/// Rows chosen so that the NULL sits in a different position each time, since a
/// rewrite that only skips a trailing or leading NULL would pass otherwise.
const TABLE: &str = "CREATE TABLE t (k INT PRIMARY KEY, a INT, b INT, c INT);
     INSERT INTO t VALUES (1, 2, NULL, 7), (2, NULL, NULL, NULL), (3, 5, 3, NULL);";

fn probe(expression: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!("{TABLE} SELECT {expression} FROM t ORDER BY k;"),
        &Pg2SqliteOptions::default(),
    )
}

#[test]
fn extrema_ignore_nulls_and_preserve_scalar_cardinality() {
    for (expression, expected) in &[
        ("greatest(a, b, c)", [Some("7"), None, Some("5")]),
        ("least(a, b, c)", [Some("2"), None, Some("3")]),
        ("greatest(a)", [Some("2"), None, Some("5")]),
    ] {
        let expected: Vec<Option<String>> =
            expected.iter().map(|value| value.map(str::to_owned)).collect();
        assert_eq!(probe(expression), expected, "{expression}");
    }
}

/// A CHECK constraint accepts no subquery, so the rewrite has to stay an
/// ordinary expression. This fails to translate, rather than returning a wrong
/// answer, if that ever stops holding.
#[test]
fn greatest_is_usable_where_a_subquery_is_not() {
    let rows = run_translated_with(
        "CREATE TABLE c (a INT, b INT, CHECK (greatest(a, b) > 0));
         INSERT INTO c VALUES (5, NULL);
         SELECT a FROM c;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("5".to_string())]);
}
