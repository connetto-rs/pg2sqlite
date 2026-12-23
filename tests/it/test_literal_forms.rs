//! The spellings PostgreSQL gives a string literal, and the identifier case
//! rule SQLite does not share.
//!
//! A dollar-quoted literal used to reach SQLite verbatim, where `$$hello$$`
//! reads as a parameter named `$hello$` and the row silently held NULL. An
//! escape string, a tagged dollar quote and a national string reached it too
//! and failed at apply. Every expected value below is what PostgreSQL 17.3
//! answers, measured in Docker.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

/// The value `literal` stores in a `text` column, read back.
fn stored(literal: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!(
            "CREATE TABLE t (s text);
             INSERT INTO t (s) VALUES ({literal});
             SELECT s FROM t;"
        ),
        &Pg2SqliteOptions::default(),
    )
}

/// The refusal `pg` earns.
fn refusal(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("expected a refusal")
        .to_string()
}

/// The first column `select` answers, translated and run.
fn selected(select: &str) -> Vec<Option<String>> {
    run_translated_with(&format!("{select};"), &Pg2SqliteOptions::default())
}

#[test]
fn integer_spellings_divide_as_the_integers_postgresql_types_them() {
    // PostgreSQL 18 types 0xff and 1_000 integer, and -9223372036854775808
    // bigint.
    assert_eq!(selected("SELECT 0xff / 2"), vec![Some("127".to_string())]);
    assert_eq!(selected("SELECT 1_000 / 3"), vec![Some("333".to_string())]);
    assert_eq!(
        selected("SELECT -9223372036854775808 / 2"),
        vec![Some("-4611686018427387904".to_string())]
    );
}

#[test]
fn an_integer_spelling_argument_reads_as_its_value() {
    // PostgreSQL 18 answers 1.23.
    assert_eq!(selected("SELECT round(1.2345, 0x2)::text"), vec![Some("1.23".to_string())]);
}

#[test]
fn a_dollar_quoted_literal_keeps_a_quote_and_a_tag() {
    // PostgreSQL answers a'b for $$a'b$$ and x for $tag$x$tag$.
    assert_eq!(stored("$$a'b$$"), vec![Some("a'b".to_string())]);
    assert_eq!(stored("$tag$x$tag$"), vec![Some("x".to_string())]);
    assert_eq!(stored("$tag$a'b$tag$"), vec![Some("a'b".to_string())]);
}

#[test]
fn two_columns_differing_only_in_case_are_refused() {
    // PostgreSQL keeps `a` and `"A"` apart; SQLite compares ASCII identifiers
    // case-insensitively and answers `duplicate column name: A` at apply,
    // which is a failure the translation can see coming.
    let message = refusal("CREATE TABLE t (a int, \"A\" int);");
    assert!(message.contains('a') && message.contains('A'), "{message}");
    assert!(message.to_lowercase().contains("case"), "{message}");
}

#[test]
fn string_literals_in_updates_upserts_and_defaults_read_as_their_column_type() {
    let read = |pg: &str| {
        run_translated_with(
            &format!(
                "CREATE TABLE t (id int PRIMARY KEY, flag boolean DEFAULT 'y', \
                 amount numeric(10,2) DEFAULT '2.5');
                 {pg}
                 SELECT CAST(flag AS TEXT) || ' ' || CAST(amount AS TEXT) FROM t;"
            ),
            &Pg2SqliteOptions::default(),
        )
    };
    assert_eq!(read("INSERT INTO t (id) VALUES (1);"), vec![Some("true 2.50".to_string())]);
    assert_eq!(
        read("INSERT INTO t (id) VALUES (1); UPDATE t SET flag = 'off', amount = '7.5';"),
        vec![Some("false 7.50".to_string())]
    );
    assert_eq!(
        read(
            "INSERT INTO t (id) VALUES (1);
             INSERT INTO t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET flag = 'n', amount = '-1';"
        ),
        vec![Some("false -1.00".to_string())]
    );
}
