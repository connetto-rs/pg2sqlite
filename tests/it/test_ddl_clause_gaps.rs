//! Focused tests for DDL clause gap fixes to `GENERATED AS IDENTITY`,
//! `CREATE UNLOGGED TABLE` and the refusals of `LIKE`, `INHERITS` and
//! `PARTITION OF`.
//!
//! These tests assert observable contracts (exact emitted SQL or error message
//! content) rather than implementation internals.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::{
    errors::{Error, RefusalCategory, TranslationDirection},
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::{helpers, helpers::catalogs::BothCatalogs};

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

/// Translates `sql` with the given options and returns the string vec.
fn translate(sql: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(sql)?
        .translate_to_sql(&opts())
        .map(pg2sqlite::script::Script::into_vec)
}

use helpers::translate_with_default_warnings as translate_with_warnings;

/// Executes every statement in `stmts` through diesel.
///
/// # Errors
///
/// Returns the first SQLite error encountered.
fn sqlite_accepts(stmts: &[String]) -> Result<(), diesel::result::Error> {
    let mut conn = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for s in stmts {
        conn.batch_execute(s)?;
    }
    Ok(())
}

#[test]
fn temporary_definition_columns_keep_generated_values_and_checks() {
    let statements = translate(
        r#"CREATE TEMP TABLE "Docs" (
            "Id" INT PRIMARY KEY,
            quantity INT DEFAULT 2 CHECK (quantity > 0),
            total INT GENERATED ALWAYS AS ("Id" + quantity) STORED
        );"#,
    )
    .unwrap();
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    for statement in statements {
        connection.batch_execute(&statement).unwrap();
    }
    helpers::raw_query::execute(
        &mut connection,
        r#"INSERT INTO temp."Docs" ("Id") VALUES (23)"#,
        [],
    )
    .unwrap();
    let error = helpers::raw_query::execute(
        &mut connection,
        r#"INSERT INTO temp."Docs" ("Id", quantity) VALUES (41, -1)"#,
        [],
    )
    .unwrap_err();
    assert!(matches!(
        error,
        diesel::result::Error::DatabaseError(diesel::result::DatabaseErrorKind::CheckViolation, _)
    ));
    let rows = helpers::raw_query::query(
        &mut connection,
        r#"SELECT "Id", quantity, total FROM temp."Docs" ORDER BY "Id""#,
        [],
    )
    .unwrap()
    .into_iter()
    .map(|row| (row.get::<i64>(0), row.get::<i64>(1), row.get::<i64>(2)))
    .collect::<Vec<_>>();
    assert_eq!(rows, [(23, 2, 25)]);
}

/// UNLOGGED must be stripped and the table must be emitted as a normal table.
/// A LossyDrop warning must be emitted.
#[test]
fn unlogged_drops_modifier_and_warns() {
    let sql = "CREATE UNLOGGED TABLE a (id INT PRIMARY KEY);";
    let (stmts, warnings) = translate_with_warnings(sql).expect("UNLOGGED should translate");

    // The emitted SQL must not contain UNLOGGED.
    for s in &stmts {
        assert!(
            !s.to_uppercase().contains("UNLOGGED"),
            "emitted SQL must not contain UNLOGGED: {s}"
        );
    }

    // The table must be valid SQLite.
    sqlite_accepts(&stmts).expect("emitted SQL must be valid SQLite");

    // A LossyDrop warning must have been emitted for the UNLOGGED modifier.
    let has_warning = warnings.iter().any(|w| {
        matches!(w, TranslationWarning::LossyDrop { construct, .. } if *construct == "UNLOGGED")
    });
    assert!(has_warning, "expected a LossyDrop warning for UNLOGGED, got: {warnings:?}");
}

#[test]
fn like_clause_is_rejected() {
    let sql = "CREATE TABLE t (id INT); CREATE TABLE a (LIKE t);";
    assert_unrepresentable(sql);
}

/// The four foreign prefixes are refused naming the modifier, per the R13
/// rule, and so is a bare `GLOBAL` without `TEMPORARY`, which PostgreSQL
/// rejects too, measured on 16.
#[test]
fn foreign_create_table_modifiers_are_refused() {
    for (sql, modifier) in [
        ("CREATE OR REPLACE TABLE t (id INT PRIMARY KEY);", "OR REPLACE"),
        ("CREATE TRANSIENT TABLE t (id INT PRIMARY KEY);", "TRANSIENT"),
        ("CREATE VOLATILE TABLE t (id INT PRIMARY KEY);", "VOLATILE"),
        ("CREATE EXTERNAL TABLE t (id INT PRIMARY KEY);", "EXTERNAL"),
        ("CREATE GLOBAL TABLE t (id INT PRIMARY KEY);", "GLOBAL"),
    ] {
        let error = Pg2Sqlite::default()
            .sql(sql)
            .and_then(|batch| batch.translate_to_sql(&opts()))
            .expect_err(modifier)
            .to_string();
        assert!(error.contains(modifier), "the refusal must name the modifier {modifier}: {error}");
    }
}

/// `ON COMMIT DELETE ROWS` and `ON COMMIT DROP` change what a transaction
/// leaves behind, which SQLite cannot express, so both are refused.
#[test]
fn on_commit_that_changes_behaviour_is_refused() {
    for disposition in ["DELETE ROWS", "DROP"] {
        let source =
            format!("CREATE TEMPORARY TABLE t (id INT PRIMARY KEY) ON COMMIT {disposition};");
        let error = translate(&source).expect_err(disposition).to_string();
        assert!(
            error.contains("ON COMMIT"),
            "the refusal must name the clause for {disposition}: {error}"
        );
    }
}

fn assert_unrepresentable(sql: &str) {
    let Error::TranslationRefusal(refusal) = translate(sql).expect_err("translation refusal")
    else {
        panic!("expected a structured translation refusal");
    };
    assert_eq!(refusal.direction(), TranslationDirection::PostgreSqlToSqlite);
    assert_eq!(refusal.category(), RefusalCategory::UnrepresentableSemantics);
}

#[test]
fn zero_column_tables_are_refused() {
    for source in [
        "CREATE TABLE empty ();",
        "CREATE TEMP TABLE empty ();",
        r#"CREATE TABLE "Empty" ();"#,
        "CREATE TABLE empty (CHECK (1 = 1));",
    ] {
        assert_unrepresentable(source);
    }
}
