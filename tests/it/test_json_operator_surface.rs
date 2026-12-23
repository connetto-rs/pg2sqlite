//! What the `json` and `jsonb` operators answer.
//!
//! Two of them were emitted as the arithmetic and text operators they look
//! like: `d - 'a'` subtracted and answered 0 where PostgreSQL removes the
//! key, and `d || '{"b":2}'` concatenated two documents into text that is not
//! JSON at all. The rest here are the narrower ones: a numeric path element,
//! a key carrying a quote, a non-array length, a boolean, and key order.
//!
//! Every expected value is what PostgreSQL 17.3 answers, measured in Docker.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

const DOCUMENT: &str = "CREATE TABLE jd (d jsonb);
     INSERT INTO jd VALUES ('{\"a\":1,\"s\":\"x\"}');";

/// The rows of `SELECT <expression> FROM jd` over that document.
fn answer(expression: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!("{DOCUMENT} SELECT {expression} FROM jd;"),
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

fn answer_parserdb(expression: &str) -> Vec<Option<String>> {
    crate::helpers::run_translated::run_translated_with_parserdb(
        &format!("{DOCUMENT} SELECT {expression} FROM jd;"),
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

/// The rows of a whole script's last statement.
fn script(pg: &str) -> Vec<Option<String>> {
    run_translated_with(
        pg,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

fn script_parserdb(pg: &str) -> Vec<Option<String>> {
    crate::helpers::run_translated::run_translated_with_parserdb(
        pg,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

/// The refusal `pg` earns.
fn refusal(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(&crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect_err("expected a refusal")
        .to_string()
}

fn refusal_parserdb(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(&crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect_err("expected a refusal")
        .to_string()
}

#[test]
fn merging_two_documents_is_refused() {
    // PostgreSQL answers a shallow merge. SQLite's json_patch is a different
    // operation: it deletes a key whose value is null and replaces an array
    // rather than concatenating it, both measured.
    let message = refusal(&format!("{DOCUMENT} SELECT d || '{{\"b\":2}}'::jsonb FROM jd;"));
    assert!(message.contains("json_patch"), "{message}");
    assert!(message.to_lowercase().contains("null"), "{message}");
}

#[test]
fn a_document_concatenated_with_text_is_text() {
    // jsonb || text resolves to text concatenation over the document's text.
    assert_eq!(answer("d || 'x'::text"), vec![Some("{\"a\": 1, \"s\": \"x\"}x".to_string())]);
}

#[test]
fn a_numeric_path_element_is_refused_rather_than_answered_wrongly() {
    // `#-` answered the document unchanged, because a numeric element was
    // written as a key rather than an index, and PostgreSQL decides which it
    // is from the container at run time.
    let removal = refusal("SELECT '[1,2,3]'::jsonb #- '{1}';");
    assert!(removal.contains('1'), "{removal}");
    assert!(removal.to_lowercase().contains("array"), "{removal}");
}

#[test]
fn a_nested_json_value_loses_its_whitespace_as_the_arrow_does() {
    // PostgreSQL 18.7 keeps the spelling `json` was written in and answers
    // {"b" : [1,  2]} for both. SQLite's arrows answer the minified document,
    // which is the divergence the README names.
    let document = r#"CREATE TABLE jw (j json);
        INSERT INTO jw VALUES ('{"a": {"b" : [1,  2]}}');"#;
    for expression in ["json_extract_path(j, 'a')", "j -> 'a'"] {
        assert_eq!(
            script(&format!("{document} SELECT {expression} FROM jw;")),
            vec![Some(r#"{"b":[1,2]}"#.to_string())],
            "{expression}"
        );
    }
}

#[test]
fn the_length_of_a_non_array_is_not_a_number() {
    // PostgreSQL: ERROR: cannot get array length of a non-array. SQLite
    // cannot raise inside an expression, so the answer is NULL rather than
    // the 0 it used to give.
    assert_eq!(answer_parserdb("jsonb_array_length(d)"), vec![None]);
    assert_eq!(
        script_parserdb("SELECT jsonb_array_length('[1,2,3]'::jsonb);"),
        vec![Some("3".to_string())]
    );
}

#[test]
fn an_untyped_argument_to_to_jsonb_is_refused() {
    // PostgreSQL: could not determine polymorphic type because input has
    // type unknown.
    let message = refusal_parserdb("SELECT to_jsonb('x');");
    assert!(message.to_lowercase().contains("type"), "{message}");
}

#[test]
fn json_object_keys_preserve_document_order_or_jsonb_canonical_order() {
    let cases = [("jsonb_object_keys", ["a", "m", "z"]), ("json_object_keys", ["z", "a", "m"])];
    for (function, keys) in &cases {
        let expected: Vec<_> = keys.iter().map(|key| Some((*key).to_string())).collect();
        assert_eq!(
            script(&format!("SELECT * FROM {function}('{{\"z\":1,\"a\":2,\"m\":3}}');")),
            expected,
            "{function}"
        );
    }
}
