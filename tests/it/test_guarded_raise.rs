//! A `RAISE EXCEPTION` guarded by an `IF` inside a trigger body.
//!
//! The IF becomes a condition appended to each statement's WHERE clause, but a
//! `RAISE` is rewritten to `SELECT RAISE(ABORT, ...)`, which has no WHERE to
//! append to. The injection returned an error for that shape and the error was
//! discarded, so the RAISE ran for every row and the trigger aborted
//! unconditionally.
//!
//! The RLS triggers already emit the right idiom, `SELECT RAISE(ABORT, ...)
//! WHERE NOT (...)`, so the guard has a place to go.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{
    errors::{Error, RefusalCategory, TranslationDirection},
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};

const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, val INT);
     CREATE FUNCTION reject_negative() RETURNS trigger AS $$
     BEGIN
         IF NEW.val < 0 THEN
             RAISE EXCEPTION 'val must not be negative';
         END IF;
         RETURN NEW;
     END;
     $$ LANGUAGE plpgsql;
     CREATE TRIGGER guard BEFORE INSERT ON t FOR EACH ROW
         EXECUTE FUNCTION reject_negative();";

fn applied() -> SqliteConnection {
    let statements = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted setup failed: {error}\n{statement}"));
    }
    connection
}

#[test]
fn a_row_the_guard_permits_is_inserted() {
    let mut connection = applied();
    crate::helpers::raw_query::execute(&mut connection, "INSERT INTO t VALUES (1, 5)", [])
        .expect("a positive value is allowed");
    let stored: i64 = crate::helpers::raw_query::query_value(
        &mut connection,
        "SELECT val FROM t WHERE id = 1",
        [],
    )
    .expect("row");
    assert_eq!(stored, 5);
}

#[test]
fn a_row_the_guard_rejects_aborts() {
    let mut connection = applied();
    let error =
        crate::helpers::raw_query::execute(&mut connection, "INSERT INTO t VALUES (2, -1)", [])
            .expect_err("a negative value must abort");
    assert!(
        error.to_string().contains("val must not be negative"),
        "the abort must carry the message, got: {error}"
    );
    let remaining: i64 =
        crate::helpers::raw_query::query_value(&mut connection, "SELECT count(*) FROM t", [])
            .expect("count");
    assert_eq!(remaining, 0, "the rejected row must not be stored");
}

/// PostgreSQL refuses a RAISE whose `%` placeholders and arguments differ in
/// number when the function is created, so the source is not valid PL/pgSQL.
#[test]
fn a_raise_with_more_placeholders_than_arguments_is_refused() {
    let schema =
        SCHEMA.replace("'val must not be negative'", "'val % must not be below %', NEW.val");
    let error = Pg2Sqlite::default()
        .sql(&schema)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("PostgreSQL refuses too few RAISE parameters");
    let Error::TranslationRefusal(refusal) = error else {
        panic!("expected a translation refusal, got: {error:?}");
    };
    assert_eq!(refusal.direction(), TranslationDirection::PostgreSqlToSqlite);
    assert_eq!(refusal.category(), RefusalCategory::UnsupportedSourceSyntax);
    assert!(
        refusal.detail().contains("'val % must not be below %'"),
        "the refusal must name the format: {}",
        refusal.detail()
    );
}
