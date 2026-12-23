//! Tests for DISTINCT ON rewrite to ROW_NUMBER window function.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

#[test]
fn distinct_on_wildcard_stays_unsupported() {
    let sql = "
        CREATE TABLE events (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL,
            ts INTEGER NOT NULL
        );
        SELECT DISTINCT ON (user_id) * FROM events ORDER BY user_id, ts DESC;
    ";

    let result = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_err(), "Wildcard DISTINCT ON should remain unsupported");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("DISTINCT ON") && err.contains("projection"),
        "Expected explicit DISTINCT ON projection error, got: {err}"
    );
}

/// One reading per sensor, so the rewrite has something to discriminate.
const READINGS: &str = "
    CREATE TABLE readings (sensor TEXT NOT NULL, value INTEGER NOT NULL, ts TIMESTAMP NOT NULL);
    INSERT INTO readings VALUES
        ('a', 100, '2024-01-01'), ('a', 300, '2024-01-03'),
        ('b', 200, '2024-01-02'), ('b',  50, '2024-01-01');
";

#[derive(Debug, QueryableByName, PartialEq, Eq)]
struct Latest {
    #[diesel(sql_type = diesel::sql_types::Text)]
    sensor: String,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    reading: i32,
}

/// Translates `query` against `READINGS`, applies everything but the query, and
/// returns its rows. The emitted SQL is the artifact under test, so it is
/// applied as generated text.
fn latest_per_sensor(query: &str) -> Result<Vec<Latest>, Box<dyn std::error::Error>> {
    let options = Pg2SqliteOptions::default();
    let stmts = helpers::translate_pg(&format!("{READINGS} {query};"), &options).unwrap();
    let select = helpers::user_statement_of(&stmts, "SELECT").clone();
    let mut conn = SqliteConnection::establish(":memory:")?;
    // Dynamically-generated DDL/DML; the table schema is ephemeral and has no
    // table! macro.
    for s in stmts.iter().filter(|s| !helpers::is_user_statement(s, "SELECT")) {
        diesel::sql_query(s.as_str()).execute(&mut conn)?;
    }
    Ok(diesel::sql_query(select).load(&mut conn)?)
}

fn expected() -> Vec<Latest> {
    vec![
        Latest { sensor: "a".to_owned(), reading: 300 },
        Latest { sensor: "b".to_owned(), reading: 200 },
    ]
}

#[test]
fn distinct_on_ordering_resolves_columns_and_output_aliases() {
    for (name, query, expected) in &[
        (
            "unprojected",
            "SELECT DISTINCT ON (sensor) sensor, value AS reading FROM readings ORDER BY sensor, ts DESC",
            expected(),
        ),
        (
            "renamed",
            "SELECT DISTINCT ON (sensor) sensor, value AS reading FROM readings ORDER BY sensor, value DESC",
            expected(),
        ),
        (
            "output alias",
            "SELECT DISTINCT ON (sensor) sensor, value AS reading FROM readings ORDER BY sensor, reading DESC",
            expected(),
        ),
    ] {
        let rows = latest_per_sensor(query).unwrap_or_else(|error| panic!("{name} {error}"));
        assert_eq!(&rows, expected, "{name}");
    }
}
