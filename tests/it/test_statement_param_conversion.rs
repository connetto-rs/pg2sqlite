//! Bound parameters at DML value positions must be converted to the column
//! representation the SQLite schema holds.
//!
//! A caller binds what PostgreSQL takes: a decimal for a `NUMERIC` column.
//! The emitted SQL performs the minor-unit conversion, so the caller never
//! needs to know that the column is stored as a scaled integer. Covered
//! positions: `INSERT VALUES`, `INSERT ... SELECT`, multi-row `VALUES`,
//! `UPDATE SET`, `ON CONFLICT DO UPDATE SET`, and the `INSTEAD OF
//! INSERT`/`UPDATE` triggers the RLS view path interposes.

use diesel::{RunQueryDsl, prelude::*};
use helpers::establish_connection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

mod schema {
    // Direct table: NUMERIC(10,2) translates to INTEGER minor units in SQLite.
    diesel::table! {
        ledger (id) {
            id -> Integer,
            amount -> BigInt,
        }
    }
}

use schema::ledger;

/// Translates `pg`, applies every emitted statement but the last to a fresh
/// in-memory connection, and returns (connection, last_statement_string).
///
/// The last statement is the parameterized DML under test; everything before
/// it is DDL (or a non-parameterized seed INSERT) that must be applied with
/// `diesel::sql_query` because the emitted form includes `STRICT` tables,
/// `CHECK` constraints, and `CREATE TRIGGER` bodies that Diesel's typed DSL
/// cannot express.
fn setup_for_dml(pg: &str, opts: &Pg2SqliteOptions) -> (SqliteConnection, String) {
    let mut stmts = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(opts)
        .expect("translate")
        .into_vec();
    let dml = stmts.pop().expect("translation must emit at least one statement");
    let mut conn = establish_connection();
    for stmt in &stmts {
        // Emitted DDL includes STRICT tables, CHECK constraints, and trigger
        // bodies that Diesel's typed DSL cannot express.
        diesel::sql_query(stmt.as_str())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("setup failed: {e}\n{stmt}"));
    }
    (conn, dml)
}

fn default_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

const LEDGER_DDL: &str =
    "CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount NUMERIC(10,2) NOT NULL);";

/// A parameter in the second row of a multi-row `VALUES` must be scaled.
///
/// `for_each_insert_position` visits every row; only the second row carries
/// the parameter here, verifying the loop covers all rows.
#[test]
fn insert_values_multi_row_later_param_is_scaled() {
    let pg = format!("{LEDGER_DDL}INSERT INTO ledger (id, amount) VALUES (1, 1.00), (2, $1);");
    let (mut conn, insert_sql) = setup_for_dml(&pg, &default_opts());

    diesel::sql_query(&insert_sql)
        .bind::<diesel::sql_types::Double, _>(2.5_f64)
        .execute(&mut conn)
        .expect("binding 2.5 in the second row for NUMERIC(10,2) must succeed");

    let stored_1: i64 = ledger::table
        .select(ledger::amount)
        .filter(ledger::id.eq(1_i32))
        .first(&mut conn)
        .expect("first row must exist");
    assert_eq!(stored_1, 100, "literal 1.00 must be stored as 100 minor units");

    let stored_2: i64 = ledger::table
        .select(ledger::amount)
        .filter(ledger::id.eq(2_i32))
        .first(&mut conn)
        .expect("second row must exist");
    assert_eq!(stored_2, 250, "parameter 2.5 must be stored as 250 minor units");
}
