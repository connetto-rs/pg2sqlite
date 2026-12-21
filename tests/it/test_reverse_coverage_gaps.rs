//! Reverse-direction coverage gaps from the value-fidelity patch.
//!
//! Unreachable by design: `current_date`, `current_time`, `current_timestamp`,
//! `localtime`, `localtimestamp` parse as dedicated AST nodes in SQLiteDialect,
//! never as `Expr::Identifier`, so `pseudo_expression_kind` lines 267-270 and
//! `is_negative_integer_limit`'s `Number("-1",…)` arm (line 1857) are dead.
//! `INSERT DEFAULT VALUES` from SQLiteDialect always has
//! `TableObject::TableName`, so line 300 is dead.  Lines 488 and 495 are
//! covered by test_reverse_dml.rs.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

fn reverse(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let stmts = translator
        .reverse_sql(sqlite_sql, &schema, &Pg2SqliteOptions::default())
        .unwrap_or_else(|e| panic!("expected success, got: {e}"));
    let pg = stmts.first().expect("one statement").to_string();
    Parser::parse_sql(&PostgreSqlDialect {}, &pg)
        .unwrap_or_else(|e| panic!("output must parse as PostgreSQL: {e}\n{pg}"));
    pg
}

const TV_SCHEMA: &str = "CREATE TABLE tv (id INT PRIMARY KEY, v INT); CREATE TABLE src (n INT);";

#[test]
fn do_update_set_subquery_inner_refs_not_qualified() {
    // Identifiers inside the subquery must not gain the table prefix.
    let pg = reverse(
        TV_SCHEMA,
        "INSERT INTO tv (id, v) VALUES (1, 1) \
         ON CONFLICT (id) DO UPDATE SET v = (SELECT n FROM src)",
    );
    assert!(pg.contains("ON CONFLICT"), "{pg}");
    assert!(pg.contains("DO UPDATE"), "{pg}");
    assert!(pg.contains("SELECT"), "{pg}");
    assert!(!pg.contains("tv.n"), "n inside subquery must not gain tv. prefix: {pg}");
}

// ident_quoting.rs 140-142

// insert.rs 488 Err branch

// expr.rs 266

// insert.rs 301

#[test]
fn default_values_into_unknown_table_passes_through() {
    // resolve_translation_table returns Ok(None); the function returns Ok(())
    // without checking.
    let pg = reverse(
        "CREATE TABLE real_table (id INT PRIMARY KEY);",
        "INSERT INTO unknown_table DEFAULT VALUES",
    );
    assert!(pg.to_uppercase().contains("DEFAULT VALUES"), "{pg}");
}

// helpers.rs 107

// shared_helpers.rs 1878 and 1857

// shared_helpers.rs 1879-1880
