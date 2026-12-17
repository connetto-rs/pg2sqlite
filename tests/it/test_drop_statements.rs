//! Tests for DROP statement translations (DROP TABLE, DROP VIEW, DROP INDEX,
//! DROP TRIGGER).

use diesel::{Connection, RunQueryDsl, SqliteConnection, connection::SimpleConnection, prelude::*};
use helpers::Count;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, Translator};

use crate::helpers;

diesel::table! {
    /// Test table for users.
    users (id) {
        /// User ID.
        id -> Integer,
        /// User name.
        name -> Nullable<Text>,
    }
}

diesel::table! {
    /// Test table for users with email field.
    users_with_email (id) {
        /// User ID.
        id -> Integer,
        /// User email.
        email -> Text,
    }
}

diesel::table! {
    /// A table a cascading drop takes along with the keys into it.
    parents (id) {
        /// Row ID.
        id -> Integer,
    }
}

diesel::table! {
    /// A table whose key into `parents` a cascading drop of `parents` takes.
    children (id) {
        /// Row ID.
        id -> Integer,
        /// The referenced parent.
        parent -> Nullable<Integer>,
    }
}

diesel::table! {
    /// A table whose key into `children` outlives a cascading drop of `parents`.
    grandchildren (id) {
        /// Row ID.
        id -> Integer,
        /// The referenced child.
        child -> Nullable<Integer>,
    }
}

diesel::table! {
    /// A table with a key into `parents` and one into `others`.
    cousins (id) {
        /// Row ID.
        id -> Integer,
        /// The referenced parent.
        parent -> Nullable<Integer>,
        /// The referenced other.
        other -> Nullable<Integer>,
    }
}

diesel::table! {
    /// Test table for audit log.
    audit_log (id) {
        /// Log entry ID.
        id -> Integer,
        /// Log message.
        message -> Nullable<Text>,
    }
}

diesel::table! {
    /// Test table for other_table.
    other_table (id) {
        /// ID.
        id -> Integer,
    }
}

/// A user record.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct User {
    /// User ID.
    id: i32,
    /// User name.
    name: Option<String>,
}

/// A user record with email.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = users_with_email)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct UserWithEmail {
    /// User ID.
    id: i32,
    /// User email.
    email: String,
}

/// An audit log entry.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = audit_log)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct AuditLogEntry {
    /// Log entry ID.
    id: i32,
    /// Log message.
    message: Option<String>,
}

/// An entry in other_table.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = other_table)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct OtherTableEntry {
    /// ID.
    id: i32,
}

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

