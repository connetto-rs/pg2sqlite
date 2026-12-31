//! Parity for a full-text search over a table whose columns an outer join
//! fills with `NULL`.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

/// `d` keyed by its rowid and `k` by two columns, neither text taking `NULL`.
const SCHEMA: &str = "
CREATE TABLE d (id INT PRIMARY KEY, a TEXT NOT NULL);
CREATE TABLE k (area TEXT, id INT, a TEXT NOT NULL, PRIMARY KEY (area, id));
CREATE TABLE e (id INT PRIMARY KEY, found INT NOT NULL);
CREATE INDEX d_s ON d USING GIN (to_tsvector('simple', a));
CREATE INDEX k_s ON k USING GIN (to_tsvector('simple', a));
CREATE VIEW padded_d AS SELECT e.id AS eid, s.* FROM e LEFT JOIN d s ON s.id = e.id;
CREATE VIEW padded_k AS SELECT e.id AS eid, s.* FROM e LEFT JOIN k s ON s.id = e.id;
";

diesel::table! {
    d (id) {
        id -> Integer,
        a -> Text,
    }
}

diesel::table! {
    k (area, id) {
        area -> Text,
        id -> Integer,
        a -> Text,
    }
}

diesel::table! {
    e (id) {
        id -> Integer,
        found -> Integer,
    }
}

