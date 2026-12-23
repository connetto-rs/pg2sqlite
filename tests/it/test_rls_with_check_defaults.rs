//! When a policy omits `WITH CHECK`, PostgreSQL uses its `USING` expression as
//! the check on the new row.
//!
//! From the PostgreSQL `CREATE POLICY` documentation: "If no WITH CHECK
//! expression is defined, then the USING expression will be used both to
//! determine which rows are visible (normal USING case) and which new rows will
//! be allowed to be added (WITH CHECK case)."
//!
//! The practical consequence is that an UPDATE which moves a row OUT of the
//! policy predicate must be rejected. The translator used to read only
//! `check_expression()`, so a `FOR UPDATE USING (p)` policy produced an UPDATE
//! trigger with no guard at all: the write succeeded and the row silently
//! vanished from the view.
//!
//! The two `explicit_with_check_*` tests guard the other direction, that an
//! explicit `WITH CHECK` still wins over `USING` rather than being ANDed with
//! it.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

mod schema {
    diesel::table! {
        /// RLS view over `docs_rls`.
        docs (id) {
            id -> Integer,
            is_public -> Integer,
            body -> Text,
        }
    }

    diesel::table! {
        /// Backing table, read directly so assertions see what was stored.
        docs_rls (id) {
            id -> Integer,
            is_public -> Integer,
            body -> Text,
        }
    }
}

use schema::{docs, docs_rls};

#[derive(Insertable)]
#[diesel(table_name = docs_rls)]
struct BackingRow {
    id: i32,
    is_public: i32,
    body: String,
}

#[derive(Queryable, Selectable, Debug, PartialEq, Eq)]
#[diesel(table_name = docs_rls)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct StoredRow {
    id: i32,
    is_public: i32,
    body: String,
}

const TABLE: &str = "
    CREATE TABLE docs (
        id INTEGER PRIMARY KEY,
        is_public INTEGER NOT NULL,
        body TEXT NOT NULL
    );
    ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
";

/// Applies the translated DDL, then seeds one visible row. The emitted SQL is
/// the artifact under test so it is applied as generated text; all other
/// statements use the typed DSL. Triggers are applied after the seed because
/// the seed plays the system-load role, which runs with triggers disabled
/// under the authoritative-load contract, and diesel cannot reach
/// sqlite3_db_config.
fn setup(policies: &str) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let pg = format!("{TABLE}{policies}");
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    let translated = BothCatalogs::default().sql(&pg)?.translate(&options)?.into_vec();

    let mut conn = SqliteConnection::establish(":memory:")?;
    let (triggers, base): (Vec<_>, Vec<_>) =
        translated.iter().map(ToString::to_string).partition(|s| s.starts_with("CREATE TRIGGER"));
    for statement in &base {
        diesel::sql_query(statement.clone()).execute(&mut conn)?;
    }

    diesel::insert_into(docs_rls::table)
        .values(BackingRow { id: 1, is_public: 1, body: "original".to_owned() })
        .execute(&mut conn)?;

    for statement in &triggers {
        diesel::sql_query(statement.clone()).execute(&mut conn)?;
    }

    Ok(conn)
}

fn stored(conn: &mut SqliteConnection) -> Result<StoredRow, Box<dyn std::error::Error>> {
    Ok(docs_rls::table.filter(docs_rls::id.eq(1)).select(StoredRow::as_select()).first(conn)?)
}

/// An explicit `WITH CHECK` replaces `USING` for the new row rather than being
/// combined with it, so a check laxer than the USING clause is honoured. The
/// `SELECT` policy admits every row, so reading the updated row back passes.
#[test]
fn explicit_with_check_replaces_using_for_the_new_row() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = setup(
        "
        CREATE POLICY sel ON docs FOR SELECT USING (true);
        CREATE POLICY upd ON docs FOR UPDATE USING (is_public = 1) WITH CHECK (true);
    ",
    )?;

    // USING gates which row may be touched (it is visible), WITH CHECK (true)
    // permits the new value even though it leaves the USING predicate.
    diesel::update(docs::table.filter(docs::id.eq(1)))
        .set(docs::is_public.eq(0))
        .execute(&mut conn)?;

    assert_eq!(stored(&mut conn)?.is_public, 0, "an explicit WITH CHECK must win over USING");

    Ok(())
}

/// An UPDATE whose `WHERE` reads a column checks the updated row against the
/// `SELECT` policies too, so moving the row out of them raises even though the
/// UPDATE policy admits it. Measured on PostgreSQL 18.6 as
/// `new row violates row-level security policy`.
#[test]
fn an_update_moving_a_row_out_of_the_select_policies_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let mut conn = setup(
        "
        CREATE POLICY sel ON docs FOR SELECT USING (body <> 'hidden');
        CREATE POLICY upd ON docs FOR UPDATE USING (is_public = 1) WITH CHECK (is_public = 1);
    ",
    )?;

    let rejected = diesel::update(docs::table.filter(docs::id.eq(1)))
        .set(docs::body.eq("hidden"))
        .execute(&mut conn);

    assert!(rejected.is_err(), "the updated row has to stay visible to the SELECT policies");
    assert_ne!(stored(&mut conn)?.body, "hidden", "the refused update stored nothing");

    Ok(())
}

/// With an UPDATE policy and no SELECT policy, an UPDATE whose `WHERE` reads a
/// column sees no row, so it changes nothing and raises nothing. Measured on
/// PostgreSQL 18.6 as `UPDATE 0`.
#[test]
fn an_update_without_a_select_policy_reaches_no_row() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = setup("CREATE POLICY upd ON docs FOR UPDATE USING (true);")?;

    let updated = diesel::update(docs::table.filter(docs::id.eq(1)))
        .set(docs::body.eq("edited"))
        .execute(&mut conn)?;

    assert_eq!(updated, 0, "no SELECT policy admits the row the WHERE reads");
    assert_eq!(stored(&mut conn)?.body, "original");

    Ok(())
}
