//! Tests for `CREATE VIEW` translation and refusals.

use helpers::translate_default_statements as translate;

use crate::helpers;

fn translate_joined(sql: &str) -> Result<String, String> {
    helpers::translate_default_statements_parserdb(sql).map(|v| v.join("\n"))
}

#[test]
fn view_if_not_exists_is_refused() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);
               CREATE VIEW IF NOT EXISTS v AS SELECT * FROM t;";
    let error = translate_joined(sql).expect_err("PostgreSQL refuses this syntax");
    assert!(error.contains("does not take `IF NOT EXISTS`"), "{error}");
}

#[test]
fn materialized_view_produces_error() {
    let result = translate("CREATE MATERIALIZED VIEW mv AS SELECT 1;");
    assert!(result.is_err(), "Expected error for MATERIALIZED VIEW");
    let err = result.unwrap_err();
    assert!(err.contains("MATERIALIZED"), "Expected MATERIALIZED in error: {err}");
}

#[test]
fn or_replace_view_emits_drop_then_create() {
    let sql = "CREATE TABLE t (id INT PRIMARY KEY);
               CREATE OR REPLACE VIEW v AS SELECT * FROM t;";
    let stmts = translate(sql).unwrap();
    // one pragma + table DDL + DROP VIEW IF EXISTS + CREATE VIEW = 4 statements
    assert_eq!(stmts.len(), 4, "Expected 4 statements, got {}: {stmts:?}", stmts.len());
    let drop = &stmts[2];
    let create = &stmts[3];
    assert!(
        drop.to_uppercase().contains("DROP VIEW IF EXISTS"),
        "Third statement should be DROP VIEW IF EXISTS, got: {drop}"
    );
    assert!(
        create.to_uppercase().contains("CREATE VIEW"),
        "Fourth statement should be CREATE VIEW, got: {create}"
    );
    assert!(
        !create.to_uppercase().contains("OR REPLACE"),
        "CREATE VIEW should not contain OR REPLACE: {create}"
    );
}
