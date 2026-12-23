//! Transaction control and `VACUUM` must emit SQLite that executes.
//!
//! Both used to be cloned verbatim by the passthrough arm, carrying
//! PostgreSQL-only clauses SQLite cannot parse. Verified on SQLite 3.51.1:
//! `BEGIN ISOLATION LEVEL SERIALIZABLE` is `near "ISOLATION": syntax error`,
//! `BEGIN READ ONLY` is `near "READ"`, `COMMIT AND CHAIN` is `near "AND"`,
//! `START TRANSACTION` is `near "START"` even with no modes at all, and
//! `VACUUM ANALYZE` is `unknown database ANALYZE`.
//!
//! A rejected `BEGIN` is worse than one bad statement, because the `COMMIT`
//! that follows then fails with "cannot commit, no transaction is active". One
//! unparseable clause takes the rest of the batch with it, which is why these
//! tests apply whole transactions rather than single statements.

use diesel::prelude::*;
use pg2sqlite::{prelude::Pg2SqliteOptions, warnings::TranslationReport};

use crate::{helpers, helpers::catalogs::BothCatalogs};

mod schema {
    diesel::table! {
        t (id) {
            id -> Integer,
        }
    }
}

fn report(pg: &str) -> TranslationReport {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate")
}

const BASE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY);";

/// A transaction carrying an isolation level executes, and the row it wrote
/// survives the commit. SQLite is at least as strict as any level PostgreSQL
/// can name, so dropping the clause cannot change what the transaction sees.
#[test]
fn a_transaction_with_an_isolation_level_commits() {
    let mut conn = helpers::apply_default(&format!(
        "{BASE}
         BEGIN ISOLATION LEVEL SERIALIZABLE;
         INSERT INTO t (id) VALUES (1);
         COMMIT;"
    ))
    .expect("apply");

    assert_eq!(schema::t::table.count().get_result::<i64>(&mut conn).expect("count"), 1);
}

/// `AND CHAIN` means commit and immediately open another transaction, so it is
/// translated rather than dropped: the second insert must be inside a
/// transaction that a later `ROLLBACK` can still undo.
#[test]
fn commit_and_chain_opens_the_next_transaction() {
    let mut conn = helpers::apply_default(&format!(
        "{BASE}
         BEGIN;
         INSERT INTO t (id) VALUES (1);
         COMMIT AND CHAIN;
         INSERT INTO t (id) VALUES (2);
         ROLLBACK;"
    ))
    .expect("apply");

    let ids: Vec<i32> = schema::t::table.select(schema::t::id).load(&mut conn).expect("load");
    assert_eq!(ids, vec![1], "the chained transaction must be open for the rollback to undo it");
}

/// A `VACUUM` naming a table is the dangerous one: SQLite reads the name as a
/// schema and answers `unknown database t`, so the name has to go.
#[test]
fn vacuum_of_a_table_becomes_a_bare_vacuum() {
    let sql = report(&format!("{BASE} VACUUM t;"))
        .script
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");

    assert!(!sql.contains("VACUUM t"), "the table name must not reach the output: {sql}");
    helpers::apply_default(&format!("{BASE} VACUUM t;")).expect("apply");
}

/// A plain `VACUUM` loses nothing, so it must not warn. Guards the warning from
/// firing on every vacuum.
#[test]
fn a_bare_vacuum_does_not_warn() {
    let warnings = report(&format!("{BASE} VACUUM;")).warnings;
    assert!(warnings.is_empty(), "a bare VACUUM has nothing to report: {warnings:?}");
}
