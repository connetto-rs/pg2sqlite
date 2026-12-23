//! Tests for column option translation in
//! `src/impls/translator_impls/column_option.rs`.
//!
//! Covers: Default with UnaryOp, Nested, BinaryOp, Cast, generated columns
//! (ALWAYS), generated column (BY DEFAULT) error, and FK to RLS table.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{utc_request, utc_script},
    translate as translate_helpers,
};

fn translate_with_options(sql: &str, options: &Pg2SqliteOptions) -> String {
    BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(options)
        .unwrap()
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn default_uuid_generate_v4_function() {
    let result = BothCatalogs::default()
        .sql(
            r#"CREATE EXTENSION "uuid-ossp"; CREATE TABLE t (id TEXT DEFAULT uuid_generate_v4());"#,
        )
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_ok(), "uuid_generate_v4() default should be supported: {result:?}");
}

/// SQLite's `DEFAULT` clause takes a literal, a signed number, a bare keyword,
/// or a *parenthesized* expression: `DEFAULT 1 + 2` and
/// `DEFAULT CAST(x AS TEXT)` are both syntax errors. The older per-shape
/// translation emitted them bare, so every `DEFAULT` shape is checked here by
/// executing the emitted DDL rather than by grepping for the keyword.
///
/// Diesel executes the emitted DDL as SQL text.
#[test]
fn every_default_shape_produces_runnable_ddl() {
    // The temporal defaults read the zone of the request, so the DDL
    // translates under the UTC deployment.
    let ddl = translate_with_options(
        &utc_script(
            "CREATE TABLE defaults (
            id INT PRIMARY KEY,
            literal TEXT DEFAULT 'a',
            signed INT DEFAULT -1,
            parenthesized INT DEFAULT (42),
            arithmetic INT DEFAULT 1 + 2,
            casted TEXT DEFAULT 'hello'::text,
            keyword DATE DEFAULT CURRENT_DATE,
            call TEXT DEFAULT now(),
            boolean BOOLEAN DEFAULT true
         );",
        ),
        &utc_request(),
    );

    let mut conn =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    // The translator leads with a dialect pragma; execute each statement
    // individually.
    for stmt in ddl.split('\n').filter(|s| !s.trim().is_empty()) {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted DDL is not runnable: {e}\n{stmt}"));
    }

    // A bare literal or signed number must stay bare: wrapping is harmless but
    // the assertion pins which forms need parentheses and which do not.
    assert!(ddl.contains("literal TEXT DEFAULT 'a'"), "{ddl}");
    assert!(ddl.contains("signed INTEGER DEFAULT -1"), "{ddl}");
    assert!(ddl.contains("arithmetic INTEGER DEFAULT (1 + 2)"), "{ddl}");
    assert!(ddl.contains("casted TEXT DEFAULT 'hello'"), "{ddl}");
    assert!(ddl.contains("keyword TEXT DEFAULT CURRENT_DATE"), "{ddl}");
    assert!(
        ddl.contains("call TEXT DEFAULT (strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now'))"),
        "{ddl}"
    );
}

#[test]
fn character_set_option_silently_dropped() {
    let output = translate_helpers::translate_default_parserdb(
        "CREATE TABLE t (id INT PRIMARY KEY, col TEXT CHARACTER SET utf8mb4);",
    );
    assert!(!output.contains("CHARACTER SET"), "CHARACTER SET should be dropped, got: {output}");
    assert_stmt_parses_as_sqlite(&output);
}

#[test]
fn comment_option_silently_dropped() {
    let output = translate_helpers::translate_default_parserdb(
        "CREATE TABLE t (id INT PRIMARY KEY, col INT COMMENT 'desc');",
    );
    assert!(!output.contains("COMMENT"), "COMMENT should be dropped, got: {output}");
    assert_stmt_parses_as_sqlite(&output);
}

fn assert_stmt_parses_as_sqlite(sql: &str) {
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    // The translator leads with a dialect pragma; execute each statement
    // individually.
    for stmt in sql.split('\n').filter(|s| !s.trim().is_empty()) {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted statement must run in SQLite: {e}\n{stmt}"));
    }
}