/// Helper to check if a view exists in SQLite.
fn view_exists(conn: &mut SqliteConnection, view_name: &str) -> bool {
    let result: Result<Count, _> = diesel::sql_query(format!(
        "SELECT COUNT(*) as count FROM sqlite_master WHERE type='view' AND name='{view_name}'"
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

/// Helper to check if a trigger exists in SQLite.
fn trigger_exists(conn: &mut SqliteConnection, trigger_name: &str) -> bool {
    let result: Result<Count, _> = diesel::sql_query(format!(
        "SELECT COUNT(*) as count FROM sqlite_master WHERE type='trigger' AND name='{trigger_name}'"
    ))
    .get_result(conn);

    result.is_ok_and(|c| c.count > 0)
}

#[test]
fn test_drop_table_translation() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TABLE users;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();
    assert!(drop_str.contains("DROP TABLE"), "Should contain DROP TABLE: {drop_str}");
    assert!(drop_str.contains("users"), "Should contain table name: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute("CREATE TABLE users (id INTEGER PRIMARY KEY);").unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
}

#[test]
fn test_drop_table_if_exists_translation() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TABLE IF EXISTS users;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();
    assert!(drop_str.contains("IF EXISTS"), "Should contain IF EXISTS: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
}

#[test]
fn test_drop_table_if_exists_nonexistent() -> Result<(), Box<dyn std::error::Error>> {
    // Create a minimal setup, then execute DROP TABLE IF EXISTS
    let mut connection = SqliteConnection::establish(":memory:").expect("Failed to connect");

    // Create a table first using DDL (table creation is DDL, not DML)
    diesel::sql_query("CREATE TABLE other_table (id INTEGER PRIMARY KEY)")
        .execute(&mut connection)?;

    // Translate and execute DROP TABLE IF EXISTS for nonexistent table
    let translated = translate_statement("DROP TABLE IF EXISTS nonexistent_table;")?;
    for stmt in &translated {
        diesel::sql_query(&stmt.to_string()).execute(&mut connection)?;
    }

    // Should not error and other_table should still exist
    assert!(table_exists(&mut connection, "other_table"));

    Ok(())
}

#[test]
fn test_drop_table_cascade_stripped() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TABLE users CASCADE;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();
    assert!(!drop_str.contains("CASCADE"), "CASCADE should be stripped: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute("CREATE TABLE users (id INTEGER PRIMARY KEY);").unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
}

#[test]
fn test_drop_table_restrict_stripped() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TABLE users RESTRICT;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();
    assert!(!drop_str.contains("RESTRICT"), "RESTRICT should be stripped: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute("CREATE TABLE users (id INTEGER PRIMARY KEY);").unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
}

#[test]
fn test_drop_table_execution() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = SqliteConnection::establish(":memory:").expect("Failed to connect");

    // Create table directly in SQLite using DDL (table creation is DDL, not
    // DML)
    diesel::sql_query("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
        .execute(&mut connection)?;
    assert!(table_exists(&mut connection, "users"), "Table should exist after CREATE");

    // Translate and execute DROP TABLE
    let translated = translate_statement("DROP TABLE users;")?;
    for stmt in &translated {
        diesel::sql_query(&stmt.to_string()).execute(&mut connection)?;
    }

    assert!(!table_exists(&mut connection, "users"), "Table should not exist after DROP");

    Ok(())
}

#[test]
fn test_drop_view() {
    let sql = "
        CREATE TABLE users (
            id SERIAL PRIMARY KEY,
            name TEXT NOT NULL,
            active BOOLEAN NOT NULL DEFAULT true
        );
        CREATE VIEW active_users AS SELECT * FROM users WHERE active = true;
        DROP VIEW active_users;
    ";

    let mut connection = helpers::apply_translated_ddl(sql, &Pg2SqliteOptions::default());

    assert!(table_exists(&mut connection, "users"), "Table should still exist");
    assert!(!view_exists(&mut connection, "active_users"), "View should not exist after DROP");
}

#[test]
fn test_drop_view_if_exists() {
    let sql = "
        CREATE TABLE users (id SERIAL PRIMARY KEY);
        DROP VIEW IF EXISTS nonexistent_view;
    ";

    // Should not error
    let _connection = helpers::apply_translated_ddl(sql, &Pg2SqliteOptions::default());
}

#[test]
fn test_drop_view_cascade_stripped() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);
        CREATE VIEW all_users AS SELECT * FROM users;
        DROP VIEW all_users CASCADE;
    ";

    let options = Pg2SqliteOptions::default();
    let translated = Pg2Sqlite::default().sql(sql)?.translate(&options)?.into_vec();

    let drop_stmt = translated.iter().find(|s| s.to_string().contains("DROP VIEW")).unwrap();
    let drop_str = drop_stmt.to_string();

    assert!(!drop_str.contains("CASCADE"), "CASCADE should be stripped: {drop_str}");

    let mut connection = helpers::apply_translated_ddl(sql, &Pg2SqliteOptions::default());
    assert!(!view_exists(&mut connection, "all_users"));

    Ok(())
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

#[test]
fn test_drop_index_translation() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP INDEX idx_name;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();
    assert!(drop_str.contains("DROP INDEX"), "Should contain DROP INDEX: {drop_str}");
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);").unwrap();
    conn.batch_execute("CREATE INDEX idx_name ON t (name);").unwrap();
    for stmt in &translated {
        conn.batch_execute(&format!("{stmt};"))
            .unwrap_or_else(|e| panic!("emitted SQL failed: {e}\n{stmt}"));
    }
    Ok(())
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

        DROP TRIGGER log_user_changes ON users;
    ";

    let options = Pg2SqliteOptions::default();
    let translated = Pg2Sqlite::default().sql(sql)?.translate(&options)?.into_vec();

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
fn test_drop_trigger_if_exists() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TRIGGER IF EXISTS nonexistent_trigger ON users;")?;

    assert_eq!(translated.len(), 1);
    let drop_str = translated[0].to_string();

    // Should contain IF EXISTS
    assert!(drop_str.contains("IF EXISTS"), "IF EXISTS should be preserved: {drop_str}");
    // Should not contain ON table_name
    assert!(!drop_str.contains(" ON "), "ON table should be stripped: {drop_str}");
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
fn test_drop_trigger_execution() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = SqliteConnection::establish(":memory:").expect("Failed to connect");

    // Create tables directly in SQLite using DDL (table creation is DDL, not
    // DML)
    diesel::sql_query("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
        .execute(&mut connection)?;
    diesel::sql_query("CREATE TABLE audit_log (id INTEGER PRIMARY KEY, message TEXT)")
        .execute(&mut connection)?;

    // Create a trigger directly in SQLite using DDL (trigger creation is DDL,
    // not DML)
    diesel::sql_query(
        "CREATE TRIGGER log_user_insert AFTER INSERT ON users \
         BEGIN INSERT INTO audit_log (message) VALUES ('user added'); END",
    )
    .execute(&mut connection)?;

    assert!(trigger_exists(&mut connection, "log_user_insert"), "Trigger should exist");

    // Translate and execute DROP TRIGGER (PostgreSQL syntax)
    let translated = translate_statement("DROP TRIGGER log_user_insert ON users;")?;
    for stmt in &translated {
        diesel::sql_query(&stmt.to_string()).execute(&mut connection)?;
    }

    assert!(
        !trigger_exists(&mut connection, "log_user_insert"),
        "Trigger should not exist after DROP"
    );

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

/// Without `CASCADE` the schema has to be empty, so there is nothing in the
/// SQLite output to remove and the statement is dropped.
#[test]
fn drop_schema_without_cascade_produces_no_output() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP SCHEMA my_schema;")?;
    assert!(translated.is_empty(), "an empty schema has nothing to drop in SQLite");
    Ok(())
}

/// `DROP DATABASE` deletes everything, and a SQLite database is the file
/// itself. Inverted from `test_drop_database_ignored`.
#[test]
fn drop_database_is_rejected() {
    let error = translate_statement("DROP DATABASE my_database;")
        .expect_err("DROP DATABASE must be reported");
    assert!(
        error.to_string().contains("DROP DATABASE my_database"),
        "expected the error to name the statement, got {error}"
    );
}

/// A cascading `DROP FOREIGN TABLE` also deletes the views over the table,
/// which reach the output.
#[test]
fn drop_foreign_table_cascade_is_rejected() {
    let error = translate_statement("DROP FOREIGN TABLE remote_users CASCADE;")
        .expect_err("a cascading DROP FOREIGN TABLE must be reported");
    assert!(
        error.to_string().contains("DROP FOREIGN TABLE remote_users CASCADE"),
        "expected the error to name the statement, got {error}"
    );
}

#[test]
fn test_drop_sequence_ignored() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP SEQUENCE my_sequence;")?;
    assert!(translated.is_empty(), "DROP SEQUENCE should produce no output");
    Ok(())
}

