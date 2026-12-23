//! Tests for schema-qualified PostgreSQL object names being normalized for
//! SQLite output.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlparser::ast::Statement;

use crate::helpers::catalogs::BothCatalogs;

fn translate(sql: &str) -> Result<Vec<Statement>, Box<dyn std::error::Error>> {
    let translated =
        BothCatalogs::default().sql(sql)?.translate(&Pg2SqliteOptions::default())?.into_vec();
    Ok(translated)
}

fn translated_sql(sql: &str) -> String {
    translate(sql)
        .expect("translation should succeed")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Translates `pg_sql` and executes every emitted statement against an
/// in-memory SQLite connection to verify the output is valid SQLite.
fn execute_as_sqlite(pg_sql: &str) {
    let stmts = translate(pg_sql).expect("translation should succeed");
    let mut conn = SqliteConnection::establish(":memory:").expect("open in-memory SQLite");
    for stmt in &stmts {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("translated SQL failed in SQLite: {e}\nSQL: {stmt}"));
    }
}

#[test]
fn non_public_schema_qualified_index_target_is_rejected() {
    let err = Pg2Sqlite::default()
        .sql(
            "
            CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
            CREATE INDEX idx_users_name ON my_custom_app.users(name);
            ",
        )
        .expect("sql should parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("non-public schema-qualified index target should be rejected");

    let refused = err.postgres_error().unwrap_or_else(|| panic!("{err:?}"));
    assert_eq!(
        (refused.sqlstate(), refused.message()),
        (sqlstate::pg::INVALID_SCHEMA_NAME, r#"schema "my_custom_app" does not exist"#)
    );
}

#[test]
fn non_public_schema_qualified_index_target_is_unqualified_when_schema_resolves() {
    let output = translated_sql(
        "
        CREATE SCHEMA IF NOT EXISTS my_custom_app;
        CREATE TABLE my_custom_app.users (id INT PRIMARY KEY, name TEXT);
        CREATE INDEX idx_users_name ON my_custom_app.users(name);
        ",
    );
    assert!(
        output.contains("CREATE INDEX idx_users_name ON users"),
        "expected schema-qualified index target to translate when schema resolves, got: {output}"
    );
    assert!(
        !output.contains("my_custom_app."),
        "schema qualifier should be removed for SQLite, got: {output}"
    );
    execute_as_sqlite(
        "
        CREATE SCHEMA IF NOT EXISTS my_custom_app;
        CREATE TABLE my_custom_app.users (id INT PRIMARY KEY, name TEXT);
        CREATE INDEX idx_users_name ON my_custom_app.users(name);
        ",
    );
}

#[test]
fn non_public_schema_qualified_trigger_target_is_unqualified_when_schema_resolves() {
    let output = translated_sql(
        "
        CREATE SCHEMA IF NOT EXISTS my_custom_app;
        CREATE TABLE my_custom_app.docs (id INT PRIMARY KEY, name TEXT);
        CREATE FUNCTION docs_trigger_fn() RETURNS trigger AS $$
        BEGIN
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER docs_ai
        AFTER INSERT ON my_custom_app.docs
        FOR EACH ROW
        EXECUTE FUNCTION docs_trigger_fn();
        ",
    );
    assert!(
        output.contains("CREATE TRIGGER docs_ai"),
        "expected trigger translation to succeed, got: {output}"
    );
    assert!(
        !output.contains("my_custom_app."),
        "schema qualifier should be removed for SQLite, got: {output}"
    );
    execute_as_sqlite(
        "
        CREATE SCHEMA IF NOT EXISTS my_custom_app;
        CREATE TABLE my_custom_app.docs (id INT PRIMARY KEY, name TEXT);
        CREATE FUNCTION docs_trigger_fn() RETURNS trigger AS $$
        BEGIN
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER docs_ai
        AFTER INSERT ON my_custom_app.docs
        FOR EACH ROW
        EXECUTE FUNCTION docs_trigger_fn();
        ",
    );
}

#[test]
fn create_view_non_public_schema_name_is_unqualified_when_schema_resolves() {
    let output = translated_sql(
        "
        CREATE SCHEMA IF NOT EXISTS my_custom_app;
        CREATE TABLE my_custom_app.users (id INT PRIMARY KEY, name TEXT);
        CREATE VIEW my_custom_app.active_users AS SELECT id FROM my_custom_app.users;
        ",
    );
    assert!(
        output.contains("CREATE VIEW active_users AS SELECT users.id AS id FROM users"),
        "expected schema-qualified view + source to be unqualified in output, got: {output}"
    );
    execute_as_sqlite(
        "
        CREATE SCHEMA IF NOT EXISTS my_custom_app;
        CREATE TABLE my_custom_app.users (id INT PRIMARY KEY, name TEXT);
        CREATE VIEW my_custom_app.active_users AS SELECT id FROM my_custom_app.users;
        ",
    );
}

/// Applies every translated statement, inserts one row into `docs` so the
/// trigger fires, and answers `query` against what the body left behind.
fn audit_after_one_insert(pg_sql: &str, query: &str) -> i64 {
    let translated = translate(pg_sql).expect("translation should succeed");
    let mut conn = SqliteConnection::establish(":memory:").expect("open in-memory SQLite");
    for statement in &translated {
        conn.batch_execute(&format!("{statement};"))
            .unwrap_or_else(|e| panic!("translated SQL failed in SQLite: {e}\nSQL: {statement}"));
    }
    conn.batch_execute("INSERT INTO docs (id) VALUES (1);")
        .expect("insert should fire the trigger");
    crate::helpers::raw_query::query_value(&mut conn, query, []).expect("query should succeed")
}

/// Applies every translated statement, inserts one row into `docs`, and
/// reports how many rows the trigger body appended to `audit`.
fn rows_audited_after_one_insert(pg_sql: &str) -> i64 {
    audit_after_one_insert(pg_sql, "SELECT COUNT(*) FROM audit")
}

/// A quoted qualifier is case sensitive on both sides, so the schema the
/// function was declared in has to be matched exactly.
#[test]
fn quoted_schema_qualified_trigger_function_body_is_found() {
    let sql = r#"
        CREATE SCHEMA "MyApp";
        CREATE TABLE docs (id INT PRIMARY KEY);
        CREATE TABLE audit (doc INT);
        CREATE FUNCTION "MyApp".log_doc() RETURNS trigger AS $$
        BEGIN
            INSERT INTO audit (doc) VALUES (NEW.id);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER docs_ai
        AFTER INSERT ON docs
        FOR EACH ROW
        EXECUTE FUNCTION "MyApp".log_doc();
    "#;
    assert_eq!(rows_audited_after_one_insert(sql), 1);
}

/// SQLite refuses a qualified table name on any of `INSERT`, `UPDATE` and
/// `DELETE` inside a trigger body at `CREATE TRIGGER` time, so each of the
/// three has to lose the qualifier like every other emitted statement.
#[test]
fn schema_qualified_write_inside_a_trigger_body_is_unqualified() {
    let sql = r#"
        CREATE SCHEMA app;
        CREATE TABLE docs (id INT PRIMARY KEY);
        CREATE TABLE app.audit (doc INT);
        CREATE FUNCTION log_doc() RETURNS trigger AS $$
        BEGIN
            INSERT INTO app.audit (doc) VALUES (NEW.id);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER docs_ai
        AFTER INSERT ON docs
        FOR EACH ROW
        EXECUTE FUNCTION log_doc();
    "#;
    assert_eq!(rows_audited_after_one_insert(sql), 1);
}
