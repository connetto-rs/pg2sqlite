//! Tests for PL/pgSQL inject_with_into_in_subqueries missing arms (GROUP G).
//!
//! G1: Case, `Expr::In`, Between, Cast, Function, Tuple arms missing from
//! catch-all. When a CTE-referencing subquery is nested inside one of these
//! expressions, the WITH clause must be injected into the subquery.
//!
//! The three R125 pins flipped here: `SELECT ... INTO var` with no FROM
//! clause used to survive verbatim into the emitted trigger body, which
//! SQLite refuses with `near "INTO": syntax error`. Each test now consumes
//! the bound variable in a second statement, so the CTE injection under test
//! still materialises in the output, and the trigger is exercised by
//! execution with its effect asserted row by row.

use diesel::connection::SimpleConnection;
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers;

fn uuid_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

/// Reads `(hex(id), flagged)` pairs from the audit table in insertion order.
fn audit_rows(connection: &mut diesel::sqlite::SqliteConnection) -> Vec<(String, i64)> {
    crate::helpers::raw_query::query(
        connection,
        "SELECT hex(id), flagged FROM audit ORDER BY rowid",
        [],
    )
    .expect("query audit")
    .into_iter()
    .map(|row| (row.get::<String>(0), row.get::<i64>(1)))
    .collect()
}

#[test]
fn plpgsql_cte_injection_inside_case() {
    let options = uuid_options();
    let pg = r#"
        CREATE TABLE t (id BLOB PRIMARY KEY, val INTEGER);
        CREATE TABLE audit (id BLOB PRIMARY KEY, flagged INTEGER);
        CREATE OR REPLACE FUNCTION case_fn() RETURNS TRIGGER AS $$
        DECLARE
            result INTEGER;
        BEGIN
            WITH counts AS (SELECT COUNT(*) AS cnt FROM t)
            SELECT CASE WHEN (SELECT cnt FROM counts) > 0 THEN 1 ELSE 0 END
            INTO result;
            INSERT INTO audit (id, flagged) VALUES (NEW.id, result);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER case_trigger BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION case_fn();
        "#;
    let sql = helpers::translate_sql_parserdb(pg, &options).unwrap();
    assert!(sql.contains("counts"), "CTE 'counts' should appear in translated output: {sql}");
    let mut conn = helpers::apply_bare_statements(
        &helpers::translate_pg_parserdb(pg, &options).expect("translate"),
    );
    // The CASE reads COUNT(*) at BEFORE INSERT time: 0 rows for the first
    // insert, 1 row for the second.
    conn.batch_execute("INSERT INTO t (id, val) VALUES (X'01', 10);").expect("first insert");
    conn.batch_execute("INSERT INTO t (id, val) VALUES (X'02', 20);").expect("second insert");
    assert_eq!(
        audit_rows(&mut conn),
        vec![("01".to_string(), 0), ("02".to_string(), 1)],
        "the bound CASE result must see the pre-insert row count"
    );
}
