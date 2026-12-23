//! R80 phase 2: policy predicates run through the forward expression
//! translator.
//!
//! The RLS pipeline used to format the transformed policy expression straight
//! into the emitted view and trigger SQL, so any PostgreSQL-only operator or
//! function in a policy survived untranslated: `ILIKE` failed at apply time,
//! `now()` and `date_trunc()` created fine and failed on the first read
//! (SQLite resolves view bodies lazily), and `position(... in ...)` emitted a
//! shape SQLite misreads. Every test here seeds the backing table, reads
//! through the policy view, and asserts which rows the policy admits.

use diesel::{SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

fn options() -> Pg2SqliteOptions {
    helpers::case_fold_functions::with_ascii_builtins(Pg2SqliteOptions::default())
        .with_rls_audit_table_name("rls_audit".to_string())
}
/// Seeds the backing table with triggers disabled, mirroring the
/// authoritative-apply contract (system loads run with triggers off so the
/// BEFORE INSERT guard does not block them).
fn seed(conn: &mut SqliteConnection, sql: &str) {
    conn.set_triggers_enabled(false).expect("disable triggers for seed");
    conn.batch_execute(sql).expect("seed backing table");
    conn.set_triggers_enabled(true).expect("re-enable triggers");
}

/// Reads the ids the policy view admits, in order.
fn visible_ids(conn: &mut SqliteConnection, view: &str) -> Vec<i64> {
    helpers::raw_query::query(conn, &format!("SELECT id FROM {view} ORDER BY id"), [])
        .expect("the policy view must be readable")
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[test]
fn an_ilike_policy_translates_and_filters() {
    let mut conn = helpers::apply_bare_statements(
        &helpers::translate_pg(
            "CREATE TABLE docs (id INT PRIMARY KEY, s TEXT);
         ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
         CREATE POLICY p ON docs FOR SELECT USING (s ILIKE 'a%');",
            &options(),
        )
        .expect("translate"),
    );
    seed(
        &mut conn,
        "INSERT INTO docs_rls (id, s) VALUES (1, 'Apple'), (2, 'banana'), (3, 'avocado');",
    );
    assert_eq!(
        visible_ids(&mut conn, "docs"),
        vec![1, 3],
        "ILIKE is case insensitive, so Apple and avocado pass and banana does not"
    );
}

#[test]
fn stored_pattern_operators_filter_like_their_keyword_forms() {
    for (operator, expected) in
        [("~~", vec![3]), ("!~~", vec![1, 2]), ("~~*", vec![1, 3]), ("!~~*", vec![2])]
    {
        let statements = helpers::translate_pg(
            &format!(
                "CREATE TABLE docs (id INT PRIMARY KEY, s TEXT);
                 ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY p ON docs FOR SELECT USING (s {operator} 'a%');"
            ),
            &options(),
        )
        .expect("translate");
        let mut connection = helpers::apply_bare_statements(&statements);
        seed(
            &mut connection,
            "INSERT INTO docs_rls (id, s) VALUES (1, 'Apple'), (2, 'banana'), (3, 'avocado');",
        );
        assert_eq!(visible_ids(&mut connection, "docs"), expected, "{operator}");
    }
}

#[test]
fn an_instant_compared_with_a_bare_literal_reads_it_as_its_typed_literal() {
    let policy = |literal: &str| {
        helpers::translate_pg(
            &format!(
                "CREATE TABLE docs (id INT PRIMARY KEY);
                 ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY p ON docs FOR SELECT USING (now() > {literal});"
            ),
            &options(),
        )
        .expect("translate")
    };
    assert_eq!(policy("'2000-01-01 00:00:00+00'"), policy("TIMESTAMPTZ '2000-01-01 00:00:00+00'"));
}

#[test]
fn a_with_check_policy_translates_into_the_write_guard() {
    let mut conn = helpers::apply_bare_statements(
        &helpers::translate_pg(
            "CREATE TABLE names (id INT PRIMARY KEY, s TEXT);
         ALTER TABLE names ENABLE ROW LEVEL SECURITY;
         CREATE POLICY sel ON names FOR SELECT USING (true);
         CREATE POLICY ins ON names FOR INSERT WITH CHECK (s ILIKE 'a%');",
            &options(),
        )
        .expect("translate"),
    );
    conn.batch_execute("INSERT INTO names (id, s) VALUES (1, 'Ann');")
        .expect("a row passing the translated CHECK inserts through the view");
    let err = conn
        .batch_execute("INSERT INTO names (id, s) VALUES (2, 'bob');")
        .expect_err("a row failing the CHECK must be aborted by the guard");
    assert!(
        err.to_string().contains("row-level security"),
        "the guard names the policy violation: {err}"
    );
    assert_eq!(visible_ids(&mut conn, "names"), vec![1]);
}
