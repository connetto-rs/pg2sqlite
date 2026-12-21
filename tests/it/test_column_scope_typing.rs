//! Which table a column reference resolves to before its declared type is
//! read.
//!
//! The translator used to drop the qualifier and scan every table in the schema
//! for a column of that name, insisting they all agree. Three measured
//! consequences, one per direction plus a false alarm:
//!
//! - `to_json(a.payload)` with `a.payload JSON` and `b.payload TEXT` declared
//!   refused as ambiguous, advising the caller to qualify a reference that was
//!   already qualified.
//! - With only `b.payload JSON` declared, `to_json(a.payload)` over an
//!   undeclared `a` emitted `json(a.payload)`, which fails at runtime with
//!   `malformed JSON` over real text. An unrelated table decided the type.
//! - Reading `json_type(b.payload)` back over a `jsonb` column gave
//!   `json_typeof`, which PostgreSQL rejects with `function json_typeof(jsonb)
//!   does not exist`. `jsonb_typeof` answers `object`.
//!
//! Resolution now runs in the scope of the enclosing query, or of the table a
//! definition belongs to, and a reference the scope cannot answer is refused
//! rather than guessed.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use helpers::translate_pg as translate;
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};

use crate::helpers;

/// Applies every emitted statement but the last, then answers the last one's
/// first column.
fn run(pg: &str) -> String {
    let mut emitted =
        translate(pg, &Pg2SqliteOptions::default()).expect("translation should succeed");
    let probe = emitted.pop().expect("the script emits at least one statement");
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &emitted {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted setup failed: {error}\n{statement}"));
    }
    crate::helpers::raw_query::query_value::<String>(&mut connection, &probe, [])
        .unwrap_or_else(|error| panic!("emitted probe failed: {error}\n{probe}"))
}

fn reverse(sqlite: &str, ddl: &str) -> Result<String, Error> {
    let translator = Pg2Sqlite::default().sql(ddl)?;
    let schema = translator.build_schema()?;
    let statements = translator.reverse_sql(sqlite, &schema, &Pg2SqliteOptions::default())?;
    Ok(statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
}

#[test]
fn a_qualified_reference_reads_its_own_table() {
    let value = run(r#"
        CREATE TABLE a (payload JSON);
        CREATE TABLE b (payload TEXT);
        INSERT INTO a VALUES ('{"k":1}');
        SELECT to_json(a.payload) FROM a;
    "#);
    assert_eq!(
        value, r#"{"k":1}"#,
        "a JSON column is read as a document, not quoted into a string"
    );
}

/// A name a `USING` or `NATURAL` join merges reads at the type its two
/// joined columns meet at.
#[test]
fn a_merged_join_column_reads_its_sides_type() {
    for join in ["JOIN b USING (flag)", "LEFT JOIN b USING (flag)", "NATURAL JOIN b"] {
        let value = run(&format!(
            "CREATE TABLE a (flag BOOLEAN);
             CREATE TABLE b (flag BOOLEAN);
             INSERT INTO a VALUES (TRUE);
             INSERT INTO b VALUES (TRUE);
             SELECT to_json(flag)::text FROM a {join};"
        ));
        assert_eq!(value, "true", "{join}");
    }
}

#[test]
fn a_jsonb_column_reverses_to_the_jsonb_function() {
    let emitted = reverse(
        "SELECT json_array_length(b.payload) FROM b",
        "CREATE TABLE a (payload JSON); CREATE TABLE b (payload JSONB);",
    )
    .expect("reverse translation should succeed");
    assert_eq!(emitted, "SELECT jsonb_array_length(b.payload) FROM b");
}
