//! Parity for a full-text search over some of the columns an index covers.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const SCHEMA: &str = r#"
CREATE TABLE pairs (id INT PRIMARY KEY, title TEXT NOT NULL, "Side ""note" TEXT NOT NULL, body TEXT NOT NULL);
CREATE INDEX pairs_search ON pairs
    USING GIN (to_tsvector('english', title || ' ' || "Side ""note" || ' ' || body));
"#;

diesel::table! {
    pairs (id) {
        id -> Integer,
        title -> Text,
        #[sql_name = "Side \"note"]
        note -> Text,
        body -> Text,
    }
}

const QUERIES: [&str; 7] =
    ["secret", "first", "lamp", "first & secret", "first | secret", "first & !secret", "secr:*"];

/// Writes the rows, a word in each column in turn. The diesel is the same
/// either way, but each connection type needs its own copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            let row = |id: i32, title: &'static str, note: &'static str, body: &'static str| {
                (
                    pairs::id.eq(id),
                    pairs::title.eq(title),
                    pairs::note.eq(note),
                    pairs::body.eq(body),
                )
            };
            diesel::insert_into(pairs::table)
                .values(&vec![
                    row(1, "first", "lamp", "secret"),
                    row(2, "secret", "first", "lamp"),
                    row(3, "lamp", "secret", "first"),
                    row(4, "first secret", "kettle", "kettle"),
                ])
                .execute(connection)
                .expect("seed");
        }
    };
}

seed!(seed_postgres, PgConnection);
seed!(seed_sqlite, SqliteConnection);

#[derive(QueryableByName, PartialEq, Eq, Debug)]
struct Found {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
}

#[test]
fn a_search_matches_the_columns_it_names_alone() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL table");
    seed_postgres(postgres.connection());
    let translate = |source: &str| {
        BothCatalogs::default()
            .sql(source)
            .expect("parse")
            .translate_to_sql(&Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("pg2sqlite refused {source}: {error}"))
            .into_vec()
    };
    let mut sqlite = establish_connection();
    for statement in translate(SCHEMA) {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);

    for document in [
        "title",
        r#""Side ""note""#,
        "body",
        "BODY",
        "title || ' ' || body",
        "title || ' ' || title",
        r#"title || ' ' || "Side ""note" || ' ' || body"#,
    ] {
        for query in QUERIES {
            // `@@` and `to_tsquery` have no typed form.
            let search = format!(
                "SELECT id FROM pairs WHERE to_tsvector('english', {document}) \
                 @@ to_tsquery('english', '{query}') ORDER BY id"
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
