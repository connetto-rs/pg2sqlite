//! `IS [NOT] JSON` translation onto SQLite's `json1` predicates.
//!
//! Every assertion executes the emitted SQL against in-memory SQLite.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// The fixture every predicate test shares: one well-formed object, one
/// well-formed array, one scalar, and one string that is not JSON at all.
const FIXTURE: &str = r#"CREATE TABLE docs (id INT PRIMARY KEY, payload TEXT);
INSERT INTO docs (id, payload) VALUES (1, '{"a": 1}');
INSERT INTO docs (id, payload) VALUES (2, '[1, 2]');
INSERT INTO docs (id, payload) VALUES (3, '7');
INSERT INTO docs (id, payload) VALUES (4, 'not json');
"#;

fn translate(pg: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(pg)?
        .translate_to_sql(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec)
}

fn translate_ok(pg: &str) -> String {
    translate(pg).expect("translation should succeed").join(";\n")
}

fn reject(pg: &str) -> String {
    translate(pg).expect_err("translation should be rejected").to_string()
}

/// Translate the fixture plus `predicate`, run it, and return the matching ids.
fn matching_ids(predicate: &str) -> Vec<i64> {
    let mut statements =
        translate(&format!("{FIXTURE}SELECT id FROM docs WHERE {predicate} ORDER BY id;"))
            .expect("translation should succeed");
    let probe = statements.pop().expect("script should emit a query");

    let mut conn =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        conn.batch_execute(&format!("{statement};"))
            .unwrap_or_else(|e| panic!("emitted setup failed: {e}\n{statement}"));
    }
    crate::helpers::raw_query::query(&mut conn, &probe, [])
        .unwrap_or_else(|error| panic!("emitted probe failed to run: {error}\n{probe}"))
        .iter()
        .map(|row| row.get::<i64>(0))
        .collect()
}

/// Before the predicate was translated it was emitted verbatim as
/// `payload IS JSON`, which SQLite cannot parse.

#[test]
fn json_predicates_match_document_shapes_and_negation() {
    let cases: &[(&str, &[i64], Option<&str>)] = &[
        ("payload IS JSON", &[1, 2, 3], None),
        ("payload IS NOT JSON", &[4], Some("NOT (json_valid(payload))")),
        ("payload IS JSON ARRAY", &[2], None),
        ("payload IS JSON OBJECT", &[1], None),
        ("payload IS JSON SCALAR", &[3], None),
        ("payload IS NOT JSON ARRAY", &[1, 3, 4], None),
    ];
    for (predicate, expected, emitted) in cases {
        if let Some(emitted) = emitted {
            let output = translate_ok(&format!("{FIXTURE}SELECT id FROM docs WHERE {predicate};"));
            assert!(output.contains(*emitted), "{predicate} {output}");
        }
        assert_eq!(matching_ids(predicate), *expected, "{predicate}");
    }
}

/// json1 keeps the last of a set of duplicate keys with no way to observe that
/// it did, so the uniqueness constraint cannot be answered rather than answered
/// wrongly.
#[test]
fn unique_keys_constraint_is_rejected() {
    for spelling in ["WITH UNIQUE KEYS", "WITHOUT UNIQUE KEYS"] {
        let err = reject(&format!(
            "{FIXTURE}SELECT id FROM docs WHERE payload IS JSON OBJECT {spelling};"
        ));
        assert!(err.contains("duplicate object keys"), "got: {err}");
    }
}
