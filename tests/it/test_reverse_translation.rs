//! Tests for reverse translation (SQLite → PostgreSQL) and roundtrip scenarios.

use pg2sqlite::{options::Pg2SqliteOptions, pg2sqlite::Pg2Sqlite};
use sqlparser::{
    dialect::{PostgreSqlDialect, SQLiteDialect},
    parser::Parser,
};

/// Helper to create a translator with schema from PostgreSQL DDL.
fn setup_translator(pg_ddl: &str) -> Pg2Sqlite {
    Pg2Sqlite::default().sql(pg_ddl).expect("Failed to parse PostgreSQL DDL")
}

/// Helper to parse SQLite SQL.
fn parse_sqlite(sql: &str) -> Vec<sqlparser::ast::Statement> {
    Parser::parse_sql(&SQLiteDialect {}, sql).expect("Failed to parse SQLite SQL")
}

mod errors {
    use pg2sqlite::errors::Error;

    use super::*;

    #[test]
    fn test_table_not_found_in_schema() {
        let pg_ddl = "CREATE TABLE users (id UUID PRIMARY KEY, name TEXT);";
        let translator = setup_translator(pg_ddl);
        let schema = translator.build_schema().unwrap();
        let options = Pg2SqliteOptions::default();

        // Try to INSERT OR REPLACE into a table that doesn't exist in schema
        let sqlite_sql = "INSERT OR REPLACE INTO nonexistent (id, name) VALUES ('abc', 'Alice')";
        let result = translator.reverse_sql(sqlite_sql, &schema, &options);

        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            Error::TableNotFoundInSchema { table_name } => {
                assert_eq!(table_name, "nonexistent");
            }
            other => panic!("Expected TableNotFoundInSchema, got: {other:?}"),
        }
    }

    #[test]
    fn test_missing_partial_primary_key_in_composite_upsert() {
        let pg_ddl = "CREATE TABLE user_roles (user_id UUID, role_id UUID, granted_at TIMESTAMP, PRIMARY KEY (user_id, role_id));";
        let translator = setup_translator(pg_ddl);
        let schema = translator.build_schema().unwrap();
        let options = Pg2SqliteOptions::default();

        // INSERT OR REPLACE with only one of the composite PK columns
        let sqlite_sql =
            "INSERT OR REPLACE INTO user_roles (user_id, granted_at) VALUES ('u1', '2024-01-01')";
        let result = translator.reverse_sql(sqlite_sql, &schema, &options);

        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            Error::MissingPrimaryKeyInUpsert { table_name, pk_columns, insert_columns } => {
                assert_eq!(table_name, "user_roles");
                assert!(pk_columns.contains(&"role_id".to_string()));
                assert!(!insert_columns.contains(&"role_id".to_string()));
            }
            other => panic!("Expected MissingPrimaryKeyInUpsert, got: {other:?}"),
        }
    }

    #[test]
    fn test_insert_or_replace_with_three_part_table_name_errors() {
        let pg_ddl = "CREATE TABLE users (id UUID PRIMARY KEY, name TEXT, email TEXT);";
        let translator = setup_translator(pg_ddl);
        let schema = translator.build_schema().unwrap();
        let options = Pg2SqliteOptions::default();

        let sqlite_sql = "INSERT OR REPLACE INTO catalog.public.users (id, name, email) VALUES ('abc', 'Alice', 'a@b.com')";
        let result = translator.reverse_sql(sqlite_sql, &schema, &options);

        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            Error::UnsupportedSchemaQualification { object_name, reason } => {
                assert_eq!(object_name, "catalog.public.users");
                assert!(reason.contains("more than two parts"), "unexpected reason: {reason}");
            }
            other => panic!("Expected UnsupportedSchemaQualification, got: {other:?}"),
        }
    }

    #[test]
    fn test_unsupported_reverse_statement_create_table() {
        let pg_ddl = "CREATE TABLE users (id UUID PRIMARY KEY, name TEXT);";
        let translator = setup_translator(pg_ddl);
        let schema = translator.build_schema().unwrap();
        let options = Pg2SqliteOptions::default();

        // Try to reverse translate a DDL statement
        let sqlite_stmts = parse_sqlite("CREATE TABLE foo (id INTEGER PRIMARY KEY)");
        let result = translator.reverse_translate(&sqlite_stmts[0], &schema, &options);

        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            Error::UnsupportedReverseStatement { .. } => {
                // Statement type format varies, just check we got the right
                // error type
            }
            other => panic!("Expected UnsupportedReverseStatement, got: {other:?}"),
        }
    }
}

mod vector_functions {
    use super::*;

    #[test]
    fn reverse_vector_calls_restore_operators_and_casts() {
        let translator =
            setup_translator("CREATE TABLE embeddings (id UUID PRIMARY KEY, vec VECTOR(3));");
        let schema = translator.build_schema().unwrap();
        let options = Pg2SqliteOptions::default();
        for (name, input, expected, forbidden) in &[
            (
                "l2",
                "SELECT id FROM embeddings ORDER BY vec_distance_L2(vec, '[1,2,3]')",
                "<->",
                "vec_distance_L2",
            ),
            (
                "cosine",
                "SELECT id FROM embeddings ORDER BY vec_distance_cosine(vec, '[1,2,3]')",
                "<=>",
                "vec_distance_cosine",
            ),
            ("cast", "SELECT vec_f32('[1,2,3]') FROM embeddings", "::vector", "vec_f32"),
        ] {
            let statements = translator
                .reverse_sql(input, &schema, &options)
                .unwrap_or_else(|error| panic!("{name} {error}"));
            assert_eq!(statements.len(), 1, "{name}");
            let output = statements[0].to_string();
            assert!(output.contains(*expected), "{name} {output}");
            assert!(!output.contains(*forbidden), "{name} {output}");
            Parser::parse_sql(&PostgreSqlDialect {}, &output)
                .unwrap_or_else(|error| panic!("{name} {error} {output}"));
        }
    }
}
