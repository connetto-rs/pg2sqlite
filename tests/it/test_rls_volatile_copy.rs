//! D1 and D2 from the round-two partial-walk-defects audit.
//!
//! A volatile DEFAULT on a column the INSERT policy reads appears in the guard
//! substitution (RAISE check) and again in the forwarding INSERT VALUES, two
//! independent draws. A volatile USING predicate appears in the INSTEAD OF
//! trigger RAISE guard and again in the forwarding UPDATE WHERE clause.
//!
//! Measurement: a volatile DEFAULT on a column NO policy reads appears only in
//! the forwarding INSERT VALUES (one position, no duplication, no refusal).

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

fn translate_to_sql(schema: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    Pg2Sqlite::default()
        .sql(schema)
        .expect("parse")
        .translate_to_sql(&opts())
        .map(pg2sqlite::script::Script::into_vec)
}

fn refusal(schema: &str) -> String {
    translate_to_sql(schema)
        .expect_err("translation must be refused for a volatile operand")
        .to_string()
}

// Diesel schemas for typed reads and writes in the success tests.

mod score_schema {
    diesel::table! {
        /// The RLS view callers write through.
        docs (id) {
            id -> Integer,
            score -> Integer,
        }
    }
    diesel::table! {
        /// The backing table, read directly so assertions see what was stored.
        docs_rls (id) {
            id -> Integer,
            score -> Integer,
        }
    }
}

mod owner_schema {
    diesel::table! {
        /// The RLS view callers write through.
        docs (id) {
            id -> Integer,
            owner -> Text,
        }
    }
    diesel::table! {
        /// The backing table, read directly so assertions see what was stored.
        docs_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }
}

// ── D1: volatile DEFAULT in the INSERT path ────────────────────────────────

/// The INSERT guard folds `COALESCE(NEW.luck, random())` into the policy check,
/// and the forwarding INSERT VALUES also carries `COALESCE(NEW.luck,
/// random())`.
#[test]
fn volatile_default_read_by_policy_is_refused() {
    let err = refusal(
        "
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            luck FLOAT NOT NULL DEFAULT random()
        );
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_p ON docs FOR ALL USING (luck > 0.5);
    ",
    );
    assert!(err.contains("luck"), "refusal must name the column: {err}");
}

/// A deterministic DEFAULT on a column the policy reads translates and the row
/// lands with its default value when the caller omits the column.
#[test]
fn deterministic_default_read_by_policy_translates_and_lands_row() {
    use score_schema::{docs, docs_rls};

    let mut conn = helpers::apply_with_options(
        "
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            score INTEGER NOT NULL DEFAULT 42
        );
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_p ON docs FOR ALL USING (score > 0);
    ",
        &opts(),
    )
    .expect("apply");
    diesel::insert_into(docs::table)
        .values(docs::id.eq(1))
        .execute(&mut conn)
        .expect("insert through view");
    let score: i32 = docs_rls::table
        .select(docs_rls::score)
        .filter(docs_rls::id.eq(1))
        .first(&mut conn)
        .expect("row in backing table");
    assert_eq!(score, 42);
}

// ── D2: volatile USING predicate ───────────────────────────────────────────

/// The USING predicate `random() > 0` is non-replayable: it lands in the RAISE
/// guard and again in the forwarding UPDATE WHERE, two independent draws.
#[test]
fn volatile_update_using_predicate_is_refused() {
    let err = refusal(
        "
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            owner TEXT NOT NULL
        );
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_p ON docs FOR UPDATE USING (random() > 0);
    ",
    );
    assert!(err.contains("docs_p"), "refusal must name the policy: {err}");
}

