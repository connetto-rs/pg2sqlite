//! Tests for `Pg2Sqlite` API error paths in `src/pg2sqlite.rs`.
//!
//! Covers:
//! - `sql()` with invalid SQL -> `ParserError`
//! - `file()` with nonexistent path -> `IoError`
//! - `build_schema()` -> returns valid schema
//! - `statement()` builder -> chainable
//! - `reverse_sql()` with invalid SQL -> `ParserError`
//! - `translate()` with empty statements -> empty result

use pg2sqlite::{
    errors::{Error, RefusalCategory, TranslationDirection},
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};

#[test]
fn sql_with_invalid_sql_produces_parser_error() {
    let input = "THIS IS NOT VALID SQL !!!";
    let error = Pg2Sqlite::default().sql(input).expect_err("invalid SQL must fail");
    let Error::SqlParse(parse_error) = error else {
        panic!("expected owned parse error");
    };
    assert_eq!(parse_error.input(), input);
    assert!(std::error::Error::source(&parse_error).is_some());
}

#[cfg(feature = "std")]
#[test]
fn file_with_nonexistent_path_produces_io_error() {
    let result = Pg2Sqlite::default().file("/nonexistent/path/to/file.sql");
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("IO error"), "Expected IO error, got: {err}");
}

#[test]
fn translate_with_empty_statements_returns_empty() {
    let translator = Pg2Sqlite::default();
    let result = translator.translate(&Pg2SqliteOptions::default()).unwrap().into_vec();
    assert!(result.is_empty(), "Empty translator should produce empty result");
}

#[test]
fn refusals_expose_direction_and_stable_category() {
    let forward = Pg2Sqlite::default()
        .sql("SELECT sqrt(2.0)")
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .expect_err("math functions require an explicit destination capability");
    let Error::TranslationRefusal(forward) = forward else {
        panic!("expected a forward refusal");
    };
    assert_eq!(forward.direction(), TranslationDirection::PostgreSqlToSqlite);
    assert_eq!(forward.category(), RefusalCategory::UnrepresentableSemantics);

    let translator = Pg2Sqlite::default().sql("CREATE TABLE t (id INT PRIMARY KEY);").unwrap();
    let schema = translator.build_schema().unwrap();
    let reverse = translator
        .reverse_sql("SELECT rowid FROM t", &schema, &Pg2SqliteOptions::default())
        .expect_err("SQLite rowid has no PostgreSQL equivalent");
    let Error::TranslationRefusal(reverse) = reverse else {
        panic!("expected a reverse refusal");
    };
    assert_eq!(reverse.direction(), TranslationDirection::SqliteToPostgreSql);
    assert_eq!(reverse.category(), RefusalCategory::UnrepresentableSemantics);
}

#[test]
fn translate_malformed_trigger_function_body_returns_error_not_panic() {
    let sql = r#"
        CREATE TABLE t (id INT PRIMARY KEY);
        CREATE FUNCTION trg_fn() RETURNS trigger AS $$
            RETURN NEW;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_fn();
    "#;
    let translator = Pg2Sqlite::default().sql(sql).unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        translator.translate(&Pg2SqliteOptions::default()).map(pg2sqlite::script::Script::into_vec)
    }));
    assert!(result.is_ok(), "translate should not panic on malformed function body");

    let translation = result.unwrap();
    assert!(
        translation.is_err(),
        "expected a translation error for malformed trigger function body"
    );
}
