//! Forward-translation helpers for integration tests, with the default and
//! the UTC request.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::{BothCatalogs, translate_on_server};

/// Asserts that translating `pg` with default options is refused, and that
/// the refusal names `needle`.
///
/// # Panics
///
/// Panics when parsing fails, when the translation succeeds, or when the
/// refusal does not name `needle`.
pub fn assert_refused(pg: &str, needle: &str) {
    let error = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect_err("should be refused at translation time");
    assert!(error.to_string().contains(needle), "refusal {error} should name {needle}");
}

pub fn assert_refused_parserdb(pg: &str, needle: &str) {
    let error = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect_err("should be refused at translation time");
    assert!(error.to_string().contains(needle), "refusal {error} should name {needle}");
}

/// Translates `pg` SQL with default options and joins all emitted statements
/// with newlines. Panics when parsing or translation fails.
///
/// Drop-in replacement for the boilerplate `fn translate` repeated across
/// test files.
pub fn translate_default(sql: &str) -> String {
    BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .unwrap()
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The statements `sql` translates to with default options over the server's
/// catalog alone.
///
/// # Errors
///
/// Returns the error parsing or translating `sql` raises.
pub fn translate_default_on_server(sql: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    translate_on_server(sql, &super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .map(|script| script.iter().map(ToString::to_string).collect())
}

pub fn translate_default_parserdb(sql: &str) -> String {
    Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .unwrap()
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Translates `pg` SQL with default options and returns the error message as a
/// string. Panics when the translation does not produce an error.
pub fn translate_default_err(sql: &str) -> String {
    BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .unwrap_err()
        .to_string()
}

pub fn translate_default_err_parserdb(sql: &str) -> String {
    Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&super::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .unwrap_err()
        .to_string()
}

/// Translates `pg` SQL with default options and returns the first emitted
/// query as a string. Panics when parsing or translation fails or when no
/// query is emitted.
pub fn translate_default_first_query(sql: &str) -> String {
    translate_default_statements_and_first_query(sql).1
}

/// Translates `pg` SQL under `options` and returns the emitted statements as
/// strings alongside the first emitted query as a string.
///
/// # Panics
///
/// Panics when parsing or translation fails or when the script emits no
/// query.
pub fn translate_statements_and_first_query(
    sql: &str,
    options: &Pg2SqliteOptions,
) -> (Vec<String>, String) {
    use sqlparser::ast::Statement;
    let statements =
        BothCatalogs::default().sql(sql).unwrap().translate(options).unwrap().into_vec();
    let first_query = statements
        .iter()
        .find(|s| matches!(s, Statement::Query(_)))
        .expect("script should emit a query")
        .to_string();
    (statements.iter().map(ToString::to_string).collect(), first_query)
}

pub fn translate_statements_and_first_query_parserdb(
    sql: &str,
    options: &Pg2SqliteOptions,
) -> (Vec<String>, String) {
    use sqlparser::ast::Statement;
    let statements = Pg2Sqlite::default().sql(sql).unwrap().translate(options).unwrap().into_vec();
    let first_query = statements
        .iter()
        .find(|s| matches!(s, Statement::Query(_)))
        .expect("script should emit a query")
        .to_string();
    (statements.iter().map(ToString::to_string).collect(), first_query)
}

/// [`translate_statements_and_first_query`] with default options.
pub fn translate_default_statements_and_first_query(sql: &str) -> (Vec<String>, String) {
    translate_statements_and_first_query(
        sql,
        &super::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

pub fn translate_default_statements_and_first_query_parserdb(sql: &str) -> (Vec<String>, String) {
    translate_statements_and_first_query_parserdb(
        sql,
        &super::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
}

/// [`translate_statements_and_first_query`] with default options for a server
/// whose `LC_CTYPE` is `C`, for a test folding ASCII text.
pub fn translate_ascii_statements_and_first_query(sql: &str) -> (Vec<String>, String) {
    translate_statements_and_first_query(
        sql,
        &super::case_fold_functions::with_ascii_builtins(super::jsonb_functions::with_functions(
            Pg2SqliteOptions::default(),
        )),
    )
}

/// [`translate_statements_and_first_query`] for a request whose `TimeZone` is
/// UTC, `sql` led by the role
/// [`utc_request`](super::deployment::utc_request) logs in as.
pub fn translate_utc_statements_and_first_query(sql: &str) -> (Vec<String>, String) {
    translate_statements_and_first_query(
        &super::deployment::utc_script(sql),
        &super::deployment::utc_request(),
    )
}