/// Writes the rows, one of `e` matching no other. The diesel is the same
/// either way, but each connection type needs its own copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            for (id, a) in [(1, "hen"), (2, "fox"), (4, "owl")] {
                diesel::insert_into(d::table)
                    .values((d::id.eq(id), d::a.eq(a)))
                    .execute(connection)
                    .expect("seed d");
                diesel::insert_into(k::table)
                    .values((k::area.eq("north"), k::id.eq(id), k::a.eq(a)))
                    .execute(connection)
                    .expect("seed k");
            }
            for id in 1..=3 {
                diesel::insert_into(e::table)
                    .values((e::id.eq(id), e::found.eq(0)))
                    .execute(connection)
                    .expect("seed e");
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

/// The queries, over `table` as the searched one, for a word a row holds and
/// for one none does.
fn queries(table: &str) -> Vec<String> {
    let mut queries = Vec::new();
    for text in ["fox", "cat", "!fox"] {
        let search = |column: &str| {
            format!("(to_tsvector('simple', {column}) @@ to_tsquery('simple', '{text}'))")
        };
        let (qualified, bare) = (search("s.a"), search("a"));
        let left = format!("SELECT e.id FROM e LEFT JOIN {table} s ON s.id = e.id");
        queries.extend([
            format!("{left} WHERE {qualified} ORDER BY 1"),
            format!("{left} WHERE NOT {qualified} ORDER BY 1"),
            format!("{left} WHERE NOT {bare} ORDER BY 1"),
            format!("{left} WHERE {qualified} IS NULL ORDER BY 1"),
            format!("{left} WHERE {qualified} = false ORDER BY 1"),
            format!("{left} WHERE NOT {qualified} OR e.id = 3 ORDER BY 1"),
            format!("{left} AND NOT {qualified} ORDER BY 1"),
            format!(
                "SELECT CASE WHEN {qualified} IS NULL THEN 2 WHEN {qualified} THEN 1 ELSE 0 END \
                 AS id FROM e LEFT JOIN {table} s ON s.id = e.id ORDER BY e.id"
            ),
            format!(
                "SELECT e.id FROM {table} s RIGHT JOIN e ON s.id = e.id WHERE NOT {qualified} \
                 ORDER BY 1"
            ),
            format!(
                "SELECT coalesce(e.id, s.id) AS id FROM {table} s FULL JOIN e ON s.id = e.id \
                 WHERE NOT {qualified} ORDER BY 1"
            ),
            format!(
                "SELECT e.id FROM e LEFT JOIN (e AS f JOIN {table} s ON s.id = f.id) \
                 ON s.id = e.id WHERE NOT {qualified} ORDER BY 1"
            ),
            format!(
                "SELECT e.id FROM e JOIN (e AS f LEFT JOIN {table} s ON s.id = f.id) \
                 ON f.id = e.id WHERE NOT {qualified} ORDER BY 1"
            ),
            format!(
                "{left} WHERE NOT {qualified} UNION ALL SELECT f.id FROM e AS f WHERE f.id = 2 \
                 ORDER BY 1"
            ),
            // The searched table is the side no join fills.
            format!(
                "SELECT s.id FROM {table} s LEFT JOIN e ON s.id = e.id WHERE NOT {qualified} \
                 ORDER BY 1"
            ),
            format!(
                "{left} WHERE EXISTS (SELECT 1 FROM e AS f WHERE f.id = e.id AND NOT \
                 {qualified}) ORDER BY 1"
            ),
        ]);
        let padded = format!("SELECT e.id AS eid, s.* FROM e LEFT JOIN {table} s ON s.id = e.id");
        for (with, from) in [
            (String::new(), format!("({padded}) s")),
            (format!("WITH c AS ({padded}) "), "c s".to_owned()),
            // A name of the searched table that reads something else.
            (format!("WITH {table} AS ({padded}) "), format!("{table} s")),
            (String::new(), format!("padded_{table} s")),
            (String::new(), format!("(SELECT * FROM padded_{table}) s")),
        ] {
            queries.extend([
                format!("{with}SELECT s.eid AS id FROM {from} WHERE NOT {qualified} ORDER BY 1"),
                format!("{with}SELECT s.eid AS id FROM {from} WHERE {qualified} ORDER BY 1"),
                format!(
                    "{with}SELECT s.eid AS id FROM {from} WHERE {qualified} IS NULL ORDER BY 1"
                ),
            ]);
        }
    }
    queries
}

#[test]
fn a_search_over_a_row_an_outer_join_fills_answers_null() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL tables");
    seed_postgres(postgres.connection());

    let queries = [queries("d"), queries("k")].concat();
    let update = "UPDATE e SET found = 1 FROM e AS f LEFT JOIN d ON d.id = f.id \
                  WHERE f.id = e.id AND NOT (to_tsvector('simple', d.a) @@ to_tsquery('simple', 'fox'))";
    let delete = "DELETE FROM e USING e AS f LEFT JOIN d ON d.id = f.id \
                  WHERE f.id = e.id AND NOT (to_tsvector('simple', d.a) @@ to_tsquery('simple', 'cat'))";
    // One batch, since each one reads a server's catalog of its own.
    let mut statements = BothCatalogs::default()
        .sql(&format!("{SCHEMA}{};\n{update};\n{delete};", queries.join(";\n")))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("the queries translate")
        .into_vec();
    let translated_delete = statements.pop().expect("the delete is emitted");
    let translated_update = statements.pop().expect("the update is emitted");
    let translations = statements.split_off(statements.len() - queries.len());
    let mut sqlite = establish_connection();
    for statement in statements {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);

    let mut mismatches = Vec::new();
    for (query, translated) in queries.iter().zip(translations) {
        // `@@` and the search functions have no typed form.
        let expected = diesel::sql_query(query)
            .load::<Found>(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {query}: {error}"));
        let actual = diesel::sql_query(&translated).load::<Found>(&mut sqlite);
        if !matches!(&actual, Ok(actual) if *actual == expected) {
            mismatches.push(format!(
                "{query}\n  postgres: {expected:?}\n  sqlite:   {actual:?}\n  {translated}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));

    diesel::sql_query(update).execute(postgres.connection()).expect("PostgreSQL updates");
    diesel::sql_query(&translated_update)
        .execute(&mut sqlite)
        .unwrap_or_else(|error| panic!("SQLite refused {translated_update}: {error}"));
    let found = e::table.filter(e::found.eq(1)).select(e::id).order(e::id);
    let expected = found.load::<i32>(postgres.connection()).expect("read PostgreSQL");
    assert_eq!(expected, [1]);
    assert_eq!(found.load::<i32>(&mut sqlite).expect("read SQLite"), expected);

    diesel::sql_query(delete).execute(postgres.connection()).expect("PostgreSQL deletes");
    diesel::sql_query(&translated_delete)
        .execute(&mut sqlite)
        .unwrap_or_else(|error| panic!("SQLite refused {translated_delete}: {error}"));
    let left = e::table.select(e::id).order(e::id);
    let expected = left.load::<i32>(postgres.connection()).expect("read PostgreSQL");
    assert_eq!(expected, [3]);
    assert_eq!(left.load::<i32>(&mut sqlite).expect("read SQLite"), expected);
}
