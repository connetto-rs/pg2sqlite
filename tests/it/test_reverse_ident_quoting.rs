//! Reverse translation must normalize SQLite delimited-identifier quoting to
//! PostgreSQL double quotes. SQLite accepts `` `ident` ``, `[ident]`, and
//! `"ident"`, but PostgreSQL accepts only `"ident"`, so reverse output that
//! keeps backtick or bracket quoting is not the PostgreSQL it claims to be.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::helpers;
const SCHEMA: &str = "CREATE TABLE t (c INT, d INT); CREATE TABLE t2 (c INT);";

fn reverse(sqlite_sql: &str) -> String {
    helpers::reverse_translate_against(sqlite_sql, SCHEMA)
}

#[test]
fn reverse_translation_preserves_ident_text() {
    // Backtick-quoted identifier whose text carries a double quote. The reverse
    // output must escape it the PostgreSQL way ("") and reparse cleanly, with
    // the identifier text preserved byte for byte.
    let out = reverse(r#"SELECT `a"b` FROM t"#);
    assert!(out.contains(r#""a""b""#), "expected escaped double-quoted ident: {out}");
    assert!(!out.contains('`'), "{out}");
    Parser::parse_sql(&PostgreSqlDialect {}, &out)
        .unwrap_or_else(|e| panic!("output must reparse under PostgreSqlDialect: {e}\n{out}"));
}

fn reparse_pg(sql: &str) {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap_or_else(|e| {
        panic!("reverse output must reparse under PostgreSqlDialect: {e}\n{sql}")
    });
}

#[test]
fn reverse_output_reparses_as_postgres() {
    // Property: any statement the reverse translation accepts renders as valid
    // PostgreSQL, across projection, FROM, aliases, joins, subqueries, CTEs,
    // and DML, in both backtick and bracket quoting.
    let corpus = [
        "SELECT `t`.`c` FROM `t` WHERE `t`.`c` > 1 ORDER BY `t`.`c`",
        "SELECT [t].[c] FROM [t]",
        "SELECT `t`.[c] FROM [t]",
        "SELECT `t`.* FROM `t`",
        "SELECT `c` AS `alias` FROM `t` AS `x`",
        "SELECT DISTINCT `c` FROM `t`",
        "SELECT `c` FROM `t` GROUP BY `c` HAVING `c` > 0",
        "SELECT ROW_NUMBER() OVER (PARTITION BY `c` ORDER BY `c`) FROM `t`",
        "SELECT COUNT(*) FILTER (WHERE `c` > 0) FROM `t`",
        "SELECT `s`.`c` FROM (SELECT `c` FROM `t`) AS `s`",
        "SELECT CASE WHEN `c` > 0 THEN `c` ELSE `d` END FROM `t`",
        "SELECT `c` FROM `t` WHERE `c` IN (1, 2) AND `c` BETWEEN 1 AND 2",
        "SELECT `c` FROM `t` JOIN `t2` USING (`c`)",
        "SELECT `x`.`c` FROM `t` AS `x` JOIN `t` AS `y` ON `x`.`c` = `y`.`c`",
        "WITH `cte` AS (SELECT `c` FROM `t`) SELECT `c` FROM `cte`",
        "WITH `cte` (`a`) AS (SELECT `c` FROM `t`) SELECT `a` FROM `cte`",
        "SELECT ROW_NUMBER() OVER `w` FROM `t` WINDOW `w` AS (PARTITION BY `c`)",
        "INSERT INTO `t` (`c`, `d`) VALUES (1, 2) RETURNING `c`",
        "UPDATE [t] SET [c] = 2 WHERE [c] = 1",
        "DELETE FROM `t` WHERE `c` = 1",
    ];
    for sql in corpus {
        let out = reverse(sql);
        assert!(!out.contains('`') && !out.contains('['), "quoting leaked for {sql}: {out}");
        reparse_pg(&out);
    }
}

fn try_reverse(sqlite_sql: &str) -> Result<String, pg2sqlite::errors::Error> {
    let translator = Pg2Sqlite::default().sql(SCHEMA).unwrap();
    let schema = translator.build_schema().unwrap();
    translator
        .reverse_sql(sqlite_sql, &schema, &Pg2SqliteOptions::default())
        .map(|stmts| stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
}

/// A SQLite string literal in an identifier position names that identifier, so
/// it reverses to a double-quoted one.
#[test]
fn reverse_translation_rewrites_string_literal_identifiers() {
    for (sqlite_sql, expected) in [
        ("SELECT c AS 'label' FROM t", r#"SELECT c AS "label" FROM t"#),
        ("SELECT c 'label' FROM t", r#"SELECT c AS "label" FROM t"#),
        ("SELECT c AS 'it''s' FROM t", r#"SELECT c AS "it's" FROM t"#),
        ("SELECT x.c FROM t AS 'x'", r#"SELECT x.c FROM t AS "x""#),
    ] {
        let out = reverse(sqlite_sql);
        assert_eq!(out, expected, "{sqlite_sql}");
        reparse_pg(&out);
    }
}

/// PostgreSQL has no zero-length identifier, so an empty delimited SQLite
/// identifier is refused.
#[test]
fn reverse_translation_refuses_empty_delimited_identifiers() {
    for sqlite_sql in [
        "SELECT c AS '' FROM t",
        "SELECT c '' FROM t",
        r#"SELECT c AS "" FROM t"#,
        "SELECT c AS `` FROM t",
        "SELECT c AS [] FROM t",
    ] {
        let error = try_reverse(sqlite_sql).expect_err(sqlite_sql);
        assert!(error.to_string().contains("zero-length"), "{sqlite_sql}: {error}");
    }
}
