//! Tests for GROUP 4: Reverse translation gaps.
//!
//! Covers:
//! - 4a: Missing reverse function mappings (unicode, json_object, json_array)
//! - 4b: Rename within_group translation (OrderByExpr expressions translated)
//! - 4c: Transaction statement passthrough (COMMIT, ROLLBACK, BEGIN, SAVEPOINT,
//!   RELEASE SAVEPOINT)

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, val TEXT, num INT);";

fn reverse(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options).unwrap();
    assert_ne!(stmts.len(), 0, "reverse output must not be empty");
    stmts[0].to_string()
}

fn reverse_ok(pg_ddl: &str, sqlite_sql: &str) -> Vec<String> {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options).unwrap();
    stmts.iter().map(ToString::to_string).collect()
}

#[test]
fn reverse_json_object_to_json_build_object() {
    let pg = reverse(SCHEMA, "SELECT json_object('key', 'value') FROM t;");
    assert!(pg.contains("json_build_object"), "Expected json_build_object in output: {pg}");
    assert!(!pg.contains("json_object("), "Should not contain json_object(: {pg}");
    Parser::parse_sql(&PostgreSqlDialect {}, &pg)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{pg}"));
}

#[test]
fn reverse_rename_within_group_translates_exprs() {
    let pg = reverse(SCHEMA, "SELECT json_group_array(val ORDER BY datetime('now')) FROM t;");
    assert!(pg.contains("json_agg"), "Expected json_agg: {pg}");
    assert!(pg.contains("NOW()"), "Expected ORDER BY expr to be reverse-translated to NOW(): {pg}");
    Parser::parse_sql(&PostgreSqlDialect {}, &pg)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{pg}"));
}

#[test]
fn reverse_savepoint() {
    let stmts = reverse_ok(SCHEMA, "SAVEPOINT sp1;");
    assert!(!stmts.is_empty(), "SAVEPOINT should reverse OK");
    let out = &stmts[0];
    assert!(
        out.contains("SAVEPOINT") && out.contains("sp1"),
        "Expected SAVEPOINT sp1 in output: {out}"
    );
    Parser::parse_sql(&PostgreSqlDialect {}, out)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{out}"));
}

/// Reverse-translate `sqlite_sql` against the given PostgreSQL DDL and return
/// the result, Ok or Err, without unwrapping.
fn reverse_result(pg_ddl: &str, sqlite_sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options)?;
    Ok(stmts.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("; "))
}

// H7: DELETE and UPDATE with ORDER BY or LIMIT must be refused in the reverse
// direction. PostgreSQL has no such grammar for DELETE or UPDATE. Currently the
// clauses pass through, producing SQL the server rejects.

/// DELETE with a WHERE clause, an ORDER BY, and a LIMIT is valid SQLite but
/// invalid PostgreSQL. The reverse direction must refuse it.
#[test]
fn delete_with_where_order_by_limit_refused_in_reverse() {
    let result = reverse_result(SCHEMA, "DELETE FROM t WHERE num = 1 ORDER BY num LIMIT 5");
    assert!(
        result.is_err(),
        "DELETE with ORDER BY and LIMIT must be refused in the reverse direction, got: {:?}",
        result
    );
}

/// The three Hive ordering clauses are live code in the shared refusal, not a
/// defensive leftover: measured at sqlparser `5c974dd1`, `SQLiteDialect` still
/// parses `CLUSTER BY`, `DISTRIBUTE BY` and `SORT BY` into `Select`, so plain
/// SQLite text reaches them through this direction. `PostgreSqlDialect` reads
/// the keyword as a table alias since upstream #2479 and stops at `BY`, which
/// removed only the forward parse path.
#[test]
fn the_hive_ordering_clauses_are_refused_in_reverse() {
    for (clause, sqlite_sql) in [
        ("CLUSTER BY", "SELECT id FROM t CLUSTER BY id"),
        ("DISTRIBUTE BY", "SELECT id FROM t DISTRIBUTE BY id"),
        ("SORT BY", "SELECT id FROM t SORT BY id"),
    ] {
        let message = reverse_result(SCHEMA, sqlite_sql)
            .expect_err("a Hive ordering clause has no PostgreSQL grammar")
            .to_string();
        assert!(message.contains(clause), "the refusal should name {clause}: {message}");
    }
}
