//! Tests for recursive translation of AST sub-expressions.
//!
//! Categories covered:
//! 1. Window frame PRECEDING/FOLLOWING bounds
//! 2. FunctionArgumentClause::OrderBy inside aggregates
//! 3. LATERAL VIEW expression translation
//! 4. plpgsql IF-condition translated to SQLite form
//! 5. plpgsql derived-subquery (Derived table factor) translation
//! 6. plpgsql GROUP BY expression inside trigger body

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use translate_helpers::translate_default as translate_all;

use crate::helpers::{catalogs::BothCatalogs, translate as translate_helpers};

const SCHEMA: &str = "
CREATE TABLE t (
    id INT PRIMARY KEY,
    val FLOAT,
    label TEXT,
    ts TIMESTAMP
);";

/// `QUALIFY` is Snowflake and Teradata grammar, and `CONNECT BY` without
/// `PRIOR` slipped past the expression-level Oracle refusal. Both were
/// measured emitting SQL SQLite refuses while fixing R122.
#[test]
fn qualify_and_connect_by_clauses_are_refused() {
    for (clause, tail) in [
        ("QUALIFY", "SELECT id FROM t QUALIFY row_number() OVER (ORDER BY id) = 1;"),
        ("CONNECT BY", "SELECT id FROM t CONNECT BY id = 2;"),
    ] {
        let sql = format!("{SCHEMA}\n{tail}");
        let err = Pg2Sqlite::default()
            .sql(&sql)
            .unwrap()
            .translate(&Pg2SqliteOptions::default())
            .expect_err("a foreign SELECT clause has no SQLite grammar");
        let message = err.to_string();
        assert!(message.contains(clause), "the refusal should name {clause}: {message}");
    }
}

/// A PG-specific expression in a `GROUP BY` inside a trigger's SELECT must
/// be translated to SQLite form.
#[test]
fn plpgsql_group_by_expr_is_translated() {
    let sql = "
CREATE TABLE t (id INT PRIMARY KEY, val FLOAT, label TEXT, ts TEXT);
CREATE TABLE agg (bucket TEXT PRIMARY KEY, total FLOAT);

CREATE OR REPLACE FUNCTION fn_group_by() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO agg (bucket, total)
    SELECT date_trunc('month', ts::timestamp)::text, SUM(val)
    FROM t
    GROUP BY date_trunc('month', ts::timestamp);
    RETURN NEW;
END;
$$;

CREATE TRIGGER tr_group_by
AFTER INSERT ON t
FOR EACH ROW EXECUTE FUNCTION fn_group_by();
";
    let out = translate_all(sql);
    assert!(!out.contains("date_trunc"), "date_trunc in GROUP BY must be translated: {out}");
    assert!(out.contains("strftime"), "Expected strftime in translated GROUP BY: {out}");
    exec_translated(sql);
}

fn exec_translated(pg_sql: &str) {
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql(pg_sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("SQLite rejected: {s}\n{e}"));
    }
}
