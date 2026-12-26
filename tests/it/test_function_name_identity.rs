//! Which written form of a name this crate may claim as a PostgreSQL built-in.
//!
//! The translator used to read the last segment of a function or type name,
//! lowercase it, and look that up, which made three different names one:
//!
//! - `"RANDOM"()`, a function the script defines itself and which returns 42 in
//!   PostgreSQL 17.3, came out as the built-in random-fraction rewrite.
//! - `app.random()`, returning 7 in PostgreSQL, came out the same way.
//! - `SELECT app.upper(name)` passed through untouched, and SQLite refuses that
//!   with `near "(": syntax error`, since it has no schema-qualified function
//!   call at all. Even `main.abs(-1)` over a real attached database is a syntax
//!   error.
//!
//! PostgreSQL keeps the capitals of a delimited identifier, so only a spelling
//! that quoting leaves alone can name a catalogue entry. Measured on 17.3:
//! `"random"()` and `pg_catalog.now()` resolve to the built-ins, `"NOW"()` does
//! not exist.
//!
//! Types take the quoting half of that rule and not the prefix half, because an
//! extension may be installed into a named schema, which is why
//! `public.vector` maps to `BLOB` and must keep doing so.
use diesel::Connection;
use helpers::translate_pg as translate;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

fn refusal(pg: &str, options: &Pg2SqliteOptions) -> String {
    match translate(pg, options) {
        Ok(emitted) => panic!("translation should have refused, emitted: {emitted:?}"),
        Err(error) => error.to_string(),
    }
}

fn refusal_parserdb(pg: &str, options: &Pg2SqliteOptions) -> String {
    match crate::helpers::translate_pg_parserdb(pg, options) {
        Ok(emitted) => panic!("translation should have refused, emitted: {emitted:?}"),
        Err(error) => error.to_string(),
    }
}

/// Runs the single emitted user statement and answers its first column as text.
fn run_one(pg: &str, options: &Pg2SqliteOptions) -> String {
    let emitted = translate(pg, options).expect("translation succeeds");
    let probe = emitted
        .iter()
        .find(|s| !s.starts_with("PRAGMA"))
        .unwrap_or_else(|| panic!("expected a user statement in: {emitted:?}"));
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    helpers::raw_query::query_value::<String>(&mut connection, probe, [])
        .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{probe}"))
}

const OWN_RANDOM: &str = r#"
CREATE FUNCTION "RANDOM"() RETURNS INT AS $$ SELECT 42 $$ LANGUAGE sql;
SELECT "RANDOM"();
"#;

const QUALIFIED_RANDOM: &str = "
CREATE SCHEMA app;
CREATE FUNCTION app.random() RETURNS INT AS $$ BEGIN RETURN 7; END $$ LANGUAGE plpgsql;
SELECT app.random();
";

#[test]
fn builtin_identity_respects_quoted_case_declarations_and_catalog_prefixes() {
    enum Expectation {
        Refusal(&'static [&'static str]),
        Statements(&'static [&'static str]),
        Value(&'static str),
    }
    for (input, declared, expected) in &[
        (OWN_RANDOM, false, Expectation::Refusal(&["RANDOM", "with_user_defined_functions"])),
        (
            OWN_RANDOM,
            true,
            Expectation::Statements(&["PRAGMA case_sensitive_like = 1", r#"SELECT "RANDOM"()"#]),
        ),
        (r#"SELECT "upper"('abc') AS v;"#, false, Expectation::Value("ABC")),
        (
            "SELECT pg_catalog.now() AS v;",
            false,
            Expectation::Statements(&[
                "PRAGMA case_sensitive_like = 1",
                "SELECT strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now') AS v",
            ]),
        ),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            let options = if *declared {
                Pg2SqliteOptions::default().with_user_defined_functions(["random"])
            } else {
                Pg2SqliteOptions::default()
            };
            match expected {
                Expectation::Refusal(parts) => {
                    let message = refusal(input, &options);
                    assert!(parts.iter().all(|part| message.contains(*part)), "{input} {message}");
                }
                Expectation::Statements(expected) => {
                    let emitted = translate(input, &options)
                        .unwrap_or_else(|error| panic!("{input} {error}"));
                    assert_eq!(emitted, *expected, "{input}");
                }
                Expectation::Value(expected) => {
                    assert_eq!(run_one(input, &options), *expected, "{input}");
                }
            }
        });
        if let Err(failure) = outcome {
            panic!("{input} declared={declared} {failure:?}");
        }
    }
}

#[test]
fn a_schema_qualified_call_is_refused_for_want_of_syntax() {
    let message = refusal(QUALIFIED_RANDOM, &Pg2SqliteOptions::default());
    assert!(
        message.contains("app.random") && message.contains("schema-qualified"),
        "the refusal should name the call and why SQLite cannot carry it, got: {message}"
    );

    let declared = Pg2SqliteOptions::default().with_user_defined_functions(["random"]);
    let emitted = translate(QUALIFIED_RANDOM, &declared).expect("the destination registers it");
    assert_eq!(emitted.last().map(String::as_str), Some("SELECT random()"));
}

#[test]
fn a_quoted_type_name_quoting_leaves_alone_still_maps() {
    let emitted = helpers::catalogs::translate_on_server(
        r#"CREATE EXTENSION vector; CREATE TABLE t (id INT PRIMARY KEY, v "vector"(3));"#,
        &Pg2SqliteOptions::default(),
    )
    .expect(r#""vector" names the pgvector type"#)
    .into_vec();
    assert!(
        emitted[2].to_string().contains("v BLOB"),
        "the column should still store the vector as a blob, got: {emitted:?}"
    );
}

#[test]
fn a_quoted_type_name_carrying_a_capital_is_not_the_extension_type() {
    let message = refusal_parserdb(
        r#"CREATE TABLE t (id INT PRIMARY KEY, v "Vector"(3));"#,
        &Pg2SqliteOptions::default(),
    );
    assert!(
        message.contains("no SQLite equivalent") && message.contains("Vector"),
        "the refusal should name the type as written, got: {message}"
    );
}
