//! D1 and D2 from the round-two partial-walk-defects audit.
//!
//! A volatile DEFAULT on a column the INSERT policy reads appears in the guard
//! substitution (RAISE check) and again in the forwarding INSERT VALUES, two
//! independent draws. A volatile USING predicate appears in the INSTEAD OF
//! trigger RAISE guard and again in the forwarding UPDATE WHERE clause.
//!
//! Measurement: a volatile DEFAULT on a column NO policy reads appears only in
//! the forwarding INSERT VALUES (one position, no duplication, no refusal).

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

fn translate_to_sql(schema: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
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
