//! Coverage tests for single-branch paths in the value-fidelity patch that
//! the rest of the suite does not reach.  Each test exercises exactly one such
//! branch and asserts either the refusal message or the row value.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// PostgreSQL allows TRUNCATE triggers only FOR EACH STATEMENT, and SQLite
/// has neither, so the refusal names TRUNCATE.
#[test]
fn truncate_trigger_refused() {
    let err = BothCatalogs::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY);
             CREATE FUNCTION f1() RETURNS trigger AS $$ BEGIN RETURN NULL; END; $$ LANGUAGE plpgsql;
             CREATE FUNCTION f2() RETURNS trigger AS $$ BEGIN RETURN NULL; END; $$ LANGUAGE plpgsql;
             CREATE TRIGGER t1 BEFORE TRUNCATE ON t FOR EACH STATEMENT EXECUTE FUNCTION f1();
             CREATE TRIGGER t2 BEFORE TRUNCATE ON t FOR EACH STATEMENT EXECUTE FUNCTION f2();",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("TRUNCATE triggers must be refused");
    let msg = err.to_string();
    assert!(msg.contains("TRUNCATE"), "refusal must mention TRUNCATE, got: {msg}");
}
