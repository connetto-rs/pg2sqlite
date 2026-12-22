//! `FROM t AS x (a, b)` renames a table's columns in PostgreSQL, and SQLite
//! accepts no column list on a table alias, so the list used to reach SQLite
//! verbatim and fail as `near "(": syntax error` (R105). The rewrite projects
//! the declared columns under their new names inside a derived table,
//! `(SELECT id AS a, s AS b FROM t) AS x`, the same shape the UNNEST lowering
//! already uses for the same reason.
//!
//! A subquery or `VALUES` list renamed the same way, `(VALUES (1)) AS v (a)`,
//! renames its outputs by position through a CTE column list inside the
//! derived table, since the names SQLite gives the translated outputs need not
//! be PostgreSQL's.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

const FIXTURE: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT);
     INSERT INTO t VALUES (1, 'one');";

/// Translates `query` against the fixture, applies everything but the probe,
/// and returns the column names the prepared probe exposes.
fn probe_column_names(query: &str) -> Vec<String> {
    let mut statements = BothCatalogs::default()
        .sql(&format!("{FIXTURE} {query};"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let probe = statements.pop().expect("the script should emit at least one statement");

    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted setup failed: {error}\n{statement}"));
    }
    let row = crate::helpers::raw_query::query_row(&mut connection, &probe, [])
        .unwrap_or_else(|error| panic!("emitted probe failed: {error}\n{probe}"));
    row.column_names().map(str::to_string).collect()
}

fn refuse(query: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{FIXTURE} {query};"))
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("this alias list has no faithful translation")
        .to_string()
}

/// PostgreSQL refuses a list longer than the table's column count, so the
/// translation refuses it too rather than inventing columns.
#[test]
fn a_longer_alias_list_is_refused() {
    let error = refuse("SELECT * FROM t AS x (a, b, c)");
    assert!(
        error.contains('3') && error.contains('2'),
        "the refusal must carry both counts, got: {error}"
    );
}

/// A data type in the list belongs to a function returning `record`, and
/// PostgreSQL refuses it on a table.
#[test]
fn a_data_type_in_the_alias_list_is_refused() {
    crate::helpers::translate::assert_refused_parserdb(
        &format!("{FIXTURE} SELECT * FROM t AS x (a INT);"),
        "data type",
    );
}

/// A shorter list renames the leading outputs and the rest keep the names
/// PostgreSQL gives them, `column2` for a `VALUES` list.
#[test]
fn a_shorter_alias_list_keeps_the_trailing_output_names() {
    assert_eq!(
        probe_column_names("SELECT * FROM (VALUES (1, 'one')) AS v (a)"),
        vec!["a", "column2"]
    );
    assert_eq!(probe_column_names("SELECT * FROM (SELECT id, s FROM t) AS x (a)"), vec!["a", "s"]);
}

/// An output past the list keeps PostgreSQL's name for it, so one whose name
/// is not modeled cannot be kept.
#[test]
fn an_unmodeled_trailing_output_name_is_refused() {
    crate::helpers::translate::assert_refused(
        &format!("{FIXTURE} SELECT * FROM (SELECT 1, s IS NORMALIZED FROM t) AS x (a);"),
        "output 2",
    );
}
