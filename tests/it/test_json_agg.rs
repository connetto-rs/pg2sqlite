//! `json_agg` over a JSON-typed column.
//!
//! Measured on PostgreSQL 16 over `(1, '{"a":1}', 'hello', 5)` and
//! `(2, '[2,3]', NULL, NULL)`: `json_agg(payload)` on a `jsonb` column is
//! `[{"a": 1}, [2, 3]]`, `json_agg(note)` on `text` is `["hello", null]`,
//! `json_agg(n)` on `int` is `[5, null]`, and any of them over zero rows is
//! NULL.
//!
//! Measured on SQLite 3.51.1: `json_group_array(payload)` over the same rows is
//! `["{\"a\":1}","[2,3]"]`, the double encoding this covers, while
//! `json_group_array(json(payload))` is `[{"a":1},[2,3]]`.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, payload JSONB, note TEXT, n INT);
     INSERT INTO t VALUES (1, '{\"a\":1}', 'hello', 5), (2, '[2,3]', NULL, NULL);";

fn probe(expression: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!("{TABLE} SELECT {expression} FROM t;"),
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

/// PostgreSQL answers NULL for an aggregate over no rows, SQLite's
/// `json_group_array` answers `[]`. An aggregate over one or more rows always
/// has an element, so an empty array can only mean zero rows.
#[test]
fn aggregating_no_rows_is_null() {
    let rows = run_translated_with(
        &format!("{TABLE} SELECT json_agg(payload) FROM t WHERE id < 0;"),
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    );
    assert_eq!(rows, vec![None]);
}

/// A qualified reference resolves to the same column.
#[test]
fn a_qualified_json_column_nests_too() {
    assert_eq!(probe("json_agg(t.payload)"), vec![Some(r#"[{"a":1},[2,3]]"#.to_string())]);
}

/// The document predicate is shared with `to_json` (R89), so an array column
/// under the JSON representation nests as an array of arrays rather than an
/// array of strings.
#[test]
fn aggregating_an_array_column_nests_the_arrays() {
    use pg2sqlite::prelude::ArrayRepresentation;

    let rows = run_translated_with(
        "CREATE TABLE arr (id INT PRIMARY KEY, tags INT[]);
         INSERT INTO arr (id, tags) VALUES (1, ARRAY[1, 2]);
         SELECT json_agg(tags) FROM arr;",
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
            .with_array_representation(ArrayRepresentation::Json),
    );
    assert_eq!(rows, vec![Some("[[1,2]]".to_string())]);
}
