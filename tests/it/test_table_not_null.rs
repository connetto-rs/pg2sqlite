//! Table-level `NOT NULL`, a PostgreSQL 18 spelling, and what the translator
//! does with it.
//!
//! The clause is the column's own not-null requirement, which SQLite carries
//! on the column, so the emitted column keeps one NOT NULL named `CONSTRAINT
//! nn NOT NULL` when a name is written. The spellings PostgreSQL refuses are
//! refused by the translation schema, and the ALTER TABLE spellings are
//! refused like `ALTER COLUMN ... SET NOT NULL`, which SQLite cannot apply
//! to an existing table. The live-replica parity of the admitted spellings
//! is driven in the gauntlet at
//! `tests/it/gauntlet/parity_table_not_null.rs`.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

fn translate(sql: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(sql)?
        .translate_to_sql(&opts())
        .map(pg2sqlite::script::Script::into_vec)
}

use helpers::translate_with_default_warnings as translate_with_warnings;

/// The emitted CREATE TABLE of a single-statement source.
fn create(stmts: &[String]) -> &str {
    stmts
        .iter()
        .find(|stmt| stmt.starts_with("CREATE TABLE"))
        .expect("the source creates one table")
}

/// A column already NOT NULL keeps one NOT NULL, and the table-level name
/// renames it when it is written.
#[test]
fn a_column_already_not_null_keeps_one() {
    let stmts = translate("CREATE TABLE t (a TEXT NOT NULL, NOT NULL a);")
        .expect("a restated requirement must translate");
    assert_eq!(create(&stmts), "CREATE TABLE t (a TEXT NOT NULL) STRICT");

    let stmts = translate("CREATE TABLE t (a TEXT NOT NULL, CONSTRAINT nn NOT NULL a);")
        .expect("a renamed requirement must translate");
    assert_eq!(create(&stmts), "CREATE TABLE t (a TEXT CONSTRAINT nn NOT NULL) STRICT");
}

/// `NO INHERIT` only stops a constraint from reaching child tables, SQLite
/// has no table inheritance, and `INHERITS` is refused, so the NOT NULL is
/// kept and the modifier is dropped with a warning, as the CHECK spelling
/// already reports.
#[test]
fn no_inherit_is_dropped_with_a_warning() {
    let (stmts, warnings) =
        translate_with_warnings("CREATE TABLE t (a TEXT, NOT NULL a NO INHERIT);")
            .expect("NO INHERIT must not fail the translation");
    assert_eq!(create(&stmts), "CREATE TABLE t (a TEXT NOT NULL) STRICT");
    assert!(
        warnings.iter().any(|w| w.to_string().contains("NOT NULL ... NO INHERIT")),
        "dropping NO INHERIT must be reported: {warnings:?}"
    );
}

/// The ALTER TABLE spellings of the requirement have the same outcome as
/// `ALTER COLUMN ... SET NOT NULL`, which SQLite cannot apply to an existing
/// table, so every spelling is refused and the column stays nullable.
#[test]
fn the_alter_table_spellings_are_refused_like_set_not_null() {
    for sql in [
        "CREATE TABLE t (a TEXT); ALTER TABLE t ADD CONSTRAINT nn NOT NULL a;",
        "CREATE TABLE t (a TEXT); ALTER TABLE t ADD NOT NULL a;",
        "CREATE TABLE t (a TEXT); ALTER TABLE t ALTER COLUMN a SET NOT NULL;",
    ] {
        let err = translate(sql).expect_err("the ALTER TABLE spellings must be refused");
        assert!(
            err.to_string().contains("has no SQLite equivalent"),
            "the refusal must name the operation: {err}"
        );
        assert!(
            err.to_string().contains(
                "SQLite can only rename a table or column, add a column, and drop a column"
            ),
            "every spelling shares the SET NOT NULL outcome: {err}"
        );
    }
}
