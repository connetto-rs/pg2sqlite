//! Materialized query columns, function values and row selection, with
//! translated SQL run raw as the output under test.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

mod schema {
    diesel::table! {
        snapshots (id) {
            id -> Integer,
            characters -> Nullable<Integer>,
        }
    }
    diesel::table! {
        archive (id) {
            id -> Integer,
            name -> Text,
        }
    }
}
use schema::{archive, snapshots};

/// A fresh in-memory SQLite holding the translation of `sql`.
fn replica(sql: &str) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    for statement in Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec()
    {
        connection.batch_execute(&statement).unwrap();
    }
    connection
}

#[test]
fn ctas_function_output_preserves_values_and_nulls() {
    let mut connection = replica(
        "CREATE TABLE source(id INT PRIMARY KEY, value TEXT);
         INSERT INTO source VALUES (1, 'résumé'), (2, NULL);
         CREATE TABLE snapshots AS SELECT id, char_length(value) AS characters FROM source;",
    );
    let actual = snapshots::table
        .select((snapshots::id, snapshots::characters))
        .order(snapshots::id.asc())
        .load::<(i32, Option<i32>)>(&mut connection)
        .unwrap();
    assert_eq!(actual, [(1, Some(6)), (2, None)]);
}

#[test]
fn ctas_materializes_selected_rows() {
    let mut connection = replica(
        "CREATE TABLE users(id INT PRIMARY KEY, name TEXT NOT NULL, active BOOLEAN NOT NULL);
         INSERT INTO users VALUES (1, 'Alice', true), (2, 'Bob', false), (3, 'Carol', true);
         CREATE TABLE archive AS SELECT id, name FROM users WHERE active = true;",
    );
    let actual = archive::table
        .select((archive::id, archive::name))
        .order(archive::id.asc())
        .load::<(i32, String)>(&mut connection)
        .unwrap();
    assert_eq!(actual, [(1, "Alice".to_owned()), (3, "Carol".to_owned())]);
}
