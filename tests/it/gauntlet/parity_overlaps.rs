//! Parity for `OVERLAPS` over every order of its ends, `NULL` ones included.

use diesel::{
    prelude::*,
    sql_types::{Integer, Nullable, Text},
    sqlite::SqliteConnection,
};

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{utc_request, utc_script},
    establish_connection, postgres as postgres_harness,
};

#[derive(QueryableByName, Debug, PartialEq, Eq)]
struct Row {
    #[diesel(sql_type = Integer)]
    id: i32,
    #[diesel(sql_type = Nullable<Text>)]
    answer: Option<String>,
}

/// A table of four ends of `kind`, holding every choice of four among NULL and
/// `values`.
fn spans(kind: &str, values: [&str; 3]) -> String {
    let ends: Vec<String> = core::iter::once("NULL".to_owned())
        .chain(values.iter().map(|value| format!("'{value}'")))
        .collect();
    let mut rows = Vec::new();
    for a in &ends {
        for b in &ends {
            for c in &ends {
                for d in &ends {
                    rows.push(format!("({}, {a}, {b}, {c}, {d})", rows.len()));
                }
            }
        }
    }
    format!(
        "CREATE TABLE spans (id INTEGER PRIMARY KEY, a {kind}, b {kind}, c {kind}, d {kind});
         INSERT INTO spans VALUES {};",
        rows.join(", ")
    )
}

fn translated(source: &str) -> Result<Vec<String>, String> {
    BothCatalogs::default()
        .sql(&utc_script(source))
        .and_then(|batch| batch.translate(&utc_request()))
        .map(|script| script.into_vec().iter().map(ToString::to_string).collect())
        .map_err(|error| error.to_string())
}

