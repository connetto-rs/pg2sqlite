//! Constant PostgreSQL regex refusals.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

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

/// A `UNION ALL` of two collations leaves its column none, so the pattern's
/// default decides the spaces, while a merged join column raises.
#[test]
fn spaces_in_text_of_two_collations_follow_the_pattern_or_are_refused() {
    let schema = Pg2Sqlite::default()
        .sql(r#"CREATE TABLE names (english TEXT COLLATE "en-x-icu", bytes TEXT COLLATE "C");"#)
        .expect("parse the schema")
        .build_schema()
        .expect("build the schema");
    let translated = |from: &str| {
        Pg2Sqlite::default()
            .sql(&format!("SELECT name ~ '^[[:space:]]' FROM {from};"))
            .expect("parse the query")
            .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
            .map(|report| report.script.into_vec().iter().map(ToString::to_string).collect())
            .map_err(|error| error.to_string())
    };
    let bytes: String =
        translated("(SELECT bytes AS name FROM names) s").expect("one collation decides");
    assert!(!bytes.contains('\u{3000}'), "{bytes}");
    let either =
        translated("(SELECT english AS name FROM names UNION ALL SELECT bytes FROM names) s")
            .expect("the pattern's collation decides");
    assert!(either.contains('\u{3000}'), "{either}");
    let error = translated(
        "(SELECT english AS name FROM names) l JOIN (SELECT bytes AS name FROM names) r USING (name)",
    )
    .expect_err("PostgreSQL raises");
    assert!(error.contains("could not determine which collation to use"), "{error}");
}

#[test]
fn regex_column_pattern_is_refused() {
    let error =
        refusal("CREATE TABLE patterns (pattern TEXT); SELECT 'abc' ~ pattern FROM patterns;");
    assert!(error.contains("constant string literal"), "{error}");
}
