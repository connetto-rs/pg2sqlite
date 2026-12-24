//! Queries and row writes translated over a server catalog held in memory.

use diesel::{prelude::*, sql_types::Integer};
use pg_diesel::PgDieselDatabase;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{
    establish_connection,
    postgres::{ServerDatabase, apply},
};

const TABLES: &str = "
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT,
    active BOOLEAN,
    updated_at TIMESTAMPTZ
);
CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total NUMERIC(10, 2));
";

/// The catalog of [`TABLES`], read from a server released before this
/// returns.
fn held_catalog() -> PgDieselDatabase {
    let mut database = ServerDatabase::empty();
    apply(database.connection(), TABLES).expect("the tables are created");
    database.catalog(["public"])
}

#[test]
fn queries_and_row_writes_translate_alike_over_a_held_server_catalog() {
    let options = Pg2SqliteOptions::default();
    let parsed = Pg2Sqlite::default()
        .sql(TABLES)
        .and_then(|tables| tables.build_schema())
        .expect("the tables parse");
    let held = held_catalog();
    for sql in [
        "WITH active_users AS (SELECT id, name FROM users WHERE active = true) \
         SELECT * FROM active_users WHERE name LIKE 'A%'",
        "SELECT u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id",
        "INSERT INTO users (id, name) VALUES (1, 'Alice') \
         ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name",
        "UPDATE users SET updated_at = NOW() WHERE id = 1",
        "DELETE FROM orders WHERE user_id IN (SELECT id FROM users WHERE active = false)",
        "SET standard_conforming_strings = on; SELECT id FROM users",
        "BEGIN; DELETE FROM orders",
    ] {
        let batch = Pg2Sqlite::default().sql(sql).expect("the batch parses");
        let report = batch.translate_with_report_and_schema(&held, &options).expect(sql);
        assert_eq!(
            batch.translate_with_report_and_schema(&parsed, &options).expect(sql),
            report,
            "{sql}"
        );
        assert_eq!(
            batch.translate_with_schema(&held, &options).expect(sql),
            report.script,
            "{sql}"
        );
        assert_eq!(
            batch.translate_to_sql_with_schema(&held, &options).expect(sql),
            report.script.map(|statement| statement.to_string()),
            "{sql}"
        );
    }
}

/// The held catalog resolves names on the search path it was read under, so
/// a batch moving the path would reach the wrong tables.
#[test]
fn a_search_path_change_over_a_held_server_catalog_is_refused() {
    let error = Pg2Sqlite::default()
        .sql("SET search_path TO other; SELECT id FROM users")
        .expect("the batch parses")
        .translate_with_schema(&held_catalog(), &Pg2SqliteOptions::default())
        .expect_err("the path change is refused")
        .to_string();
    assert!(error.contains("`SET search_path TO other` is refused"), "{error}");
}

const DOCUMENTS: &str = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL, extra TEXT);
CREATE INDEX notes_search ON notes USING GIN (to_tsvector('english', title || ' ' || body));
CREATE INDEX notes_extra ON notes (extra);
CREATE TABLE memos (area TEXT, number INTEGER, body TEXT, PRIMARY KEY (area, number));
CREATE INDEX memos_search ON memos USING GIST (to_tsvector('english', lower(body)));
";

#[derive(QueryableByName)]
struct Found {
    #[diesel(sql_type = Integer)]
    id: i32,
}

#[test]
fn a_search_finds_the_index_the_schema_holds() {
    let options = Pg2SqliteOptions::default();
    let documents = Pg2Sqlite::default().sql(DOCUMENTS).expect("the tables parse");
    let parsed = documents.build_schema().expect("the tables build");
    let mut database = ServerDatabase::empty();
    apply(database.connection(), DOCUMENTS).expect("the tables are created");
    let held = database.catalog(["public"]);
    let mut sqlite = establish_connection();
    for statement in documents.translate(&options).expect("the tables translate").into_vec() {
        // Translator output, which has no typed form.
        diesel::sql_query(statement.to_string()).execute(&mut sqlite).expect("SQLite takes it");
    }
    for rows in [
        "INSERT INTO notes (id, title, body) VALUES (1, 'secret', 'plain'), (2, 'plain', 'plain')",
        "INSERT INTO memos VALUES ('north', 1, 'plain'), ('south', 2, 'Secret')",
    ] {
        diesel::sql_query(rows).execute(&mut sqlite).expect("the rows are written");
    }
    let translate = |sql: &str| {
        let batch = Pg2Sqlite::default().sql(sql).expect("the search parses");
        let translated = batch.translate_to_sql_with_schema(&held, &options);
        assert_eq!(
            batch
                .translate_to_sql_with_schema(&parsed, &options)
                .map_err(|error| error.to_string()),
            translated.as_ref().map(Clone::clone).map_err(ToString::to_string),
            "{sql}"
        );
        translated
    };
    for (sql, expected) in [
        (
            "SELECT id FROM notes \
             WHERE to_tsvector('english', title || ' ' || body) @@ to_tsquery('english', 'secret')",
            1,
        ),
        (
            "SELECT number AS id FROM memos \
             WHERE to_tsvector('english', lower(body)) @@ to_tsquery('english', 'secret')",
            2,
        ),
    ] {
        let search = translate(sql).expect(sql).into_vec().pop().expect("the search is emitted");
        let found = diesel::sql_query(&search).load::<Found>(&mut sqlite).expect("the search runs");
        assert_eq!(found.iter().map(|row| row.id).collect::<Vec<_>>(), [expected], "{search}");
    }
    let error = translate(
        "SELECT id FROM notes \
         WHERE to_tsvector('english', extra) @@ to_tsquery('english', 'secret')",
    )
    .expect_err("the index over `extra` holds no words")
    .to_string();
    assert!(error.contains("is not declared"), "{error}");
}
