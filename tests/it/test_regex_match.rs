//! Constant PostgreSQL regex refusals.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

fn refusal(script: &str) -> String {
    BothCatalogs::default()
        .sql(script)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a refused pattern")
        .to_string()
}

#[test]
fn patterns_glob_cannot_answer_are_refused_by_reason() {
    for (operator, pattern, reason) in [
        ("~", r"\d", "class escape"),
        ("~", "(?=a)", "lookahead"),
        (
            "~",
            "^[a-z_][a-z0-9_]*:(read|insert|update|delete)(,[a-z_][a-z0-9_]*:(read|insert|update|delete))*$",
            "repeats a group without a bound",
        ),
        ("!~", "^(ab|a)+$", "repeats a group without a bound"),
        ("~", "(a|b){5}", "too many alternatives"),
        ("~", "^[^@]+@[^@]+$", "varying number"),
        ("~", "^[a-z]+@", "varying number"),
        ("~", "^a.*cb+d$", "varying number"),
        ("~", "a^b", "away from its ends"),
        ("~", "a$b", "away from its ends"),
        ("~", "[[:alpha:]]", "[:alpha:]"),
        ("~*", "é", "outside ASCII"),
        ("!~*", "[a-é]", "outside ASCII"),
    ] {
        let error = refusal(&format!("SELECT 'abc' {operator} '{pattern}';"));
        assert!(error.contains(reason), "{operator} {pattern}: {error}");
    }
}

#[test]
fn an_operand_answering_differently_each_time_is_read_once_or_refused() {
    let error = refusal("SELECT random()::text ~ '^[0-9]{1,20}$';");
    assert!(error.contains("reads"), "{error}");
    BothCatalogs::default()
        .sql("SELECT random()::text ~ '^[0-9]';")
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect("one GLOB reads its operand once");
}

#[test]
fn regex_column_pattern_is_refused() {
    let error =
        refusal("CREATE TABLE patterns (pattern TEXT); SELECT 'abc' ~ pattern FROM patterns;");
    assert!(error.contains("constant string literal"), "{error}");
}
