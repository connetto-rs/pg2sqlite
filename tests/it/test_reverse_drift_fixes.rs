//! Pins the reverse-direction fixes for E2, E3, E5, H4, H5, H6 and I3.

use diesel::{QueryableByName, RunQueryDsl, SqliteConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT);";

fn schema() -> ParserDB {
    Pg2Sqlite::default().sql(SCHEMA).expect("schema").build_schema().expect("schema")
}

fn rev(sqlite_sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    Pg2Sqlite::default()
        .reverse_sql(sqlite_sql, &schema(), &Pg2SqliteOptions::default())
        .map(|stmts| stmts.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("; "))
}

fn assert_rejected_with(sqlite_sql: &str, fragment: &str) {
    let err = rev(sqlite_sql).expect_err(&format!("expected refusal for `{sqlite_sql}`"));
    assert!(
        err.to_string().contains(fragment),
        "refusal for `{sqlite_sql}` must contain {fragment:?}, got: {err}"
    );
}

fn fixture_conn() -> SqliteConnection {
    let mut conn = SqliteConnection::establish(":memory:").expect("connect");
    // CREATE TABLE and INSERT have no table! schema here; sql_query is the only
    // option.
    diesel::sql_query("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, n INTEGER)")
        .execute(&mut conn)
        .expect("ddl");
    diesel::sql_query("INSERT INTO t VALUES (1, 'hello', 42)").execute(&mut conn).expect("insert");
    conn
}

// === E3: multi-argument min / max are refused =============================

// === E5: bare LIKE passes through =========================================

// === H4: || with non-text operand is refused ==============================

/// PostgreSQL has no `text || integer`; SQLite coerces silently.
#[test]
fn h4_string_concat_integer_literal_is_refused() {
    // Measure the SQLite answer the translator is declining to reproduce.
    // sql_query: bare scalar expression; no typed DSL equivalent.
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Text)]
        v: String,
    }
    let mut conn = fixture_conn();
    let val = diesel::sql_query("SELECT 'hello' || 42 AS v")
        .get_result::<Row>(&mut conn)
        .expect("SQLite concatenates text and integer")
        .v;
    assert_eq!(val, "hello42");

    assert_rejected_with("SELECT s || 42 FROM t", "text");
}

/// `text || text` is valid PostgreSQL and passes through unchanged.
#[test]
fn h4_string_concat_text_columns_passes_through() {
    let pg = rev("SELECT s || s FROM t").expect("text || text reverses");
    assert!(pg.contains("||"), "text || text must pass through: {pg}");
}

// === H5: one-argument trunc(x) passes through =============================

// === H6: BEGIN IMMEDIATE / DEFERRED / EXCLUSIVE → plain BEGIN =============

/// SQLite locking modifiers have no PostgreSQL equivalent; stripping them
/// gives plain `BEGIN` with the same transaction boundaries.
#[test]
fn h6_begin_immediate_becomes_plain_begin() {
    let pg = rev("BEGIN IMMEDIATE").expect("BEGIN IMMEDIATE reverses");
    assert!(pg.contains("BEGIN") && !pg.contains("IMMEDIATE"), "{pg}");
    Parser::parse_sql(&PostgreSqlDialect {}, &pg).expect("must parse as PostgreSQL");
}

// === I3: DML-only refusal message names transaction statements ============
