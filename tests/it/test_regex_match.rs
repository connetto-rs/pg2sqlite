//! Constant PostgreSQL regex translation and refusals.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, RegexFunctions};

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_regex_functions(RegexFunctions::new("pg_regex_match"))
}

#[test]
fn regex_missing_functions_names_configuration() {
    let error = Pg2Sqlite::default()
        .sql("SELECT 'abc' ~ '^a';")
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("missing regex functions")
        .to_string();
    assert!(
        error.contains("with_regex_functions(RegexFunctions::new(\"pg_regex_match\"))"),
        "{error}"
    );
}

#[test]
fn regex_unsupported_patterns_name_matcher_error() {
    for pattern in [r"\d", "(?=a)"] {
        let expected = RegexFunctions::is_match("a", pattern).expect_err("unsupported pattern");
        let error = Pg2Sqlite::default()
            .sql(&format!("SELECT 'abc' ~ '{pattern}';"))
            .expect("parse")
            .translate(&options())
            .expect_err("unsupported regex")
            .to_string();
        assert!(error.contains(&expected.to_string()), "{error}");
    }
}

#[test]
fn regex_column_pattern_is_refused() {
    let error = Pg2Sqlite::default()
        .sql("CREATE TABLE patterns (pattern TEXT); SELECT 'abc' ~ pattern FROM patterns;")
        .expect("parse")
        .translate(&options())
        .expect_err("dynamic pattern")
        .to_string();
    assert!(error.contains("constant string literal"), "{error}");
}

#[test]
fn regex_literal_wrappers_preserve_negation() {
    for pattern in ["'^a'", "$$^a$$", "('^a')", "('^a'::text)", "('^a'::varchar)"] {
        for (operator, expected) in
            [("~", "pg_regex_match('abc', '^a')"), ("!~", "NOT pg_regex_match('abc', '^a')")]
        {
            let translated = Pg2Sqlite::default()
                .sql(&format!("SELECT 'abc' {operator} {pattern};"))
                .expect("parse")
                .translate_to_sql(&options())
                .expect("constant regex")
                .into_vec();
            assert!(
                translated.iter().any(|statement| statement.contains(expected)),
                "{translated:?}"
            );
        }
    }
}
