//! A statement naming a temporary table without a schema writes the table
//! `pg_temp` holds, which PostgreSQL searches before any other schema, so the
//! table's columns, defaults and types shape the write as they would for a
//! permanent one. The expected rows are PostgreSQL 18's.

use diesel::connection::SimpleConnection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

#[test]
fn pg_temp_qualified_missing_relation_does_not_use_a_permanent_table() {
    for statement in [
        "SELECT id FROM pg_temp.scratch;",
        "INSERT INTO pg_temp.scratch VALUES (1);",
        "UPDATE pg_temp.scratch SET id = 2;",
        "DELETE FROM pg_temp.scratch;",
    ] {
        let translated = Pg2Sqlite::default()
            .sql(&format!("CREATE TABLE scratch (id INTEGER); {statement}"))
            .expect("parse")
            .translate_to_sql(&Pg2SqliteOptions::default());
        match translated {
            Ok(statements) => {
                let mut connection = crate::helpers::establish_connection();
                let error = connection
                    .batch_execute(&statements.into_vec().join(";\n"))
                    .expect_err("a missing temporary relation must not use the permanent table");
                assert!(error.to_string().contains("no such table: temp.scratch"), "{error}");
            }
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains("scratch")
                        && (message.contains("not found") || message.contains("does not exist")),
                    "{message}"
                );
            }
        }
    }
}
