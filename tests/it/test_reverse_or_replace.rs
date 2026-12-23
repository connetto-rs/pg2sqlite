//! F23: the tables where `INSERT OR REPLACE` and `DO UPDATE` part company.
//!
//! SQLite's REPLACE deletes the conflicting rows and inserts a new one.
//! PostgreSQL's `ON CONFLICT (pk) DO UPDATE` updates the row in place. Where
//! nothing hangs off the delete the two agree, and the reverse direction keeps
//! translating those. Where something does, they differ in ways nobody would
//! notice until production, so those are refused.
//!
//! The three differences were measured on both engines with the same rows
//! before the fix:
//!
//! - triggers: SQLite fires the INSERT trigger, PostgreSQL fires the UPDATE one
//! - `ON DELETE CASCADE`: SQLite deletes the child, PostgreSQL keeps it
//! - a second unique constraint: SQLite deletes both conflicting rows,
//!   PostgreSQL raises `duplicate key value violates unique constraint`

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

fn schema(ddl: &str) -> ParserDB {
    Pg2Sqlite::default().sql(ddl).expect("parse").build_schema().expect("build")
}

fn reverse(ddl: &str, sqlite: &str) -> String {
    let statements = Pg2Sqlite::default()
        .reverse_sql(sqlite, &schema(ddl), &Pg2SqliteOptions::default())
        .expect("reverse translation");
    let sql = statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    Parser::parse_sql(&PostgreSqlDialect {}, &sql).expect("output parses as PostgreSQL");
    sql
}

fn reverse_err(ddl: &str, sqlite: &str) -> String {
    Pg2Sqlite::default()
        .reverse_sql(sqlite, &schema(ddl), &Pg2SqliteOptions::default())
        .expect_err("this table's REPLACE has no faithful PostgreSQL form")
        .to_string()
}

const PLAIN: &str = "CREATE TABLE u (id INT PRIMARY KEY, name TEXT, note TEXT);";

// --- the cases that still translate ---------------------------------------

#[test]
fn the_other_or_clauses_are_untouched() {
    let ignore = reverse(PLAIN, "INSERT OR IGNORE INTO u VALUES (1, 'x', 'y');");
    assert!(ignore.contains("DO NOTHING"), "{ignore}");
    let abort = reverse(PLAIN, "INSERT OR ABORT INTO u VALUES (1, 'x', 'y');");
    assert!(!abort.contains("ON CONFLICT"), "{abort}");
}

// --- triggers -------------------------------------------------------------

const TRIGGER_FUNCTION: &str = "CREATE FUNCTION f() RETURNS TRIGGER AS $$
     BEGIN RETURN NEW; END; $$ LANGUAGE plpgsql;";

#[test]
fn a_table_with_a_delete_trigger_is_refused() {
    let ddl = format!(
        "CREATE TABLE u (id INT PRIMARY KEY, name TEXT);
         {TRIGGER_FUNCTION}
         CREATE TRIGGER td AFTER DELETE ON u FOR EACH ROW EXECUTE FUNCTION f();"
    );
    let error = reverse_err(&ddl, "INSERT OR REPLACE INTO u VALUES (1, 'x');");
    assert!(error.contains("trigger"), "{error}");
    assert!(error.contains("td"), "the message names the trigger: {error}");
}

// --- inbound foreign keys that change a child ------------------------------

#[test]
fn a_cascading_child_is_refused() {
    let ddl = "CREATE TABLE u (id INT PRIMARY KEY, name TEXT);
               CREATE TABLE c (id INT PRIMARY KEY, uid INT REFERENCES u(id) ON DELETE CASCADE);";
    let error = reverse_err(ddl, "INSERT OR REPLACE INTO u VALUES (1, 'x');");
    assert!(error.contains('c'), "the message names the referencing table: {error}");
    assert!(error.contains("CASCADE"), "{error}");
}

// --- a second unique constraint --------------------------------------------

#[test]
fn a_second_unique_column_is_refused() {
    let ddl = "CREATE TABLE u (id INT PRIMARY KEY, email TEXT UNIQUE, name TEXT);";
    let error = reverse_err(ddl, "INSERT OR REPLACE INTO u VALUES (1, 'a', 'x');");
    assert!(error.contains("unique"), "{error}");
}
