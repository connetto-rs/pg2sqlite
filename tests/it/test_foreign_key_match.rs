//! F5: `FOREIGN KEY ... MATCH FULL` was emitted verbatim and never enforced.
//!
//! PostgreSQL's MATCH FULL says a composite foreign key is either wholly NULL,
//! in which case the row is exempt, or wholly non-NULL, in which case it must
//! match. Mixing the two is an error. SQLite parses the MATCH clause and then
//! always behaves as MATCH SIMPLE, where a single NULL anywhere exempts the
//! row, so the mixed row was accepted in silence.
//!
//! A composite MATCH FULL is exactly emulable: keep the foreign key, which
//! already gives the wholly-NULL and wholly-non-NULL cases, and add a table
//! CHECK that refuses the mixture. A single-column MATCH FULL needs nothing,
//! since with one column the two readings coincide.
//!
//! Every expectation was read off PostgreSQL 17 before the fix. The emitted
//! statements are executed as text because that text is the artifact under
//! test; reads go through the typed diesel DSL.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::{helpers, helpers::catalogs::BothCatalogs};

mod schema {
    diesel::table! {
        child (rowid) {
            rowid -> Integer,
            x -> Nullable<Integer>,
            y -> Nullable<Integer>,
        }
    }
}

const PARENT: &str = "CREATE TABLE parent (a INT, b INT, PRIMARY KEY (a, b));
     INSERT INTO parent (a, b) VALUES (1, 1);";

/// The composite foreign key under test, spelled with the given MATCH clause.
fn composite(match_clause: &str) -> String {
    format!(
        "{PARENT}
         CREATE TABLE child (x INT, y INT, FOREIGN KEY (x, y) REFERENCES parent (a, b) {match_clause});"
    )
}

fn translate(pg: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
}

fn translate_parserdb(pg: &str) -> Vec<String> {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
}

fn translate_err(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("this shape has no SQLite form")
        .to_string()
}

/// The first execution failure, for the rows PostgreSQL refuses.
fn apply_err(pg: &str) -> diesel::result::Error {
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    diesel::sql_query("PRAGMA foreign_keys = ON").execute(&mut connection).expect("pragma");
    for statement in translate_parserdb(pg) {
        if let Err(error) = diesel::sql_query(&statement).execute(&mut connection) {
            return error;
        }
    }
    panic!("every emitted statement succeeded, expected one to fail");
}

fn stored(connection: &mut SqliteConnection) -> Vec<(Option<i32>, Option<i32>)> {
    schema::child::table
        .select((schema::child::x, schema::child::y))
        .order(schema::child::rowid)
        .load(connection)
        .expect("load")
}

// ---------------------------------------------------------------------------
// Composite MATCH FULL
// ---------------------------------------------------------------------------

#[test]
fn match_full_accepts_null_or_matching_keys_and_refuses_other_keys() {
    for (name, values, expected) in &[
        ("mixed null", "NULL, 1", Err("CHECK constraint failed")),
        ("all null", "NULL, NULL", Ok(vec![(None, None)])),
        ("matching", "1, 1", Ok(vec![(Some(1), Some(1))])),
        ("nonmatching", "2, 2", Err("FOREIGN KEY constraint failed")),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            let input =
                format!("{} INSERT INTO child(x, y) VALUES ({values});", composite("MATCH FULL"));
            match expected {
                Ok(expected) => {
                    let mut connection = helpers::apply_translated_ddl_parserdb(
                        &input,
                        &Pg2SqliteOptions::default(),
                    );
                    assert_eq!(&stored(&mut connection), expected, "{name}");
                }
                Err(expected) => {
                    let error = apply_err(&input);
                    assert!(error.to_string().contains(expected), "{name} {error}");
                }
            }
        });
        if let Err(failure) = outcome {
            panic!("{name} {failure:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// The shapes that need no guard
// ---------------------------------------------------------------------------

/// MATCH SIMPLE is what SQLite already does, so a mixed NULL row stays
/// allowed and no guard appears.
#[test]
fn match_simple_still_exempts_a_mixed_null_row() {
    let emitted = translate(&composite("MATCH SIMPLE")).join("\n");
    assert!(!emitted.contains("match_full"), "MATCH SIMPLE needs no guard: {emitted}");

    let mut connection = helpers::apply_translated_ddl(
        &format!(
            "{}
         INSERT INTO child (x, y) VALUES (NULL, 1);",
            composite("MATCH SIMPLE")
        ),
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(stored(&mut connection), vec![(None, Some(1))]);
}

// ---------------------------------------------------------------------------
// MATCH PARTIAL
// ---------------------------------------------------------------------------

/// PostgreSQL refuses MATCH PARTIAL itself, with `MATCH PARTIAL not yet
/// implemented`, so no valid PostgreSQL input carries it and emitting a clause
/// SQLite ignores would claim an enforcement nobody has implemented.
#[test]
fn match_partial_is_refused() {
    let error = translate_err(&composite("MATCH PARTIAL"));
    assert!(error.contains("PARTIAL"), "the refusal must name the clause: {error}");
}
