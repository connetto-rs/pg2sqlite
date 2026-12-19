//! Parity for an `INSERT` check whose subquery qualifies a column with the
//! checked table's name. PostgreSQL binds the qualifier to the innermost
//! `FROM` item exposing that name, and to the new row only when no subquery
//! between the reference and the check exposes it.

use diesel::{
    connection::SimpleConnection, pg::PgConnection, prelude::*, sqlite::SqliteConnection,
};
use pg2sqlite::prelude::Pg2Sqlite;

use super::harness::{apply_with_seed, link_set_options};
use crate::helpers::postgres as postgres_harness;

const SCHEMA: &str = "
CREATE TABLE members (id INT PRIMARY KEY);
CREATE TABLE tags (member INT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (member, tag));
CREATE TABLE shares (id INT PRIMARY KEY, link_id INT NOT NULL);
ALTER TABLE shares ENABLE ROW LEVEL SECURITY;
CREATE POLICY shares_read ON shares FOR SELECT USING (true);
CREATE POLICY shares_insert ON shares FOR INSERT WITH CHECK (
    NOT EXISTS (SELECT 1 FROM shares WHERE shares.link_id = 9)
    AND NOT EXISTS (SELECT 1 FROM shares AS earlier WHERE earlier.link_id = shares.link_id)
);
CREATE TABLE grants (id INT PRIMARY KEY, member_id INT NOT NULL);
ALTER TABLE grants ENABLE ROW LEVEL SECURITY;
CREATE POLICY grants_read ON grants FOR SELECT USING (true);
CREATE POLICY grants_insert ON grants FOR INSERT WITH CHECK (
    EXISTS (
        SELECT 1 FROM members
        WHERE EXISTS (
            SELECT 1 FROM tags
            WHERE tags.member = members.id AND members.id = grants.member_id AND tags.tag = 'linked'
        )
    )
);
CREATE TABLE pins (id INT PRIMARY KEY, member_id INT NOT NULL);
ALTER TABLE pins ENABLE ROW LEVEL SECURITY;
CREATE POLICY pins_read ON pins FOR SELECT USING (true);
CREATE POLICY pins_insert ON pins FOR INSERT WITH CHECK (
    NOT EXISTS (
        SELECT 1 FROM (pins JOIN members ON members.id = pins.member_id) WHERE pins.member_id = 8
    )
);
";

const SEED: &str = "
INSERT INTO members (id) VALUES (7), (8);
INSERT INTO tags (member, tag) VALUES (7, 'linked'), (8, 'other');
";

#[declare_sql_function]
extern "SQL" {
    /// PostgreSQL's `set_config`, which sets `name` to `value` for the session.
    fn set_config(
        name: diesel::sql_types::Text,
        value: diesel::sql_types::Text,
        is_local: diesel::sql_types::Bool,
    ) -> diesel::sql_types::Text;
}

/// A seeded session of the `app` role.
fn postgres() -> PgConnection {
    let mut connection = postgres_harness::fresh_database();
    for (what, sql) in [
        ("schema", SCHEMA),
        ("seed", SEED),
        (
            "grants",
            "GRANT SELECT ON members, tags TO app; GRANT SELECT, INSERT ON shares, grants, pins TO app;",
        ),
    ] {
        postgres_harness::apply(&mut connection, sql)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the {what}: {error}"));
    }
    diesel::select(set_config("role", "app", false))
        .execute(&mut connection)
        .unwrap_or_else(|error| panic!("set role: {error}"));
    connection
}

/// The seeded replica.
fn sqlite() -> SqliteConnection {
    let translated = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate(&link_set_options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    apply_with_seed(&mut connection, &translated.into_vec(), |connection| {
        connection.batch_execute(SEED).expect("seed");
    });
    connection
}

/// Inserts into `$table` the row `$id`, `$value` on either engine.
macro_rules! insert {
    ($connection:expr, $table:literal, $column:literal, $id:expr, $value:expr) => {
        diesel::sql_query(format!(
            "INSERT INTO {} (id, {}) VALUES ({}, {})",
            $table, $column, $id, $value
        ))
        .execute($connection)
    };
}

/// Asserts both engines admit or refuse each of `cases`, an `(id, value,
/// admitted)`, inserted in order into `$table`.
macro_rules! assert_parity {
    ($table:literal, $column:literal, $cases:expr) => {{
        let mut source = postgres();
        let mut replica = sqlite();
        for (id, value, admitted) in $cases {
            let expected = insert!(&mut source, $table, $column, id, value);
            assert_eq!(expected.is_ok(), admitted, "PostgreSQL on {} {id}: {expected:?}", $table);
            let answered = insert!(&mut replica, $table, $column, id, value);
            assert_eq!(answered.is_ok(), admitted, "SQLite on {} {id}: {answered:?}", $table);
        }
    }};
}

/// `shares.link_id` inside `FROM shares` reads the subquery's rows, and inside
/// `FROM shares AS earlier` reads the new row.
#[test]
fn a_check_binds_its_table_name_to_the_subquery_exposing_it() {
    assert_parity!("shares", "link_id", [(1, 3, true), (2, 3, false), (3, 9, true), (4, 5, false)]);
}

/// `grants.member_id` two subqueries deep, neither exposing `grants`, reads
/// the new row.
#[test]
fn a_check_reads_the_new_row_through_nested_subqueries() {
    assert_parity!("grants", "member_id", [(1, 7, true), (2, 8, false)]);
}

/// `pins.member_id` inside a parenthesized join holding `pins` reads the
/// joined rows.
#[test]
fn a_check_binds_its_table_name_inside_a_nested_join() {
    assert_parity!("pins", "member_id", [(1, 8, true), (2, 7, false)]);
}