/// Asserts each of `tests` answers the same on both engines over every row of
/// `schema`.
fn assert_parity(schema: &str, tests: &[&str]) {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), schema).expect("apply the schema");
    let mut sqlite: SqliteConnection = establish_connection();
    let setup = translated(schema).expect("translate the schema");
    for statement in &setup {
        // The schema is translator output, a runtime string.
        diesel::sql_query(statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    for test in tests {
        let query = format!("SELECT id, CAST({test} AS TEXT) AS answer FROM spans ORDER BY id");
        // OVERLAPS is absent from diesel's DSL.
        let expected: Vec<Row> = diesel::sql_query(&query)
            .load(postgres.connection())
            .unwrap_or_else(|error| panic!("{test}: {error}"));
        let mut statements = translated(&format!("{schema}{query};"))
            .unwrap_or_else(|error| panic!("{test}: {error}"));
        let statement = statements.pop().expect("the translated query");
        let answered: Vec<Row> = diesel::sql_query(&statement)
            .load(&mut sqlite)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        assert_eq!(answered, expected, "{test}\n{statement}");
    }
}

#[test]
fn timestamps_overlap_as_in_postgresql() {
    assert_parity(
        &spans("TIMESTAMP", ["2024-01-01 10:00:00", "2024-01-01 10:00:00.5", "infinity"]),
        &[
            "((a, b) OVERLAPS (c, d))",
            "(NOT (a, b) OVERLAPS (c, d))",
            "((a, INTERVAL '1 hour') OVERLAPS (c, d))",
            "((a, INTERVAL '-1 hour') OVERLAPS (c, INTERVAL '1 day'))",
            "((a, b) OVERLAPS ('2024-01-01', '2024-01-01 10:00:00.2'))",
            "((a, b) OVERLAPS (DATE '2024-01-01', d))",
            "((a, b) OVERLAPS (c, TIMESTAMPTZ '2024-01-01 10:00:00+00'))",
            "((date_trunc('day', a), b) OVERLAPS (c, d))",
        ],
    );
}

#[test]
fn dates_times_and_zoned_timestamps_overlap_as_in_postgresql() {
    assert_parity(
        &spans("DATE", ["2024-01-01", "2024-01-02", "2024-02-01"]),
        &["((a, b) OVERLAPS (c, d))", "((a, INTERVAL '1 day') OVERLAPS (c, d))"],
    );
    assert_parity(
        &spans(
            "TIMESTAMPTZ",
            ["2024-01-01 10:00:00+00", "2024-01-01 12:00:00+01", "2024-01-01 10:00:00.5+00"],
        ),
        &["((a, b) OVERLAPS (c, d))", "((a, b) OVERLAPS (c, INTERVAL '1 hour'))"],
    );
    assert_parity(
        &spans("TIME", ["10:00:00", "10:00:00.5", "23:30:00"]),
        &["((a, b) OVERLAPS (c, d))", "((a, INTERVAL '1 hour') OVERLAPS (c, d))"],
    );
}

/// An aggregate ranges over the rows of its own query, and a `CHECK` takes no
/// subquery.
#[test]
fn overlaps_holds_where_no_subquery_may_stand() {
    let schema = "CREATE TABLE spans (id INTEGER PRIMARY KEY, a DATE, b DATE, \
                  CHECK ((a, b) OVERLAPS (DATE '2024-01-01', DATE '2024-02-01')));";
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), schema).expect("apply the schema");
    let mut sqlite: SqliteConnection = establish_connection();
    let setup = translated(schema).expect("translate the schema");
    for statement in &setup {
        // The schema is translator output, a runtime string.
        diesel::sql_query(statement).execute(&mut sqlite).expect(statement);
    }
    for row in [
        "(1, '2024-01-10', '2024-01-05')",
        "(2, '2024-02-01', '2024-03-01')",
        "(3, NULL, '2024-05-01')",
        "(4, NULL, NULL)",
    ] {
        let insert = format!("INSERT INTO spans VALUES {row}");
        let accepted = postgres_harness::apply(postgres.connection(), &insert).is_ok();
        // Both engines hold a date as this text, so one statement serves both.
        let taken = diesel::sql_query(&insert).execute(&mut sqlite);
        assert_eq!(taken.is_ok(), accepted, "{row}: {taken:?}");
    }
    let query = "SELECT 1 AS id, CAST((min(a), max(b)) OVERLAPS (DATE '2024-01-06', DATE \
                 '2024-01-07') AS TEXT) AS answer FROM spans";
    let expected: Vec<Row> =
        diesel::sql_query(query).load(postgres.connection()).expect("PostgreSQL answers");
    let statement =
        translated(&format!("{schema}{query};")).expect("translate").pop().expect("the query");
    let answered: Vec<Row> = diesel::sql_query(&statement).load(&mut sqlite).expect(&statement);
    assert_eq!(answered, expected, "{statement}");
}

#[test]
fn overlaps_without_a_sqlite_form_is_refused() {
    let table = "CREATE TABLE spans (id INTEGER PRIMARY KEY, z TIMETZ, d DATE);";
    for (test, reason) in [
        ("(z, z) OVERLAPS (z, z)", "own offset"),
        ("(d, d) OVERLAPS (d, clock_timestamp())", "read"),
    ] {
        let refusal = translated(&format!("{table}SELECT {test} FROM spans;")).expect_err(test);
        assert!(refusal.contains(reason), "{test}: {refusal}");
    }
}

/// PostgreSQL refuses these too, so only the parsed schema is asked.
#[test]
fn overlaps_over_ends_that_are_no_period_is_refused() {
    let table = "CREATE TABLE spans (id INTEGER PRIMARY KEY, t TEXT, d DATE, h TIME);";
    for (test, reason) in [
        ("(t, t) OVERLAPS (d, d)", "the type of t"),
        ("(d, d) OVERLAPS (h, h)", "in common"),
        ("('a', 'b') OVERLAPS (NULL, NULL)", "in common"),
        ("(d, d, d) OVERLAPS (d, d)", "two ends"),
        ("d OVERLAPS (d, d)", "written as a pair"),
    ] {
        let refusal = BothCatalogs::default()
            .sql(&utc_script(&format!("{table}SELECT {test} FROM spans;")))
            .and_then(|batch| batch.batch().translate(&utc_request()))
            .expect_err(test)
            .to_string();
        assert!(refusal.contains(reason), "{test}: {refusal}");
    }
}