/// The refusal names the clause holding the volatile predicate, so the author
/// knows which one to rewrite: an explicit `WITH CHECK`, a `USING` standing in
/// for a missing `WITH CHECK`, and a `SELECT` policy's `USING` checked against
/// the updated row.
#[test]
fn the_refusal_names_the_clause_holding_the_volatile_predicate() {
    const TABLE: &str = "
        CREATE TABLE docs (id INTEGER PRIMARY KEY, owner TEXT NOT NULL);
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;";
    for (policies, clause) in [
        (
            "CREATE POLICY docs_p ON docs FOR INSERT WITH CHECK (random() > 0);",
            "\"docs_p\" WITH CHECK predicate",
        ),
        (
            "CREATE POLICY docs_p ON docs FOR INSERT WITH CHECK (true);
             CREATE POLICY docs_all ON docs FOR ALL USING (random() > 0);",
            "\"docs_all\" USING (as WITH CHECK) predicate",
        ),
        (
            "CREATE POLICY docs_p ON docs FOR UPDATE USING (true);
             CREATE POLICY docs_sel ON docs FOR SELECT USING (random() > 0);",
            "\"docs_sel\" USING (on the new row) predicate",
        ),
    ] {
        let err = refusal(&format!("{TABLE} {policies}"));
        assert!(err.contains(clause), "{policies} must be refused naming {clause}: {err}");
    }
}

/// A deterministic USING predicate translates and a write through the view
/// lands the row.
#[test]
fn deterministic_policy_predicate_translates_and_lands_row() {
    use owner_schema::{docs, docs_rls};

    let mut conn = helpers::apply_with_options(
        "
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            owner TEXT NOT NULL
        );
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_p ON docs FOR ALL USING (owner = 'alice');
    ",
        &opts(),
    )
    .expect("apply");
    diesel::insert_into(docs::table)
        .values((docs::id.eq(1), docs::owner.eq("alice")))
        .execute(&mut conn)
        .expect("insert through view");
    let count: i64 = docs_rls::table
        .count()
        .filter(docs_rls::owner.eq("alice"))
        .get_result(&mut conn)
        .expect("count");
    assert_eq!(count, 1);
}

// ── Measurement: volatile DEFAULT that no policy reads ─────────────────────

/// `luck` has a volatile DEFAULT but the policy reads only `score`, so the
/// guard substitution for `luck` is never folded into the predicate. Only the
/// forwarding INSERT carries it — one output position, no duplication.
#[test]
fn volatile_default_not_read_by_policy_is_not_refused() {
    translate_to_sql(
        "
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            score INTEGER NOT NULL DEFAULT 42,
            luck FLOAT NOT NULL DEFAULT random()
        );
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_p ON docs FOR ALL USING (score > 0);
    ",
    )
    .expect("volatile default not read by the policy must not be refused");
}

/// A policy reading a `luck` column of another relation never reads the
/// written row's `luck`, so its volatile default is drawn once.
#[test]
fn volatile_default_named_by_another_relation_is_not_refused() {
    for check in [
        "EXISTS (SELECT 1 FROM charms WHERE charms.luck > 0.5)",
        "EXISTS (SELECT 1 FROM charms WHERE luck > 0.5)",
        "EXISTS (SELECT 1 FROM docs WHERE docs.luck > 0.5)",
    ] {
        translate_to_sql(&format!(
            "
            CREATE TABLE charms (id INTEGER PRIMARY KEY, luck FLOAT NOT NULL);
            CREATE TABLE docs (
                id INTEGER PRIMARY KEY,
                luck FLOAT NOT NULL DEFAULT random()
            );
            ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
            CREATE POLICY docs_read ON docs FOR SELECT USING (true);
            CREATE POLICY docs_p ON docs FOR INSERT WITH CHECK ({check});
        "
        ))
        .unwrap_or_else(|error| panic!("{check} reads no luck of the written row: {error}"));
    }
}

/// `docs.luck` outside any subquery reads the written row.
#[test]
fn volatile_default_read_through_the_table_name_is_refused() {
    let err = refusal(
        "
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            luck FLOAT NOT NULL DEFAULT random()
        );
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_p ON docs FOR ALL USING (docs.luck > 0.5);
    ",
    );
    assert!(err.contains("luck"), "refusal must name the column: {err}");
}
