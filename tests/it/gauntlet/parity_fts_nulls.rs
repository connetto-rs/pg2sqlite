//! Parity for a full-text search over a document holding a `NULL` column,
//! which PostgreSQL answers `NULL`.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const SCHEMA: &str = "
CREATE TABLE d (id INT PRIMARY KEY, a TEXT, b TEXT, n TEXT NOT NULL);
CREATE TABLE k (area TEXT, id INT, a TEXT, b TEXT, PRIMARY KEY (area, id));
CREATE INDEX d_s ON d USING GIN (to_tsvector('simple', a || ' ' || b || ' ' || n));
CREATE INDEX k_s ON k USING GIN (to_tsvector('simple', a || ' ' || b));
";

diesel::table! {
    d (id) {
        id -> Integer,
        a -> Nullable<Text>,
        b -> Nullable<Text>,
        n -> Text,
    }
}

diesel::table! {
    k (area, id) {
        area -> Text,
        id -> Integer,
        a -> Nullable<Text>,
        b -> Nullable<Text>,
    }
}

/// Writes the rows. The diesel is the same either way, but each connection
/// type needs its own copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            let rows = [
                (1, Some("fox"), Some("hen")),
                (2, Some("fox"), None),
                (3, None, Some("fox")),
                (4, Some("hen"), None),
                (5, Some("hen"), Some("owl")),
                (6, None, None),
            ];
            for (id, a, b) in rows {
                diesel::insert_into(d::table)
                    .values((d::id.eq(id), d::a.eq(a), d::b.eq(b), d::n.eq("cat")))
                    .execute(connection)
                    .expect("seed d");
                diesel::insert_into(k::table)
                    .values((k::area.eq("north"), k::id.eq(id), k::a.eq(a), k::b.eq(b)))
                    .execute(connection)
                    .expect("seed k");
            }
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

fn translate(source: &str) -> Result<Vec<String>, Error> {
    Ok(BothCatalogs::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())?
        .into_vec())
}

fn searchable() -> SqliteConnection {
    let mut sqlite = establish_connection();
    for statement in translate(SCHEMA).expect("the schema translates") {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);
    sqlite
}

fn last_translated(statement: &str) -> Result<String, Error> {
    Ok(translate(&format!("{SCHEMA}{statement};"))?.pop().expect("the statement is emitted"))
}

/// A search for `fox` over `document`.
fn fox(document: &str) -> String {
    format!("to_tsvector('simple', {document}) @@ to_tsquery('simple', 'fox')")
}

#[test]
fn a_search_over_a_null_column_answers_null() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL tables");
    seed_postgres(postgres.connection());
    let mut sqlite = searchable();

    let (both, one, set) = (fox("a || ' ' || b"), fox("a"), fox("n"));
    let mut mismatches = Vec::new();
    for query in [
        // As a filter.
        format!("SELECT id FROM d WHERE {both} ORDER BY id"),
        format!("SELECT id FROM k WHERE {both} ORDER BY id"),
        format!("SELECT id FROM d WHERE {one} ORDER BY id"),
        format!("SELECT id FROM d WHERE {both} OR id = 4 ORDER BY id"),
        format!("SELECT id FROM d WHERE ({both}) AND id < 4 ORDER BY id"),
        format!(
            "SELECT k.id FROM k JOIN d ON d.id = k.id AND {} ORDER BY 1",
            fox("d.a || ' ' || d.b")
        ),
        // Where NULL and false part.
        format!("SELECT id FROM d WHERE NOT ({both}) ORDER BY id"),
        format!("SELECT id FROM k WHERE NOT ({both}) ORDER BY id"),
        format!("SELECT id FROM d WHERE NOT ({one}) ORDER BY id"),
        format!("SELECT id FROM d WHERE NOT ({set}) ORDER BY id"),
        format!("SELECT id FROM d WHERE NOT ({both} AND id > 0) ORDER BY id"),
        format!("SELECT id FROM d WHERE ({both}) IS NULL ORDER BY id"),
        format!("SELECT id FROM d WHERE ({both}) = (id > 4) ORDER BY id"),
        format!("SELECT CASE WHEN ({both}) IS NULL THEN 1 ELSE 0 END AS id FROM d ORDER BY d.id"),
    ] {
        // `@@` and the search functions have no typed form.
        let expected = diesel::sql_query(&query)
            .load::<Found>(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {query}: {error}"));
        let answer = last_translated(&query).map(|translated| {
            (diesel::sql_query(&translated).load::<Found>(&mut sqlite), translated)
        });
        if !matches!(&answer, Ok((Ok(actual), _)) if *actual == expected) {
            mismatches.push(format!("{query}\n  postgres: {expected:?}\n  sqlite:   {answer:?}"));
        }
    }

    for write in
        [format!("UPDATE d SET n = 'found' WHERE {both}"), format!("DELETE FROM d WHERE {both}")]
    {
        let expected = diesel::sql_query(&write)
            .execute(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {write}: {error}"));
        let translated = last_translated(&write).expect("the write translates");
        diesel::sql_query(&translated)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {translated}: {error}"));
        assert_eq!(expected, 1, "{write}");
        let rows = |changed: &str| format!("SELECT id FROM d WHERE {changed} ORDER BY id");
        let state = rows("n = 'cat'");
        let kept = diesel::sql_query(&state).load::<Found>(postgres.connection()).expect("read");
        let actual = diesel::sql_query(&state).load::<Found>(&mut sqlite).expect("read");
        if actual != kept {
            mismatches.push(format!("{write}\n  postgres: {kept:?}\n  sqlite:   {actual:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn a_search_that_filters_rows_finds_them_by_key() {
    #[derive(QueryableByName)]
    struct Step {
        #[diesel(sql_type = diesel::sql_types::Text)]
        detail: String,
    }
    let mut sqlite = searchable();
    let query = format!("SELECT id FROM d WHERE {}", fox("a || ' ' || b"));
    let translated = last_translated(&query).expect("the search translates");
    // EXPLAIN has no typed form.
    let plan: Vec<String> = diesel::sql_query(format!("EXPLAIN QUERY PLAN {translated}"))
        .load::<Step>(&mut sqlite)
        .expect("explain")
        .into_iter()
        .map(|step| step.detail)
        .collect();
    assert!(plan.iter().any(|step| step.starts_with("SEARCH d ")), "{translated}\n{plan:?}");
}