#[test]
fn test_drop_type_ignored() -> Result<(), Box<dyn std::error::Error>> {
    let translated = translate_statement("DROP TYPE my_custom_type;")?;
    assert!(translated.is_empty(), "DROP TYPE should produce no output");
    Ok(())
}

/// Snapshot test for DROP statement translations.
#[test]
fn test_drop_statements_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let statements = vec![
        "DROP TABLE users;",
        "DROP TABLE IF EXISTS users;",
        "DROP TABLE users CASCADE;",
        "DROP VIEW my_view;",
        "DROP VIEW IF EXISTS my_view;",
        "DROP VIEW my_view RESTRICT;",
        "DROP INDEX idx_name;",
        "DROP INDEX IF EXISTS idx_name;",
    ];

    let mut translated_all = Vec::new();
    for sql in statements {
        let translated = translate_statement(sql)?;
        for stmt in translated {
            translated_all.push(stmt.to_string());
        }
    }

    let translated_sql = translated_all.join("\n");

    insta::assert_snapshot!("drop_statements", translated_sql);

    Ok(())
}

/// Snapshot test for DROP TRIGGER translations.
#[test]
fn test_drop_trigger_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let statements = vec![
        "DROP TRIGGER my_trigger ON my_table;",
        "DROP TRIGGER IF EXISTS my_trigger ON my_table;",
        "DROP TRIGGER my_trigger ON my_table CASCADE;",
    ];

    let mut translated_all = Vec::new();
    for sql in statements {
        let translated = translate_statement(sql)?;
        for stmt in translated {
            translated_all.push(stmt.to_string());
        }
    }

    let translated_sql = translated_all.join("\n");

    insta::assert_snapshot!("drop_trigger", translated_sql);

    Ok(())
}

