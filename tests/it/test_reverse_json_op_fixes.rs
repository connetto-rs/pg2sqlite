//! Reverse-translation fixes: `#>` / `#>>` path conversion, `unixepoch(x)`
//! fraction truncation, and `json_type(x)` vocabulary refusal.
//!
//! All assertions are on the emitted SQL text and whether a call is accepted
//! or refused; no database execution is needed to prove any of the three
//! changes.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::helpers;
const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, ts TIMESTAMP, payload JSONB);";

fn schema() -> ParserDB {
    Pg2Sqlite::default().sql(SCHEMA).expect("schema parse").build_schema().expect("schema build")
}

fn rev(sqlite_sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    helpers::reverse_sql_joined(sqlite_sql, &schema())
}

fn assert_rejected_with(sqlite_sql: &str, want: &str) {
    match rev(sqlite_sql) {
        Ok(out) => panic!("{sqlite_sql}\n  expected Err containing {want:?}, got: {out}"),
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains(want),
                "{sqlite_sql}\n  expected error containing {want:?}, got: {msg}"
            );
        }
    }
}

/// The PostgreSQL the reverse direction answers for what the forward direction
/// emits for `select`, parsed as PostgreSQL.
fn round_trip(select: &str) -> String {
    let options = crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default());
    let sql = format!("{SCHEMA}\n{select};");
    let tr = Pg2Sqlite::default().sql(&sql).expect("forward parse");
    let stmts = tr.clone().translate(&options).expect("forward translate").into_vec();
    let forward_sqlite = stmts
        .iter()
        .map(ToString::to_string)
        .find(|s| s.contains("SELECT"))
        .expect("a SELECT statement");
    let reversed = tr
        .reverse_sql(&format!("{forward_sqlite};"), &schema(), &options)
        .unwrap_or_else(|error| panic!("round-trip reverse of {forward_sqlite} failed: {error}"));
    let pg = reversed.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    Parser::parse_sql(&PostgreSqlDialect {}, &pg)
        .unwrap_or_else(|e| panic!("round-trip output not valid PostgreSQL: {e}\n{pg}"));
    pg
}

/// The forward direction's collations exist only on the replica, so the
/// PostgreSQL it reverses to carries none.
#[test]
fn jsonb_collations_do_not_reach_postgres() {
    for select in [
        "SELECT payload::text FROM t",
        "SELECT jsonb_build_object('a', 1) FROM t",
        "SELECT payload::json FROM t",
        "SELECT jsonb_build_object('a', 1)::text FROM t",
        "SELECT (payload -> 'a')::text FROM t",
    ] {
        let pg = round_trip(select);
        assert!(!pg.to_uppercase().contains("COLLATE"), "{select} reversed to {pg}");
    }
    let pg = rev("SELECT payload COLLATE PG_JSONB_ORDER FROM t").expect("reverse");
    assert!(!pg.to_uppercase().contains("COLLATE"), "{pg}");
    assert_rejected_with("SELECT CAST(id AS TEXT) COLLATE BINARY FROM t", "SQLite-only");
}

// === unixepoch(x) one-argument form: whole seconds ==========================

#[test]
fn reverse_unixepoch_preserves_whole_and_fractional_seconds() {
    for (statement, whole_seconds) in
        [("SELECT unixepoch(ts) FROM t", true), ("SELECT unixepoch(ts, 'subsec') FROM t", false)]
    {
        let output = rev(statement).unwrap_or_else(|error| panic!("{statement} {error}"));
        assert!(output.contains("EPOCH"), "{statement} {output}");
        assert_eq!(output.contains("floor"), whole_seconds, "{statement} {output}");
        assert_eq!(output.contains("BIGINT"), whole_seconds, "{statement} {output}");
    }
}
