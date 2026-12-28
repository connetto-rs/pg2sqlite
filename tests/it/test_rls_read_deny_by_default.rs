//! Read-path deny-by-default: an RLS view with no applicable SELECT policy must
//! expose no rows.
//!
//! Sibling of `test_rls_deny_by_default.rs`, which covers the WRITE path
//! (INSERT, UPDATE, DELETE without a matching policy). This file covers reads.
//!
//! PostgreSQL treats `ENABLE ROW LEVEL SECURITY` plus no applicable policy as a
//! permanent FALSE: the table owner sees rows, everyone else sees none. The
//! generated view used to carry no `WHERE` clause in that configuration, so it
//! exposed the whole backing table. The write path already denied correctly,
//! which made the read path an inconsistency rather than a design choice.
//!
//! A policy that omits `USING` denies too. PostgreSQL 18.6 shows a non-owner no
//! row through `CREATE POLICY p ON t FOR SELECT`, since such a policy adds
//! nothing to the permissive side.
//!
//! Denying every row also removes the point of the runtime validation monitor
//! for such a table: its check asks whether a backing row is visible through
//! the view, which for a deny-all view is always no, so it would fire on every
//! write and report nothing. That configuration is reported once at translation
//! time as a `TranslationWarning::RlsDeniesEveryRow` instead, and no monitoring
//! triggers are emitted.

use diesel::prelude::*;
use pg2sqlite::{prelude::Pg2SqliteOptions, warnings::TranslationWarning};

use crate::helpers::catalogs::BothCatalogs;

mod schema {
    diesel::table! {
        /// RLS view over `docs_rls`.
        docs (id) {
            id -> Integer,
            owner_id -> Integer,
        }
    }

    diesel::table! {
        /// Backing table, written directly to simulate a server-side sync that
        /// bypasses the view.
        docs_rls (id) {
            id -> Integer,
            owner_id -> Integer,
        }
    }
}

use schema::{docs, docs_rls};

#[derive(Insertable)]
#[diesel(table_name = docs_rls)]
struct BackingRow {
    id: i32,
    owner_id: i32,
}

/// Translates `pg` with default options, applies the emitted DDL, then seeds
/// the backing table with two rows. Tests needing other options call [`apply`]
/// and [`seed`] directly, which also lets them assert that the seed was
/// rejected.
/// Applies DDL in two phases: tables and views first, then triggers. Seeds the
/// backing table between the phases so the typed insert runs before trigger
/// enforcement is active. Diesel does not expose sqlite3_db_config, so phase
/// ordering replaces the toggle.
fn setup(pg: &str) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    setup_with_options(pg, &options)
}

fn setup_with_options(
    pg: &str,
    options: &Pg2SqliteOptions,
) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let translated = BothCatalogs::default().sql(pg)?.translate(options)?.into_vec();
    let mut conn = SqliteConnection::establish(":memory:")?;
    // Phase 1: tables and views (no triggers yet).
    // Phase 2 (inside): seed via diesel typed insert before triggers exist.
    // Phase 3: triggers (guard is active for subsequent writes).
    // Diesel does not expose sqlite3_db_config, so phases replace the toggle.
    let (base, triggers): (Vec<_>, Vec<_>) =
        translated.iter().partition(|s| !s.to_string().starts_with("CREATE TRIGGER"));
    for stmt in &base {
        diesel::sql_query(stmt.to_string()).execute(&mut conn)?;
    }
    seed(&mut conn)?;
    for stmt in &triggers {
        diesel::sql_query(stmt.to_string()).execute(&mut conn)?;
    }
    Ok(conn)
}

fn seed(conn: &mut SqliteConnection) -> diesel::QueryResult<usize> {
    diesel::insert_into(docs_rls::table)
        .values(vec![BackingRow { id: 1, owner_id: 7 }, BackingRow { id: 2, owner_id: 9 }])
        .execute(conn)
}

fn view_count(conn: &mut SqliteConnection) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(docs::table.count().get_result(conn)?)
}

fn backing_count(conn: &mut SqliteConnection) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(docs_rls::table.count().get_result(conn)?)
}

/// RLS enabled, zero policies declared: the view must expose nothing.
#[test]
fn rls_enabled_with_no_policies_denies_every_row() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = setup(
        "
        CREATE TABLE docs (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL);
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
    ",
    )?;

    assert_eq!(backing_count(&mut conn)?, 2, "backing table should hold the seeded rows");
    assert_eq!(
        view_count(&mut conn)?,
        0,
        "RLS enabled with no policy denies every row in PostgreSQL, so the view must be empty"
    );

    Ok(())
}

/// The deny-all configuration is reported once, at translation time, rather
/// than once per row at runtime.
#[test]
fn deny_all_table_warns_once_at_translation_time() -> Result<(), Box<dyn std::error::Error>> {
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    let report = BothCatalogs::default()
        .sql(
            "
        CREATE TABLE docs (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL);
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
    ",
        )?
        .translate_with_report(&options)?;

    let denials: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| {
            matches!(
                warning,
                TranslationWarning::RlsDeniesEveryRow { table } if table == "docs"
            )
        })
        .collect();

    assert_eq!(denials.len(), 1, "exactly one warning per table, got {:?}", report.warnings);

    Ok(())
}

/// The deny-all configuration is reported without an audit table too.
#[test]
fn deny_all_table_warns_without_an_audit_table() {
    let report = BothCatalogs::default()
        .sql(
            "
        CREATE TABLE docs (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL);
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
    ",
        )
        .expect("the schema parses")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("the schema translates without an audit table");

    let denials = report
        .warnings
        .iter()
        .filter(|warning| {
            matches!(
                warning,
                TranslationWarning::RlsDeniesEveryRow { table } if table == "docs"
            )
        })
        .count();

    assert_eq!(denials, 1, "exactly one warning per table, got {:?}", report.warnings);
}