/// The translation of `source` applied to a SQLite connection with foreign
/// keys on.
fn cascade_replica(source: &str) -> SqliteConnection {
    let statements = Pg2Sqlite::default()
        .sql(source)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    connection.batch_execute("PRAGMA foreign_keys = ON;").unwrap();
    for statement in &statements {
        connection
            .batch_execute(statement)
            .unwrap_or_else(|error| panic!("{source}\n{error}\n{statement}"));
    }
    connection
}

/// `DROP TABLE ... CASCADE` takes the foreign keys of other tables into the
/// table and keeps those tables with their rows, whatever the key does on
/// delete.
#[test]
fn drop_table_cascade_takes_the_keys_into_it() {
    for action in ["", "ON DELETE CASCADE", "ON DELETE SET NULL", "DEFERRABLE INITIALLY DEFERRED"] {
        for later in ["", "CREATE TABLE parents (id INT PRIMARY KEY);"] {
            let mut connection = cascade_replica(&format!(
                "CREATE TABLE parents (id INT PRIMARY KEY);
                 CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id) \
                 {action});
                 INSERT INTO parents VALUES (1);
                 INSERT INTO children VALUES (2, 1);
                 DROP TABLE parents CASCADE;
                 {later}"
            ));
            diesel::insert_into(children::table)
                .values((children::id.eq(3), children::parent.eq(999)))
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{action} {later}: {error}"));
            let rows: Vec<(i32, Option<i32>)> =
                children::table.order(children::id).load(&mut connection).unwrap();
            assert_eq!(rows, [(2, Some(1)), (3, Some(999))], "{action} {later}");
        }
    }
}

/// The table losing its key keeps its indexes and the keys into it.
#[test]
fn drop_table_cascade_keeps_the_rest_of_the_referencing_table() {
    let mut connection = cascade_replica(
        "CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id));
         CREATE UNIQUE INDEX children_parent ON children (parent);
         CREATE TABLE grandchildren (id INT PRIMARY KEY, child INT REFERENCES children(id));
         INSERT INTO parents VALUES (1);
         INSERT INTO children VALUES (2, 1);
         INSERT INTO grandchildren VALUES (3, 2);
         DROP TABLE parents CASCADE;",
    );
    diesel::insert_into(children::table)
        .values((children::id.eq(4), children::parent.eq(1)))
        .execute(&mut connection)
        .expect_err("the unique index outlives the drop");
    diesel::insert_into(grandchildren::table)
        .values((grandchildren::id.eq(5), grandchildren::child.eq(999)))
        .execute(&mut connection)
        .expect_err("the key into children outlives the drop");
    let rows: Vec<(i32, Option<i32>)> =
        grandchildren::table.order(grandchildren::id).load(&mut connection).unwrap();
    assert_eq!(rows, [(3, Some(2))]);
}

/// A drop of both sides of a key drops the referencing table first.
#[test]
fn drop_table_cascade_of_both_sides_of_a_key() {
    let connection = &mut cascade_replica(
        "CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id));
         CREATE TABLE others (id INT PRIMARY KEY);
         INSERT INTO parents VALUES (1);
         INSERT INTO children VALUES (2, 1);
         DROP TABLE others, parents, children CASCADE;",
    );
    children::table.count().get_result::<i64>(connection).expect_err("children is dropped");
}

/// A drop translated in a later session, against the schema an earlier one
/// built, takes the keys into the table as well.
#[test]
fn drop_table_cascade_in_a_later_session() {
    let schema = "CREATE TABLE parents (id INT PRIMARY KEY);
                  CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id));
                  CREATE UNIQUE INDEX children_parent ON children (parent);";
    let mut connection = cascade_replica(schema);
    diesel::insert_into(parents::table).values(parents::id.eq(1)).execute(&mut connection).unwrap();
    diesel::insert_into(children::table)
        .values((children::id.eq(2), children::parent.eq(1)))
        .execute(&mut connection)
        .unwrap();
    let initial = Pg2Sqlite::default().sql(schema).unwrap().build_schema().unwrap();
    for statement in Pg2Sqlite::default()
        .sql("DROP TABLE parents CASCADE;")
        .unwrap()
        .translate_to_sql_with_schema(&initial, &Pg2SqliteOptions::default())
        .unwrap()
        .into_vec()
    {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    diesel::insert_into(children::table)
        .values((children::id.eq(3), children::parent.eq(999)))
        .execute(&mut connection)
        .unwrap();
    diesel::insert_into(children::table)
        .values((children::id.eq(4), children::parent.eq(1)))
        .execute(&mut connection)
        .expect_err("the unique index outlives the drop");
}

