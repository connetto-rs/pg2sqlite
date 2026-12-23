//! What a generated key answers, against what a PostgreSQL sequence answers.
//!
//! A `SERIAL` or `IDENTITY` column becomes SQLite's rowid alias. A bare rowid
//! hands out `max(rowid) + 1`, so it re-uses the key of a deleted row, where a
//! PostgreSQL sequence never looks back. `AUTOINCREMENT` keeps the high-water
//! mark and answers what PostgreSQL answers, measured on PostgreSQL 17.
//!
//! Two divergences are inherent to a rowid and are not fixed here: an explicit
//! value moves the counter, where PostgreSQL leaves its sequence alone, and a
//! failed insert consumes no value, where PostgreSQL's sequence has already
//! advanced.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::helpers::catalogs::BothCatalogs;

/// Applies the translated `ddl`, runs each of `writes`, and returns the `id`
/// values in ascending order.
///
/// # Panics
///
/// Panics when translation fails or when an emitted statement will not
/// execute. A write that SQLite rejects is recorded rather than fatal, since
/// which writes are refused is what several tests are about.
fn ids_after(ddl: &str, writes: &[&str]) -> Vec<i64> {
    let statements = BothCatalogs::default()
        .sql(ddl)
        .expect("fixture parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .into_vec();

    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
    }
    for write in writes {
        let _ = connection.batch_execute(&format!("{write};"));
    }

    crate::helpers::raw_query::query(&mut connection, "SELECT id FROM t ORDER BY id", [])
        .expect("probe runs")
        .into_iter()
        .map(|row| row.get::<i64>(0))
        .collect()
}

/// Translating `sql` and expecting a refusal, returned as its message.
///
/// # Panics
///
/// Panics when the input parses and translates, which is the defect these
/// tests pin.
fn refusal(sql: &str) -> String {
    BothCatalogs::default()
        .sql(sql)
        .expect("fixture parses")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("expected a refusal")
        .to_string()
}

fn refusal_parserdb(sql: &str) -> String {
    Pg2Sqlite::default()
        .sql(sql)
        .expect("fixture parses")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("expected a refusal")
        .to_string()
}

const SERIAL: &str = "CREATE TABLE t (id SERIAL PRIMARY KEY, n INT NOT NULL);";

/// PostgreSQL answers `1, 3`: the sequence does not hand out `2` again.
#[test]
fn a_deleted_key_is_not_handed_out_again() {
    assert_eq!(
        ids_after(
            SERIAL,
            &[
                "INSERT INTO t (n) VALUES (1)",
                "INSERT INTO t (n) VALUES (2)",
                "DELETE FROM t WHERE id = 2",
                "INSERT INTO t (n) VALUES (3)",
            ],
        ),
        vec![1, 3]
    );
}

/// PostgreSQL refuses an explicit value for `GENERATED ALWAYS AS IDENTITY`
/// with `cannot insert a non-DEFAULT value into column "id"`, and the emitted
/// schema has no way to tell an omitted column from a supplied one at run
/// time, so the statement is refused where it is translated.
#[test]
fn generated_always_refuses_an_explicit_value() {
    let message = refusal_parserdb(
        "CREATE TABLE t(id INT PRIMARY KEY GENERATED ALWAYS AS IDENTITY, n INT NOT NULL);
         INSERT INTO t(id, n) VALUES (10, 1);",
    );
    assert!(message.contains("id"), "{message}");
    assert!(message.to_lowercase().contains("identity"), "{message}");
}

/// A named constraint keeps its name once it moves onto the column, since
/// SQLite takes `CONSTRAINT <name> PRIMARY KEY` there too.
#[test]
fn a_named_table_level_primary_key_keeps_its_name() {
    let statements = BothCatalogs::default()
        .sql("CREATE TABLE t (id SERIAL, n INT, CONSTRAINT t_pkey PRIMARY KEY (id));")
        .expect("fixture parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .into_vec();
    let ddl = statements.join("\n");
    assert!(ddl.contains("CONSTRAINT t_pkey PRIMARY KEY AUTOINCREMENT"), "{ddl}");

    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    // The translator leads with a dialect pragma; execute each statement
    // individually.
    for stmt in &statements {
        connection.batch_execute(&format!("{stmt};")).expect("emitted DDL executes");
    }
}

/// Two divergences a rowid cannot close are reported rather than hidden: a
/// supplied value moves the counter, where a PostgreSQL sequence is untouched
/// by one, and a failed insert consumes no value, where a sequence has
/// already advanced.
#[test]
fn a_generated_key_reports_what_a_rowid_cannot_promise() {
    let warnings = BothCatalogs::default()
        .sql(SERIAL)
        .expect("fixture parses")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .warnings;
    let reasons: Vec<String> = warnings
        .iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LossyDowngrade { construct, location, reason, .. }
                    if construct == "SERIAL" =>
                {
                    Some(format!("{location}: {reason}"))
                }
                _ => None,
            }
        })
        .collect();
    assert_eq!(reasons.len(), 1, "{warnings:?}");
    assert!(reasons[0].contains("t.id"), "{reasons:?}");
    assert!(reasons[0].contains("rolled back"), "{reasons:?}");
}

/// `UPDATE t SET id = DEFAULT` takes the next sequence value in PostgreSQL,
/// measured as `1` becoming `2`. SQLite has no such value to reach for in an
/// `UPDATE`, and the assignment was emitted as `id = NULL`, which SQLite
/// answers `datatype mismatch` for on a rowid alias, so it is refused.
#[test]
fn a_generated_key_refuses_an_update_to_default() {
    let message = refusal(
        "CREATE TABLE t (id SERIAL PRIMARY KEY, n INT NOT NULL);
         UPDATE t SET id = DEFAULT;",
    );
    assert!(message.contains("id"), "{message}");
    assert!(message.contains("DEFAULT"), "{message}");
}

/// A `GENERATED BY DEFAULT` key takes the value an upsert writes into it, as
/// it does on PostgreSQL 16.
#[test]
fn generated_by_default_takes_an_upsert_of_the_key() {
    assert_eq!(
        ids_after(
            "CREATE TABLE t (id INT PRIMARY KEY GENERATED BY DEFAULT AS IDENTITY, n INT NOT NULL UNIQUE);
             INSERT INTO t (n) VALUES (1);
             INSERT INTO t (n) VALUES (1) ON CONFLICT (n) DO UPDATE SET id = 5;",
            &[],
        ),
        vec![5]
    );
}
