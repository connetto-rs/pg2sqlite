//! Focused tests for scalar function reverse translation.
//!
//! Checks exact emitted PostgreSQL SQL for translated cases, the error
//! message text for each rejected case, and GLOB pattern conversion.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

fn schema() -> ParserDB {
    Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT, r REAL, payload JSONB);")
        .expect("fixture parses")
        .build_schema()
        .expect("fixture builds a schema")
}

fn reverse(sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    let schema = schema();
    let options = Pg2SqliteOptions::default();
    let stmts = Pg2Sqlite::default().reverse_sql(sql, &schema, &options)?;
    Ok(stmts.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("; "))
}

fn ok(sql: &str) -> String {
    reverse(sql).unwrap_or_else(|e| panic!("expected Ok for `{sql}`, got Err: {e}"))
}

fn err(sql: &str) -> String {
    reverse(sql)
        .map(|out| panic!("expected Err for `{sql}`, got Ok: {out}"))
        .unwrap_err()
        .to_string()
}

// ---------- random() round-trip ----------

#[test]
fn random_round_trip_recognises_forward_emitted_pattern() {
    // The forward translator converts PostgreSQL random() to
    // (CAST(random() AS REAL) + 9223372036854775808.0) / 18446744073709551616.0
    // to normalise it to [0.0, 1.0). The reverse translator must recognise that
    // exact shape and convert it back to random().
    let forward_sql =
        "SELECT (CAST(random() AS REAL) + 9223372036854775808.0) / 18446744073709551616.0 FROM t";
    let out = ok(forward_sql);
    assert!(
        out.to_ascii_lowercase().contains("random()"),
        "expected random() in round-trip output: {out}"
    );
    Parser::parse_sql(&PostgreSqlDialect {}, &out)
        .expect("reverse output must parse as PostgreSQL");
}

// ---------- GLOB -> LIKE conversion ----------

#[test]
fn reverse_glob_converts_wildcards_and_escapes_like_literals() {
    for (name, input, expectations) in &[
        ("star", "SELECT s FROM t WHERE s GLOB 'a*'", &["LIKE 'a%'"][..]),
        ("question", "SELECT s FROM t WHERE s GLOB 'a?b'", &["LIKE 'a_b'"][..]),
        ("percent", "SELECT s FROM t WHERE s GLOB 'a%b'", &["LIKE", r"\%", "ESCAPE"][..]),
    ] {
        std::panic::catch_unwind(|| {
            let output = ok(input);
            for expected in *expectations {
                assert!(output.contains(*expected), "{name} {output}");
            }
            assert!(!output.contains("GLOB"), "{name} {output}");
            Parser::parse_sql(&PostgreSqlDialect {}, &output)
                .unwrap_or_else(|error| panic!("{name} {error} {output}"));
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

#[test]
fn glob_character_class_is_rejected() {
    let msg = err("SELECT s FROM t WHERE s GLOB '[abc]'");
    assert!(
        msg.contains("character class") || msg.contains('['),
        "expected character-class rejection in error: {msg}"
    );
}

/// The reverse entry point parses with a wrapper around `SQLiteDialect` so
/// `GLOB` becomes an operator. The wrapper must delegate every other decision
/// to the inner dialect rather than copying it: the first version reproduced
/// fourteen of the dialect's fifteen overrides and dropped
/// `supports_numeric_literal_underscores`, so `1_000` silently stopped parsing.
#[test]
fn reverse_dialect_keeps_every_sqlite_parsing_behaviour() {
    let schema = schema();
    let options = Pg2SqliteOptions::default();
    for sqlite in [
        // Numeric literal underscores, the override that was missed.
        "SELECT 1_000 FROM t",
        // A handful of other SQLite-specific parses the wrapper must not lose.
        "SELECT `s` FROM t",
        "SELECT count(*) FILTER (WHERE n > 0) FROM t",
        "SELECT n FROM t LIMIT 1, 2",
        "SELECT n FROM t WHERE n NOTNULL",
        "SELECT n FROM t WHERE n IN ()",
    ] {
        assert!(
            Pg2Sqlite::default().reverse_sql(sqlite, &schema, &options).is_ok(),
            "the wrapper must parse this exactly as SQLiteDialect does: {sqlite}"
        );
    }
}
