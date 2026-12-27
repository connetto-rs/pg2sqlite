//! Translations of `DROP INDEX`, `DROP TRIGGER` and the `DROP` statements
//! dropped from the output or rejected.

use diesel::{Connection, RunQueryDsl, SqliteConnection, connection::SimpleConnection};
use helpers::Count;
use pg2sqlite::prelude::{Pg2SqliteOptions, Translator};

use crate::{helpers, helpers::catalogs::BothCatalogs};

/// Helper to create an empty schema for direct translation tests.
fn empty_schema() -> Result<sql_traits::structs::ParserDB, sql_traits::errors::Error> {
    sql_traits::structs::ParserDB::from_statements(vec![], "test".to_string())
}

/// Helper to translate a single statement directly without full schema
/// validation.
fn translate_statement(
    sql: &str,
) -> Result<Vec<sqlparser::ast::Statement>, Box<dyn std::error::Error>> {
    let options = Pg2SqliteOptions::default();
    let statements =
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql)?;

    let schema = empty_schema()?;
    let mut result = Vec::new();
    for stmt in statements {
        let translated = stmt.translate(&schema, &options)?;
        result.extend(translated);
    }
    Ok(result)
}

/// Helper to check if a table exists in SQLite.
fn table_exists(conn: &mut SqliteConnection, table_name: &str) -> bool {
    let result: Result<Count, _> = diesel::sql_query(format!(
        "SELECT COUNT(*) as count FROM sqlite_master WHERE type='table' AND name='{table_name}'"
    ))
    .get_result(conn);

    result.is_ok_and(|c| c.count > 0)
}

/// Helper to check if an index exists in SQLite.
fn index_exists(conn: &mut SqliteConnection, index_name: &str) -> bool {
    let result: Result<Count, _> = diesel::sql_query(format!(
        "SELECT COUNT(*) as count FROM sqlite_master WHERE type='index' AND name='{index_name}'"
    ))
    .get_result(conn);

    result.is_ok_and(|c| c.count > 0)
}

#[test]
fn test_drop_index() {
    let sql = "
        CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT NOT NULL);
        CREATE INDEX idx_users_email ON users (email);
        DROP INDEX idx_users_email;
    ";

    let mut connection = helpers::apply_translated_ddl(sql, &Pg2SqliteOptions::default());

    assert!(table_exists(&mut connection, "users"), "Table should still exist");
    assert!(!index_exists(&mut connection, "idx_users_email"), "Index should not exist after DROP");
}

#[test]
fn test_drop_index_if_exists() {
    let sql = "
        CREATE TABLE users (id SERIAL PRIMARY KEY);
        DROP INDEX IF EXISTS nonexistent_index;
    ";

    // Should not error
    let _connection = helpers::apply_translated_ddl(sql, &Pg2SqliteOptions::default());
}

/// SQLite's DROP TRIGGER takes no `ON <table>`, so the clause has to be
/// stripped.
#[test]
fn test_drop_trigger_translation() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);
        CREATE TABLE audit_log (id SERIAL PRIMARY KEY, message TEXT);

        CREATE OR REPLACE FUNCTION log_changes() RETURNS TRIGGER LANGUAGE plpgsql AS $$
        BEGIN
            INSERT INTO audit_log (message) VALUES ('change');
            RETURN NEW;
        END;
        $$;

        CREATE TRIGGER log_user_changes
        AFTER INSERT ON users
        FOR EACH ROW EXECUTE FUNCTION log_changes();

        INSERT INTO users (name) VALUES ('Ada');

        DROP TRIGGER log_user_changes ON users;
    ";

    let options = Pg2SqliteOptions::default();
    let translated = BothCatalogs::default().sql(sql)?.translate(&options)?.into_vec();

    // Find the DROP TRIGGER statement
    let drop_stmt = translated.iter().find(|s| s.to_string().contains("DROP TRIGGER"));

    assert!(drop_stmt.is_some(), "DROP TRIGGER should be in translated output");

    let drop_str = drop_stmt.unwrap().to_string();

    // SQLite DROP TRIGGER syntax doesn't include ON table_name
    assert!(!drop_str.contains(" ON "), "ON table_name should be stripped for SQLite: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
}

#[test]
fn test_drop_trigger_cascade_stripped() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TRIGGER my_trigger ON my_table CASCADE;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();

    assert!(!drop_str.contains("CASCADE"), "CASCADE should be stripped: {drop_str}");
    assert!(!drop_str.contains(" ON "), "ON table should be stripped: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute("CREATE TABLE my_table (id INTEGER PRIMARY KEY);").unwrap();
    conn.batch_execute("CREATE TRIGGER my_trigger AFTER INSERT ON my_table BEGIN SELECT 1; END;")
        .unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
}

#[test]
fn test_drop_role_ignored() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP ROLE some_role;")?;
    assert!(translated.is_empty(), "DROP ROLE should produce no output");
    Ok(())
}

/// A cascading `DROP SCHEMA` deletes every table in the schema, so it cannot be
/// dropped quietly. Inverted from `test_drop_schema_ignored`, which pinned the
/// silent drop.
#[test]
fn drop_schema_cascade_is_rejected() {
    let error = translate_statement("DROP SCHEMA my_schema CASCADE;")
        .expect_err("a cascading DROP SCHEMA must be reported");
    assert!(
        error.to_string().contains("DROP SCHEMA my_schema CASCADE"),
        "expected the error to name the statement, got {error}"
    );
}
