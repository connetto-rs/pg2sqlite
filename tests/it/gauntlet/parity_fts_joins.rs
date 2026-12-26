//! Parity for a full-text search in a query whose other tables have a column
//! named like the searched table's key.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const SCHEMA: &str = "
CREATE TABLE d (id INT PRIMARY KEY, a TEXT);
CREATE TABLE e (id INT PRIMARY KEY, d_id INT, c TEXT);
CREATE TABLE k (area TEXT, id INT, t TEXT, PRIMARY KEY (area, id));
CREATE INDEX d_s ON d USING GIN (to_tsvector('simple', a));
CREATE INDEX k_s ON k USING GIN (to_tsvector('simple', t));
";

diesel::table! {
    d (id) {
        id -> Integer,
        a -> Text,
    }
}

diesel::table! {
    e (id) {
        id -> Integer,
        d_id -> Integer,
        c -> Text,
    }
}

diesel::table! {
    k (area, id) {
        area -> Text,
        id -> Integer,
        t -> Text,
    }
}

/// Writes the rows, the matching row of `d` paired with another key of `e`.
/// The diesel is the same either way, but each connection type needs its own
/// copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            diesel::insert_into(d::table)
                .values(&vec![
                    (d::id.eq(1), d::a.eq("quick fox")),
                    (d::id.eq(2), d::a.eq("slow hen")),
                    (d::id.eq(3), d::a.eq("old fox")),
                ])
                .execute(connection)
                .expect("seed d");
            diesel::insert_into(e::table)
                .values(&vec![
                    (e::id.eq(1), e::d_id.eq(2), e::c.eq("north")),
                    (e::id.eq(2), e::d_id.eq(1), e::c.eq("south")),
                ])
                .execute(connection)
                .expect("seed e");
            diesel::insert_into(k::table)
                .values(&vec![
                    (k::area.eq("north"), k::id.eq(1), k::t.eq("hen")),
                    (k::area.eq("south"), k::id.eq(1), k::t.eq("fox")),
                ])
                .execute(connection)
                .expect("seed k");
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

#[test]
fn a_search_in_a_join_reads_the_key_of_the_searched_table() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL tables");
    seed_postgres(postgres.connection());
    let mut sqlite = establish_connection();
    for statement in translate(SCHEMA).expect("the schema translates") {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);

    let fox =
        |column: &str| format!("to_tsvector('simple', {column}) @@ to_tsquery('simple', 'fox')");
    let mut mismatches = Vec::new();
    for search in [
        format!("SELECT d.id FROM d WHERE {} ORDER BY 1", fox("a")),
        format!("SELECT d.id FROM d JOIN e ON d.id = e.id WHERE {} ORDER BY 1", fox("a")),
        format!("SELECT e.id FROM e JOIN d ON d.id = e.d_id WHERE {} ORDER BY 1", fox("a")),
        format!("SELECT e.id FROM e JOIN d AS \"D x\" ON e.d_id = \"D x\".id AND {}", fox("a")),
        format!("SELECT d.id FROM d JOIN e USING (id) WHERE {} ORDER BY 1", fox("a")),
        format!("SELECT d.id FROM e RIGHT JOIN d USING (id) WHERE {} ORDER BY 1", fox("a")),
        format!("SELECT e.id FROM e JOIN k ON k.area = e.c WHERE {} ORDER BY 1", fox("t")),
        format!("SELECT d.id FROM d JOIN e ON d.id = e.id WHERE {} ORDER BY 1", fox("d.a")),
        "SELECT e.id FROM e JOIN d ON d.id = e.d_id \
         WHERE to_tsvector('simple', a) @@ to_tsquery('simple', '!hen')"
            .to_owned(),
        // `id` alone reads the key of `e` inside the subquery.
        format!(
            "SELECT d.id FROM d WHERE EXISTS (SELECT 1 FROM e WHERE e.d_id = d.id AND {}) \
             ORDER BY 1",
            fox("a")
        ),
        format!(
            "SELECT e.id FROM e WHERE d_id IN (SELECT id FROM d WHERE {}) ORDER BY 1",
            fox("a")
        ),
    ] {
        // `@@` and the search functions have no typed form.
        let expected = diesel::sql_query(&search)
            .load::<Found>(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {search}: {error}"));
        assert!(!expected.is_empty(), "{search} should find a row");
        let answer = translate(&format!("{SCHEMA}{search};")).map(|mut statements| {
            let translated = statements.pop().expect("the search is emitted");
            (diesel::sql_query(&translated).load::<Found>(&mut sqlite), translated)
        });
        if !matches!(&answer, Ok((Ok(actual), _)) if *actual == expected) {
            mismatches.push(format!("{search}\n  postgres: {expected:?}\n  sqlite:   {answer:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn a_search_whose_table_name_is_taken_by_a_nearer_table_is_refused() {
    let refusal = translate(&format!(
        "{SCHEMA}SELECT d.id FROM d WHERE EXISTS (SELECT 1 FROM e AS d \
         WHERE to_tsvector('simple', a) @@ to_tsquery('simple', 'fox'));"
    ))
    .expect_err("no name reaches the key of the searched table")
    .to_string();
    assert!(refusal.contains("alias"), "{refusal}");
}
