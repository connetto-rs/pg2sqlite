//! Reverse translation must map SQLite bind placeholders to PostgreSQL numbered
//! parameters. SQLite accepts positional `?`, numbered `?N`, and the named
//! forms `:name`, `@name`, and `$name`, but PostgreSQL accepts only `$N`, so
//! reverse output that keeps a bare `?` is not executable parameterized
//! PostgreSQL. Numbering follows SQLite's own bind-index rule so a single bind
//! vector drives both the SQLite original and the PostgreSQL translation.

use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

const SCHEMA: &str = "CREATE TABLE t (a INT, b INT, c INT, d INT);";

fn reverse(sqlite_sql: &str) -> String {
    reverse_result(sqlite_sql).unwrap_or_else(|e| panic!("reverse translation failed: {e}"))
}

fn reverse_result(sqlite_sql: &str) -> Result<String, Error> {
    let translator = Pg2Sqlite::default().sql(SCHEMA).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options)?;
    Ok(stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
}

fn reparse_pg(sql: &str) {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap_or_else(|e| {
        panic!("reverse output must reparse under PostgreSqlDialect: {e}\n{sql}")
    });
}

#[test]
fn positional_parameters_follow_sqlite_assignment_and_reuse() {
    for (name, input, expected, check_question_marks) in &[
        (
            "mixed",
            "SELECT * FROM t WHERE a > ? AND b = ?5 AND c = ?",
            "SELECT * FROM t WHERE a > $1 AND b = $5 AND c = $6",
            true,
        ),
        (
            "reused",
            "SELECT * FROM t WHERE a = ? AND b = ?1",
            "SELECT * FROM t WHERE a = $1 AND b = $1",
            false,
        ),
    ] {
        std::panic::catch_unwind(|| {
            let output = reverse(input);
            assert_eq!(output, *expected, "{name}");
            if *check_question_marks {
                assert!(!output.contains('?'), "{name} {output}");
            }
            Parser::parse_sql(&PostgreSqlDialect {}, &output)
                .unwrap_or_else(|error| panic!("{name} {error} {output}"));
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

#[test]
fn dollar_numbered_placeholder_is_rejected_as_named() {
    // In SQLite `$1` is a named parameter (name "1") assigned a next-available
    // bind index, not the numbered `?1` form, so it cannot be mapped to a
    // PostgreSQL `$1` and is rejected. This also keeps a forward-then-reverse
    // round trip honest: forward emits `?N`, never `$N`.
    let err = reverse_result("SELECT * FROM t WHERE a = $1").unwrap_err();
    assert!(
        matches!(&err, Error::UnsupportedNamedPlaceholder { placeholder } if placeholder == "$1"),
        "expected UnsupportedNamedPlaceholder for $1, got: {err:?}"
    );
}

#[test]
fn placeholders_coexist_with_backticked_identifiers() {
    // diesel emits backticked identifiers and bare placeholders together, so
    // both normalizations must apply in one pass.
    let out = reverse("SELECT `t`.`a` FROM `t` WHERE `t`.`a` > ?");
    assert_eq!(out, r#"SELECT "t"."a" FROM "t" WHERE "t"."a" > $1"#);
    assert!(!out.contains('?') && !out.contains('`'), "{out}");
    reparse_pg(&out);
}

#[test]
fn each_statement_numbers_placeholders_independently() {
    // Bind indices are per prepared statement, so numbering restarts at $1 for
    // each statement in a multi-statement batch.
    let out = reverse("SELECT a FROM t WHERE a = ?; SELECT b FROM t WHERE b = ?");
    assert_eq!(out, "SELECT a FROM t WHERE a = $1; SELECT b FROM t WHERE b = $1");
    for stmt in out.split("; ") {
        reparse_pg(stmt);
    }
}
