//! `DEFAULT` inside a `VALUES` row must be replaced by the column's declared
//! default, because SQLite accepts the keyword only in `INSERT INTO t DEFAULT
//! VALUES`.
//!
//! Verified on SQLite 3.51.1: `INSERT INTO t (id, s) VALUES (1, DEFAULT)` is
//! `near "DEFAULT": syntax error`. The clause used to be cloned through, so any
//! insert mixing a default with a real value failed to execute.
//!
//! The substitution has to know the column, which means resolving the target
//! table and matching each `DEFAULT` to its position in the column list, the
//! same walk the vector and UUID literal wrappers in `insert.rs` already do.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{
    self,
    deployment::{utc_request, utc_script},
};

mod schema {
    diesel::table! {
        t (id) {
            id -> Integer,
            s -> Nullable<Text>,
        }
    }

    diesel::table! {
        stamped (id) {
            id -> Integer,
            created -> Nullable<Text>,
        }
    }
}

fn translate(pg: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    Pg2Sqlite::default()
        .sql(pg)?
        .translate_to_sql(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec)
}

fn translate_err(pg: &str) -> String {
    translate(pg).expect_err("expected a translation error").to_string()
}

#[test]
fn defaults_preserve_expressions_generated_keys_and_nullable_columns() {
    enum Expected {
        Rows(&'static [(i32, Option<&'static str>)]),
        Timestamp,
        Null,
    }
    for (name, input, expected) in &[
        (
            "declared",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT DEFAULT 'declared');
         INSERT INTO t (id, s) VALUES (1, DEFAULT), (2, 'given');",
            Expected::Rows(&[(1, Some("declared")), (2, Some("given"))]),
        ),
        (
            "function",
            "CREATE TABLE stamped (id INTEGER PRIMARY KEY, created TIMESTAMP DEFAULT now());
         INSERT INTO stamped (id, created) VALUES (1, DEFAULT);",
            Expected::Timestamp,
        ),
        (
            "generated key",
            "CREATE TABLE t (id SERIAL PRIMARY KEY, s TEXT);
         INSERT INTO t (id, s) VALUES (DEFAULT, 'first'), (DEFAULT, 'second');",
            Expected::Rows(&[(1, Some("first")), (2, Some("second"))]),
        ),
        (
            "nullable",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT);
         INSERT INTO t (id, s) VALUES (1, DEFAULT);",
            Expected::Null,
        ),
    ] {
        let mut connection = if matches!(expected, Expected::Timestamp) {
            helpers::apply_with_options(&utc_script(input), &utc_request())
        } else {
            helpers::apply_default(input)
        }
        .unwrap_or_else(|error| panic!("{name} {error}"));
        match expected {
            Expected::Rows(expected) => {
                let query = schema::t::table.select((schema::t::id, schema::t::s)).into_boxed();
                let query =
                    if *name == "generated key" { query.order(schema::t::id) } else { query };
                let rows: Vec<(i32, Option<String>)> =
                    query.load(&mut connection).unwrap_or_else(|error| panic!("{name} {error}"));
                let expected: Vec<_> = expected
                    .iter()
                    .map(|(identity, value)| (*identity, value.map(str::to_owned)))
                    .collect();
                assert_eq!(rows, expected, "{name}");
            }
            Expected::Timestamp => {
                let created: Option<String> = schema::stamped::table
                    .select(schema::stamped::created)
                    .first(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                let created = created.unwrap_or_else(|| panic!("{name} missing timestamp"));
                assert!(created.starts_with("20") && created.len() >= 19, "{name} {created}");
            }
            Expected::Null => {
                let value: Option<String> = schema::t::table
                    .select(schema::t::s)
                    .first(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(value, None, "{name}");
            }
        }
    }
}

/// A NOT NULL column with no declared default has nothing to substitute, and
/// the insert could only ever fail, so it is reported at translation time.
#[test]
fn a_not_null_column_without_a_default_is_rejected() {
    let error = translate_err(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT NOT NULL);
         INSERT INTO t (id, s) VALUES (1, DEFAULT);",
    );

    assert!(error.contains('s'), "expected the error to name the column, got {error}");
}

/// One text line read back through a raw query, for the tables below that no
/// diesel schema declares.
#[derive(QueryableByName)]
struct Line {
    #[diesel(sql_type = diesel::sql_types::Text)]
    line: String,
}

fn read_line(conn: &mut SqliteConnection, sql: &str) -> String {
    diesel::sql_query(sql).get_result::<Line>(conn).expect("read").line
}

/// The tuple spelling substitutes per position, measured on PostgreSQL 16:
/// `SET (c, d) = (DEFAULT, 40)` stores the declared 9 beside the given 40.
#[test]
fn a_tuple_update_substitutes_each_default() {
    let mut conn = helpers::apply_default(
        "CREATE TABLE u (id INTEGER PRIMARY KEY, c INTEGER DEFAULT 9, d INTEGER DEFAULT 4);
         INSERT INTO u (id, c, d) VALUES (1, 7, 8);
         UPDATE u SET (c, d) = (DEFAULT, 40) WHERE id = 1;",
    )
    .expect("apply");
    assert_eq!(read_line(&mut conn, "SELECT c || '|' || d AS line FROM u"), "9|40");
}
