//! Parity for a full-text search over a table with several full-text indexes.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

/// `notes` is keyed by the FTS5 rowid and `papers` through a keys table. One
/// index of each takes the name PostgreSQL gives it.
const SCHEMA: &str = "
CREATE TABLE notes (id INT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE TABLE papers (slug TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE INDEX notes_whole ON notes USING GIN (to_tsvector('english', title || ' ' || body));
CREATE INDEX notes_title ON notes USING GIN (to_tsvector('english', title));
CREATE INDEX ON notes USING GIN (to_tsvector('english', body));
CREATE INDEX papers_title ON papers USING GIN (to_tsvector('english', title));
CREATE INDEX ON papers USING GIN (to_tsvector('english', body));
";

diesel::table! {
    notes (id) {
        id -> Integer,
        title -> Text,
        body -> Text,
    }
}

diesel::table! {
    papers (slug) {
        slug -> Text,
        title -> Text,
        body -> Text,
    }
}

/// Inserts, rewrites, moves and deletes rows. The diesel is the same either
/// way, but each connection type needs its own copy.
macro_rules! writes {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            let texts = [
                (1, "garden", "lamp"),
                (2, "lamp", "garden"),
                (3, "kettle", "garden lamp"),
                (4, "garden", "garden"),
            ];
            for (id, title, body) in texts {
                diesel::insert_into(notes::table)
                    .values((notes::id.eq(id), notes::title.eq(title), notes::body.eq(body)))
                    .execute(connection)
                    .expect("insert a note");
                diesel::insert_into(papers::table)
                    .values((
                        papers::slug.eq(id.to_string()),
                        papers::title.eq(title),
                        papers::body.eq(body),
                    ))
                    .execute(connection)
                    .expect("insert a paper");
            }
            diesel::update(notes::table.find(1))
                .set(notes::title.eq("kettle"))
                .execute(connection)
                .expect("rewrite a note");
            diesel::update(papers::table.find("1"))
                .set((papers::slug.eq("9"), papers::title.eq("kettle")))
                .execute(connection)
                .expect("move a paper");
            diesel::delete(notes::table.find(4)).execute(connection).expect("delete a note");
            diesel::delete(papers::table.find("4")).execute(connection).expect("delete a paper");
        }
    };
}

writes!(write_postgres, PgConnection);
writes!(write_sqlite, SqliteConnection);

#[derive(QueryableByName, PartialEq, Eq, Debug)]
struct Found {
    #[diesel(sql_type = diesel::sql_types::Text)]
    key: String,
}

fn translate(source: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {source}: {error}"))
        .into_vec()
}

#[test]
fn every_full_text_index_of_a_table_answers_as_postgresql_does() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL tables");
    write_postgres(postgres.connection());
    let mut sqlite = establish_connection();
    for statement in translate(SCHEMA) {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    write_sqlite(&mut sqlite);

    for (table, key, documents) in [
        ("notes", "id", &["title", "body", "title || ' ' || body"][..]),
        ("papers", "slug", &["title", "body"][..]),
    ] {
        for document in documents {
            for query in ["garden", "lamp", "kettle | lamp"] {
                // `@@` and `to_tsquery` have no typed form.
                let search = format!(
                    "SELECT CAST({key} AS TEXT) AS key FROM {table} \
                     WHERE to_tsvector('english', {document}) @@ to_tsquery('english', '{query}') \
                     ORDER BY {key}"
                );
                let expected = diesel::sql_query(&search)
                    .load::<Found>(postgres.connection())
                    .unwrap_or_else(|error| panic!("PostgreSQL refused {search}: {error}"));
                let translated =
                    translate(&format!("{SCHEMA}{search};")).pop().expect("the search is emitted");
                let actual = diesel::sql_query(&translated)
                    .load::<Found>(&mut sqlite)
                    .unwrap_or_else(|error| panic!("SQLite refused {translated}: {error}"));
                assert_eq!(actual, expected, "{search}\n{translated}");
            }
        }
    }
}
