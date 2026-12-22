//! Constant PostgreSQL regex translation and refusals.

use pg2sqlite::prelude::{Pg2SqliteOptions, RegexFunctions};

use crate::helpers::catalogs::BothCatalogs;

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_regex_functions(RegexFunctions::new("pg_regex_match"))
}

#[test]
fn regex_missing_functions_names_configuration() {
    let error = BothCatalogs::default()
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
        let error = BothCatalogs::default()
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
    let error = BothCatalogs::default()
        .sql("CREATE TABLE patterns (pattern TEXT); SELECT 'abc' ~ pattern FROM patterns;")
        .expect("parse")
        .translate(&options())
        .expect_err("dynamic pattern")
        .to_string();
    assert!(error.contains("constant string literal"), "{error}");
}
