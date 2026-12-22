//! Deferred foreign keys, which SQLite honours natively.
//!
//! Measured before implementing. SQLite accepts `DEFERRABLE` and `INITIALLY`
//! only on a foreign key clause, and answers `near "DEFERRABLE": syntax error`
//! on a `PRIMARY KEY`, `UNIQUE`, or `CHECK` constraint. It has no `ENFORCED`.
//! PostgreSQL 16 reads a bare `INITIALLY DEFERRED` as deferrable, reporting
//! `condeferrable=true`, while SQLite needs the keyword spelled out.

use diesel::{Connection, RunQueryDsl, SqliteConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

diesel::table! {
    /// Rows a deferred foreign key points at.
    parent (id) {
        /// Primary key.
        id -> Integer,
    }
}

diesel::table! {
    /// Rows carrying the deferred foreign key.
    child (id) {
        /// Primary key.
        id -> Integer,
        /// Reference to `parent.id`.
        pid -> Integer,
    }
}

const DEFERRED: &str = "
    CREATE TABLE parent (id INTEGER PRIMARY KEY);
    CREATE TABLE child (
        id INTEGER PRIMARY KEY,
        pid INTEGER NOT NULL REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED
    );
";

/// Inserts a child row whose parent does not exist, creating the parent before
/// COMMIT when `repair_before_commit`. Returns whether the orphan was accepted
/// at statement time, and whether the transaction committed.
fn insert_orphan(connection: &mut SqliteConnection, repair_before_commit: bool) -> (bool, bool) {
    let mut orphan_accepted = false;
    let committed = connection.transaction::<_, diesel::result::Error, _>(|connection| {
        diesel::insert_into(child::table)
            .values((child::id.eq(1), child::pid.eq(99)))
            .execute(connection)?;
        orphan_accepted = true;
        if repair_before_commit {
            diesel::insert_into(parent::table).values(parent::id.eq(99)).execute(connection)?;
        }
        Ok(())
    });
    (orphan_accepted, committed.is_ok())
}

#[test]
fn foreign_key_checks_follow_the_declared_timing() {
    for (name, input, repair, expected_accepted, expected_committed, expected_count) in &[
        ("deferred repaired", DEFERRED, true, true, true, Some(1i64)),
        ("deferred unrepaired", DEFERRED, false, true, false, None),
        (
            "initially deferred",
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (id INTEGER PRIMARY KEY,
             pid INTEGER NOT NULL REFERENCES parent(id) INITIALLY DEFERRED);",
            true,
            true,
            true,
            None,
        ),
        (
            "immediate",
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (id INTEGER PRIMARY KEY,
             pid INTEGER NOT NULL REFERENCES parent(id));",
            true,
            false,
            false,
            None,
        ),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            let mut connection = helpers::apply_translated_ddl(input, &Pg2SqliteOptions::default());
            let (orphan_accepted, committed) = insert_orphan(&mut connection, *repair);
            assert_eq!(orphan_accepted, *expected_accepted, "{name}");
            assert_eq!(committed, *expected_committed, "{name}");
            if let Some(expected_count) = expected_count {
                assert_eq!(
                    child::table.count().get_result(&mut connection),
                    Ok(*expected_count),
                    "{name}"
                );
            }
        });
        if let Err(failure) = outcome {
            panic!("{name} {failure:?}");
        }
    }
}

/// Translates `pg` and returns the error, or the emitted SQL when it wrongly
/// succeeds.
fn reject(pg: &str) -> String {
    match BothCatalogs::default()
        .sql(pg)
        .expect("script should parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec)
    {
        Err(error) => error.to_string(),
        Ok(emitted) => panic!("expected a rejection, got: {}", emitted.join("\n")),
    }
}

/// SQLite carries deferrability only on a foreign key clause. The rejection
/// held before the change and has to survive it. Naming the constraint is new,
/// since one error used to cover every site and could name none of them.
#[test]
fn deferrability_outside_a_foreign_key_is_still_refused() {
    let unique = reject(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, \
         CONSTRAINT uq UNIQUE (s) DEFERRABLE INITIALLY DEFERRED);",
    );
    assert!(unique.contains("UNIQUE"), "the error should name the constraint: {unique}");

    let primary = reject(
        "CREATE TABLE t (id INTEGER, s TEXT, \
         CONSTRAINT pk PRIMARY KEY (id) DEFERRABLE INITIALLY DEFERRED);",
    );
    assert!(primary.contains("PRIMARY KEY"), "the error should name the constraint: {primary}");
}
