//! `ARRAY[e1, ..., en] <@ ARRAY(<subquery>)` and its mirror
//! `ARRAY(<subquery>) @> ARRAY[e1, ..., en]`, which ask whether every element
//! is among the subquery's rows. Both translate as
//! `coalesce(e1 IN (<subquery>) AND ... AND en IN (<subquery>), false)`, since
//! PostgreSQL answers false, never `NULL`, for a `NULL` element or a `NULL`
//! row. Any other operand beside `ARRAY(<subquery>)` stays refused.

use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions, SessionVariableMapping};

use crate::{
    helpers,
    helpers::deployment::{caller, deployment},
};

const SCHEMA: &str = "
CREATE TABLE projects (id TEXT PRIMARY KEY, owner TEXT NOT NULL);
CREATE TABLE edges (id TEXT PRIMARY KEY, organization_id TEXT NOT NULL, parent_id TEXT);
";

/// An array column, which needs `ArrayRepresentation::Json` to be stored.
const TAGGED: &str = "CREATE TABLE tagged (id TEXT PRIMARY KEY, tags TEXT[]);";

fn options(representation: Option<ArrayRepresentation>) -> Pg2SqliteOptions {
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment([], [caller("app.user_id", "text")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "app_user"));
    match representation {
        Some(representation) => options.with_array_representation(representation),
        None => options,
    }
}

fn translate(
    statements: &str,
    options: &Pg2SqliteOptions,
) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    helpers::translate_pg(&format!("{SCHEMA}{statements}"), options)
}

fn refusal(statements: &str) -> String {
    let statements = format!("{TAGGED}{statements}");
    match translate(&statements, &options(Some(ArrayRepresentation::Json))) {
        Ok(output) => panic!("{statements}\nwas translated: {}", output.join("\n")),
        Err(error) => error.to_string(),
    }
}

/// The other operand has to be the `ARRAY[...]` constructor whose elements the
/// memberships test, and the refusal says so instead of failing on `array()`.
#[test]
fn containment_beside_anything_but_a_constructor_is_refused() {
    for statement in [
        "SELECT id FROM edges WHERE ARRAY[organization_id, parent_id]::text[] <@ ARRAY(SELECT id FROM projects);",
        "SELECT id FROM tagged WHERE tags <@ ARRAY(SELECT owner FROM projects);",
        "SELECT id FROM edges WHERE ARRAY(SELECT id FROM projects) <@ ARRAY[organization_id];",
        "SELECT id FROM edges WHERE ARRAY[organization_id] @> ARRAY(SELECT id FROM projects);",
    ] {
        let error = refusal(statement);
        assert!(
            error.contains("ARRAY[e1, e2]"),
            "{statement}\nrefused without naming the constructor: {error}"
        );
    }
}
