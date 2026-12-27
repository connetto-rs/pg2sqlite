//! The affected row counts of writes to a table the replica holds as a view,
//! which SQLite does not report and the translation warns about.

use diesel::{prelude::*, sql_query};
use pg2sqlite::warnings::{DeclaredObject, DowngradeLocation, TranslationWarning};

use crate::{
    helpers::postgres::{apply, fresh_database},
    test_runtime_role::{act_as, batch, options, replica_with},
};

const SCHEMA: &str = "
    CREATE TABLE plain (id INT PRIMARY KEY, label TEXT);
    CREATE TABLE guarded (id INT PRIMARY KEY, label TEXT);
    ALTER TABLE guarded ENABLE ROW LEVEL SECURITY;
    CREATE POLICY shown ON guarded FOR SELECT USING (true);
    CREATE POLICY added ON guarded FOR INSERT WITH CHECK (true);
    CREATE POLICY changed ON guarded FOR UPDATE USING (id <> 1) WITH CHECK (true);
    CREATE POLICY removed ON guarded FOR DELETE USING (id <> 1);
    GRANT ALL ON plain, guarded TO gateway, alice, bob;";

#[derive(QueryableByName)]
struct Returned {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
}

/// The tables a translation of `sql` warns SQLite counts no write of.
fn uncounted(sql: &str) -> Vec<String> {
    let report = batch(sql).translate_with_report(&options()).expect("translate");
    let tables = report.warnings.into_iter().filter_map(|warning| {
        match warning {
            TranslationWarning::LossyDowngrade {
                construct,
                location: DowngradeLocation::Object(DeclaredObject::Table { name }),
                ..
            } if construct == "affected row count" => Some(name),
            _ => None,
        }
    });
    tables.collect()
}

#[test]
fn a_table_held_as_a_view_is_warned_about_once() {
    assert_eq!(uncounted(SCHEMA), ["guarded"]);
}

/// The rows `connection` counts for each write to `table`, then those an
/// update and a delete return.
macro_rules! answers {
    ($connection:expr, $table:expr) => {{
        let table = $table;
        let counts = [
            format!("INSERT INTO {table} VALUES (1, 'a'), (2, 'a'), (3, 'a')"),
            format!("UPDATE {table} SET label = 'b'"),
        ]
        .map(|write| sql_query(write).execute($connection).expect("write"));
        let returned = [
            format!("UPDATE {table} SET label = 'c' RETURNING id"),
            format!("DELETE FROM {table} RETURNING id"),
        ]
        .map(|write| {
            let rows: Vec<Returned> = sql_query(write).load($connection).expect("write");
            let mut ids: Vec<i32> = rows.into_iter().map(|row| row.id).collect();
            ids.sort_unstable();
            ids
        });
        (counts, returned)
    }};
}

#[test]
fn the_replica_counts_no_write_through_the_view() {
    let mut postgres = fresh_database();
    apply(postgres.connection(), "CREATE ROLE gateway").expect("declare the login role");
    apply(postgres.connection(), SCHEMA).expect("PostgreSQL takes the schema");
    apply(postgres.connection(), "SET ROLE alice").expect("act as alice");
    act_as(Some("alice"));
    let mut sqlite = replica_with(SCHEMA, &options());

    let every = || vec![1, 2, 3];
    let plain = ([3, 3], [every(), every()]);
    assert_eq!(answers!(postgres.connection(), "plain"), plain);
    assert_eq!(answers!(&mut sqlite, "plain"), plain);

    assert_eq!(answers!(postgres.connection(), "guarded"), ([3, 2], [vec![2, 3], vec![2, 3]]));
    assert_eq!(answers!(&mut sqlite, "guarded"), ([0, 0], [every(), every()]));
}
