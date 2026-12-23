//! A CTE column list naming fewer columns than its query answers, which
//! SQLite refuses, keeps the remaining outputs under their own names.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// The view reads `n`, the output past the column list, on the database file
/// and, after reconnecting, through the connection program.
#[test]
fn a_partial_cte_column_list_keeps_the_remaining_output_names() {
    let script = BothCatalogs::default()
        .sql(
            "CREATE TABLE papers(id INT PRIMARY KEY, n INT);
             INSERT INTO papers VALUES(1, 7);
             CREATE TEMP VIEW result AS
                 WITH a(stable) AS (SELECT id, n FROM papers) SELECT n FROM a;",
        )
        .expect("parse source")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate source");
    let directory = tempfile::tempdir().expect("database directory");
    let path = directory.path().join("main.db");
    let values = |connection: &mut SqliteConnection| {
        crate::helpers::raw_query::query(connection, "SELECT n FROM result", [])
            .expect("query result")
            .into_iter()
            .map(|row| row.get::<i64>(0))
            .collect::<Vec<_>>()
    };
    {
        let mut connection =
            SqliteConnection::establish(path.to_str().expect("UTF-8 database path"))
                .expect("create database");
        for statement in script.iter() {
            connection
                .batch_execute(statement)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
        assert_eq!(values(&mut connection), [7]);
    }
    let mut connection = SqliteConnection::establish(path.to_str().expect("UTF-8 database path"))
        .expect("reopen database");
    for statement in script.connect().expect("connection program") {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    assert_eq!(values(&mut connection), [7]);
}
