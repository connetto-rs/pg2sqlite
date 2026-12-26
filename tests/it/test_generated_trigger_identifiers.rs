//! Regression tests for trigger identifiers built through direct AST
//! construction.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

#[test]
fn fts5_generated_trigger_sql_handles_quoted_identifiers() {
    let sql = r#"
        CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            title TEXT NOT NULL,
            "body-text" TEXT NOT NULL
        );

        CREATE INDEX idx_docs_fts ON docs
            USING GIN (to_tsvector('english', title || ' ' || "body-text"));
    "#;

    let result = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_ok(), "Translation should succeed for quoted FTS5 identifiers");

    let translated = result.unwrap().into_iter().map(|stmt| stmt.to_string()).collect::<Vec<_>>();
    assert!(
        translated.iter().any(|sql| sql.contains("CREATE TRIGGER idx_docs_fts_fts_ai")),
        "Expected generated FTS5 trigger in translated SQL"
    );
    // Execute all translated statements to verify the output is valid SQLite.
    {
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        for stmt in &translated {
            conn.batch_execute(&format!("{stmt};")).expect("translated SQL must execute in SQLite");
        }
    }
}