/// The translation of `source` for the acting role `app`, applied to a
/// SQLite connection.
fn app_replica(source: &str) -> SqliteConnection {
    let statements = Pg2Sqlite::default()
        .sql(source)
        .unwrap()
        .translate_to_sql(
            &Pg2SqliteOptions::default()
                .with_rls_audit_table_name("rls_audit")
                .with_deployment(helpers::deployment::deployment(["app"], []))
                .with_acting_role("app"),
        )
        .unwrap()
        .into_vec();
    let mut connection = helpers::establish_connection();
    for statement in &statements {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// A later policy changing how the referencing table keeps its other keys
/// rebuilds it without the dropped key.
#[test]
fn drop_table_cascade_before_a_policy_on_another_referenced_table() {
    let mut connection = app_replica(
        "CREATE ROLE app;
         CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE others (id INT PRIMARY KEY);
         CREATE TABLE cousins (id INT PRIMARY KEY, parent INT, other INT REFERENCES others(id), \
         CONSTRAINT cousins_parent FOREIGN KEY (parent) REFERENCES parents (id));
         GRANT ALL ON parents, others, cousins TO app;
         INSERT INTO parents VALUES (1);
         INSERT INTO others VALUES (1);
         INSERT INTO cousins VALUES (2, 1, 1);
         DROP TABLE parents CASCADE;
         ALTER TABLE others ENABLE ROW LEVEL SECURITY;
         CREATE POLICY visible ON others USING (id > 0);",
    );
    diesel::insert_into(cousins::table)
        .values((cousins::id.eq(3), cousins::parent.eq(999), cousins::other.eq(1)))
        .execute(&mut connection)
        .unwrap();
    let rows: Vec<(i32, Option<i32>, Option<i32>)> =
        cousins::table.order(cousins::id).load(&mut connection).unwrap();
    assert_eq!(rows, [(2, Some(1), Some(1)), (3, Some(999), Some(1))]);
}

/// A referencing table under row-level security keeps its policies through the
/// rebuild.
#[test]
fn drop_table_cascade_rebuilds_a_table_under_row_level_security() {
    let mut connection = app_replica(
        "CREATE ROLE app;
         CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id));
         ALTER TABLE children ENABLE ROW LEVEL SECURITY;
         CREATE POLICY small ON children USING (true) WITH CHECK (id < 100);
         GRANT ALL ON parents, children TO app;
         DROP TABLE parents CASCADE;",
    );
    diesel::insert_into(children::table)
        .values((children::id.eq(3), children::parent.eq(999)))
        .execute(&mut connection)
        .unwrap();
    diesel::insert_into(children::table)
        .values((children::id.eq(100), children::parent.eq(999)))
        .execute(&mut connection)
        .expect_err("the policy outlives the rebuild");
    let rows: Vec<(i32, Option<i32>)> =
        children::table.order(children::id).load(&mut connection).unwrap();
    assert_eq!(rows, [(3, Some(999))]);
}

/// A referencing table the acting role cannot read stays off the replica.
#[test]
fn drop_table_cascade_leaves_a_referencing_table_off_the_replica_alone() {
    let mut connection = app_replica(
        "CREATE ROLE app;
         CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id));
         GRANT ALL ON parents TO app;
         DROP TABLE parents CASCADE;",
    );
    children::table.count().get_result::<i64>(&mut connection).expect_err("children is off");
}

/// Inside a transaction SQLite keeps foreign keys on, so the rebuild of a table
/// another key references is refused.
#[test]
fn drop_table_cascade_in_a_transaction_refuses_a_referenced_rebuild() {
    let error = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE parents (id INT PRIMARY KEY);
             CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents(id));
             CREATE TABLE grandchildren (id INT PRIMARY KEY, child INT REFERENCES children(id));
             BEGIN;
             DROP TABLE parents CASCADE;
             COMMIT;",
        )
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains("grandchildren"), "{error}");
}

/// A function dropped with `CASCADE` while a view calls it is refused, naming
/// the view, since SQLite would keep the view.
#[test]
fn a_function_cascade_taking_a_view_is_refused() {
    let error = Pg2Sqlite::default()
        .sql(
            "CREATE FUNCTION f() RETURNS INT LANGUAGE sql IMMUTABLE AS $$ SELECT 1 $$;
             CREATE VIEW v AS SELECT f() AS one;
             DROP FUNCTION f() CASCADE;",
        )
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains("`v`"), "{error}");
}
