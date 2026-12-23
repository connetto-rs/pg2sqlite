//! F6: a serial column that is not the primary key had no value source.
//!
//! PostgreSQL's `SERIAL` is shorthand for `integer NOT NULL DEFAULT
//! nextval('...')`, verified by reading `information_schema.columns` back on
//! PostgreSQL 17. SQLite auto-assigns only through the `INTEGER PRIMARY KEY`
//! rowid alias, so a serial anywhere else had nothing to supply a value and
//! every row stored NULL in silence.
//!
//! The crate already refused both other spellings of the same concept,
//! `GENERATED AS IDENTITY` off the primary key and the literal `DEFAULT
//! nextval('...')`, so the shorthand is now refused with them.
//!
//! What must keep working is every shape where SQLite really does auto-assign,
//! and that includes a single-column `PRIMARY KEY (n)` written as a table
//! constraint, which is a rowid alias just as the inline spelling is. Measured
//! on SQLite 3.46.0 and on PostgreSQL 17, both answer 1 and 2 for two rows.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

mod schema {
    diesel::table! {
        s (n) {
            n -> Integer,
            tag -> Nullable<Text>,
        }
    }
}

fn translate(pg: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
}

fn refusal(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("a serial with no value source cannot be translated")
        .to_string()
}

/// Applies the translation and reads back what the auto-assigned column holds.
fn assigned(pg: &str) -> Vec<(i32, Option<String>)> {
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    for statement in translate(pg) {
        diesel::sql_query(&statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("emitted statement failed: {statement}: {error}"));
    }
    schema::s::table
        .select((schema::s::n, schema::s::tag))
        .order(schema::s::n)
        .load(&mut connection)
        .expect("load")
}

// ---------------------------------------------------------------------------
// Refused: no value source
// ---------------------------------------------------------------------------

/// The item's own trigger. Two rows stored NULL where PostgreSQL stores 1
/// and 2.
#[test]
fn a_serial_that_is_only_unique_is_refused() {
    let error = refusal("CREATE TABLE s (n BIGSERIAL UNIQUE, tag TEXT);");
    assert!(error.contains("'n'"), "the refusal must name the column: {error}");
    assert!(
        error.to_uppercase().contains("PRIMARY KEY"),
        "the refusal must say what does work: {error}"
    );
}

// ---------------------------------------------------------------------------
// Kept: SQLite really does auto-assign
// ---------------------------------------------------------------------------

/// The inline spelling is a rowid alias and keeps working.
#[test]
fn a_serial_primary_key_still_auto_assigns() {
    let rows = assigned(
        "CREATE TABLE s (n SERIAL PRIMARY KEY, tag TEXT);
         INSERT INTO s (tag) VALUES ('a'), ('b');",
    );
    assert_eq!(rows, vec![(1, Some("a".to_owned())), (2, Some("b".to_owned()))]);
}
