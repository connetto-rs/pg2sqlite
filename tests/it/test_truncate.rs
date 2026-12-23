//! `TRUNCATE` must become `DELETE FROM`, not vanish.
//!
//! `TRUNCATE` is a data-destroying statement, and it used to sit in the
//! `unsupported_statement_patterns!()` catch-all, so a migration that emptied a
//! table produced no output at all: no error, no warning, and a database still
//! holding every row the author meant to remove. `DELETE FROM t` is the exact
//! SQLite equivalent.
//!
//! The options attached to `TRUNCATE` divide cleanly. `CASCADE` changes which
//! rows disappear and has no SQLite form, so it is rejected. `ONLY` and the
//! trailing asterisk concern table inheritance, which `CREATE TABLE ...
//! INHERITS` already rejects outright, so no descendants can exist and both are
//! vacuous.
//!
//! The identity options need care, and the naive reading of them is wrong. This
//! crate emits `AUTOINCREMENT` only for the RLS audit table, never for a user
//! table, so a translated table's primary key is a plain rowid alias with no
//! stored counter. Verified directly: after deleting every row, a rowid alias
//! restarts at 1 while an `AUTOINCREMENT` column continues. So SQLite's natural
//! behaviour is `RESTART IDENTITY`, and it is `CONTINUE IDENTITY` that cannot
//! be honoured, which is the opposite of what one would guess.
//!
//! Row level security is refused outright. PostgreSQL's policies do not apply
//! to `TRUNCATE`, but a translated RLS table is a view whose `INSTEAD OF
//! DELETE` trigger carries the policy predicate, so deleting through it would
//! empty only part of the table.

use diesel::{prelude::*, sql_query};
use pg2sqlite::{prelude::Pg2SqliteOptions, warnings::TranslationWarning};

use crate::{helpers, helpers::catalogs::BothCatalogs};

mod schema {
    diesel::table! {
        docs (id) {
            id -> Integer,
            title -> Text,
        }
    }
}

use schema::docs;

const BASE: &str = "
    CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT NOT NULL);
    CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
";

/// `RESTART IDENTITY` is what SQLite does anyway for a rowid alias, verified in
/// this file's header, so it translates and the identifiers restart.
#[test]
fn truncate_restart_identity_restarts_the_identifiers() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = helpers::apply_default(BASE)?;
    diesel::insert_into(docs::table)
        .values(vec![(docs::title.eq("first")), (docs::title.eq("second"))])
        .execute(&mut conn)?;

    let statements = BothCatalogs::default()
        .sql(&format!("{BASE} TRUNCATE docs RESTART IDENTITY;"))?
        .translate(&Pg2SqliteOptions::default())?
        .into_vec();
    sql_query(statements.last().expect("a statement must be emitted").to_string())
        .execute(&mut conn)?;

    diesel::insert_into(docs::table).values(docs::title.eq("third")).execute(&mut conn)?;
    assert_eq!(
        docs::table.select(docs::id).first::<i32>(&mut conn)?,
        1,
        "a rowid alias restarts after every row is deleted"
    );

    Ok(())
}

/// `CASCADE` truncates every table holding a foreign key reference to the
/// target. Dropping the keyword would leave those rows in place, so it changes
/// which rows disappear and must be an error rather than a silent loss.
#[test]
fn truncate_cascade_is_rejected() {
    let Err(error) = helpers::apply_default(&format!("{BASE} TRUNCATE docs CASCADE;")) else {
        panic!("TRUNCATE CASCADE must not be translated as though it were a plain TRUNCATE");
    };
    let error = error.to_string();
    assert!(error.contains("CASCADE"), "the error must name the option, got: {error}");
}

/// `CONTINUE IDENTITY` asks to preserve a counter the emitted schema does not
/// keep, since no user table gets `AUTOINCREMENT`. The rows are still deleted,
/// so this warns rather than failing.
#[test]
fn truncate_continue_identity_warns() -> Result<(), Box<dyn std::error::Error>> {
    let report = BothCatalogs::default()
        .sql(&format!("{BASE} TRUNCATE docs CONTINUE IDENTITY;"))?
        .translate_with_report(&Pg2SqliteOptions::default())?;

    assert!(
        report.warnings.iter().any(|warning| matches!(
            warning,
            TranslationWarning::LossyDrop { construct, .. } if construct.contains("CONTINUE IDENTITY")
        )),
        "expected a lossy-drop warning for CONTINUE IDENTITY, got {:?}",
        report.warnings
    );

    Ok(())
}
