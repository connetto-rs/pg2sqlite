//! `%` is the remainder of two numbers on both engines, and is refused over
//! the operands PostgreSQL resolves to another operator. So is `<->` over
//! texts, which SQLite would read as the distance of two vectors.

use diesel::{
    prelude::*,
    sql_types::{Nullable, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite::prelude::*;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const SCHEMA: &str = "
    CREATE EXTENSION pg_trgm;
    CREATE DOMAIN label AS text;
    CREATE DOMAIN short_label AS label;
    CREATE DOMAIN quantity AS int;
    CREATE FUNCTION rest(a int, b int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 % $2';
    CREATE TABLE items (
        id INT PRIMARY KEY, name TEXT, code VARCHAR(20), fixed CHAR(5), tag short_label,
        held quantity, large BIGINT, price NUMERIC(10,2), doc JSONB
    );";

const ROWS: &str = r#"INSERT INTO items VALUES
    (1, 'rhizome', 'rhizome', 'abcde', 'rhizome', 7, 9000000000, 7.25, '{"k": "9"}'),
    (2, '12', '13', '14', '15', -7, -5, -7.25, '{"k": "-4"}'),
    (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);"#;

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = Nullable<Text>)]
    value: Option<String>,
}

fn translated(source: &str) -> Result<Vec<String>, String> {
    BothCatalogs::default()
        .sql(source)
        .and_then(|batch| batch.translate_to_sql(&Pg2SqliteOptions::default()))
        .map(|script| script.into_vec())
        .map_err(|error| error.to_string())
}

#[test]
fn the_remainder_of_two_numbers_agrees() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("apply the schema");
    postgres_harness::apply(postgres.connection(), ROWS).expect("insert the rows");
    let mut sqlite: SqliteConnection = establish_connection();
    let setup = translated(&format!("{SCHEMA}{ROWS}")).expect("translate the schema");
    for statement in &setup {
        // The schema is translator output, a runtime string.
        diesel::sql_query(statement).execute(&mut sqlite).expect("run the schema");
    }
    for value in [
        "id % 2",
        "id % '2'",
        "'5' % id",
        "held % 2",
        "held % id",
        "large % held",
        "(price % 2)::text",
        "id OPERATOR(pg_catalog.%) 2",
        "id % NULL",
        "id::pg_catalog.int4 % 2",
        "length(name) % 2",
        "(doc ->> 'k')::int % 5",
        "id % (SELECT max(i.id) FROM items i)",
        "rest(held, 4)",
    ] {
        let query = format!("SELECT ({value})::text AS value FROM items ORDER BY id;");
        let statements = translated(&format!("{SCHEMA}{ROWS}{query}"))
            .unwrap_or_else(|error| panic!("pg2sqlite refused {value}: {error}"));
        // The queries under test are runtime text no typed DSL carries.
        let expected = diesel::sql_query(&query).load::<Row>(postgres.connection());
        let answered = diesel::sql_query(&statements[setup.len()]).load::<Row>(&mut sqlite);
        let read = |rows: QueryResult<Vec<Row>>| {
            rows.unwrap_or_else(|error| panic!("{value}: {error}"))
                .into_iter()
                .map(|row| row.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(read(answered), read(expected), "{value}");
    }
}

#[test]
fn a_remainder_of_other_types_is_refused() {
    for condition in [
        "name % 'rhyzome'",
        "'rhyzome' % name",
        "name % code",
        "code % 'rhyzome'",
        "fixed % 'rhyzome'",
        "tag % 'rhyzome'",
        "lower(name) % 'rhyzome'",
        "(name || 'a') % 'rhyzome'",
        "(doc ->> 'k') % 'rhyzome'",
        "(doc #>> '{k}') % 'rhyzome'",
        "EXISTS (SELECT 1 FROM (SELECT i.doc AS val FROM items i) c WHERE (val ->> 'k') % 'rhyzome')",
        "name % (SELECT max(i.code) FROM items i)",
        "'rhizome' % 'rhyzome'",
        "name OPERATOR(public.%) 'rhyzome'",
        "name OPERATOR(%) 'rhyzome'",
        "NOT name % 'rhyzome'",
        "name % ANY (ARRAY['rhyzome', 'other'])",
        "name % ALL (ARRAY['rhyzome', 'other'])",
        "name % ANY (SELECT i.code FROM items i)",
        "name % ANY (string_to_array(code, ','))",
    ] {
        let error = translated(&format!("{SCHEMA}SELECT id FROM items WHERE {condition};"))
            .expect_err(condition);
        assert!(
            error.contains('%') && error.contains("no SQLite translation"),
            "{condition}: {error}"
        );
    }
}

/// A server takes no statement with a parameter it is not given, so the
/// translation alone reads these.
#[test]
fn a_remainder_of_untyped_parameters_is_refused() {
    for condition in ["name % $1", "$1 % name", "$1 % $2"] {
        let error = Pg2Sqlite::default()
            .sql(&format!("{SCHEMA}SELECT id FROM items WHERE {condition};"))
            .and_then(|batch| batch.translate_to_sql(&Pg2SqliteOptions::default()))
            .expect_err(condition)
            .to_string();
        assert!(error.contains("no SQLite translation"), "{condition}: {error}");
    }
    Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}SELECT id FROM items WHERE id % $1 = 0;"))
        .and_then(|batch| batch.translate_to_sql(&Pg2SqliteOptions::default()))
        .expect("a parameter beside an integer is an integer");
}

#[test]
fn a_distance_of_texts_is_refused() {
    for distance in [
        "name <-> 'rhyzome'",
        "'rhyzome' <-> name",
        "name <-> code",
        "fixed <-> 'rhyzome'",
        "tag <-> 'rhyzome'",
        "'[1,2]'::text <-> '[1,5]'",
        "'rhizome' <-> 'rhyzome'",
        "(doc ->> 'k') <-> 'rhyzome'",
        "(SELECT max(i.code) FROM items i) <-> 'rhyzome'",
    ] {
        let error = translated(&format!("{SCHEMA}SELECT id FROM items ORDER BY {distance};"))
            .expect_err(distance);
        assert!(error.contains("operator over texts"), "{distance}: {error}");
    }
}
