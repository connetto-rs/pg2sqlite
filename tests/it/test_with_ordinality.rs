//! `WITH ORDINALITY` must not reach the output, since SQLite has no such
//! clause: `SELECT * FROM t WITH ORDINALITY` is `near "ORDINALITY": syntax
//! error`.
//!
//! Two of the three table factors that carry the flag copied it through
//! unguarded. The third, `UNNEST`, was already handled, because forward
//! translation lowers it onto `json_each` and builds the ordinality column
//! itself.
//!
//! Worth knowing about the two that were not: `FROM <table> WITH ORDINALITY` is
//! not PostgreSQL at all, verified rejected by PostgreSQL 16 with `syntax error
//! at or near "WITH"`, since the clause is only allowed on a set-returning
//! function. It is reachable here only because `sqlparser` is more permissive,
//! so it is refused for the same reason the MySQL rename spellings are.
//! `FROM <function> WITH ORDINALITY` IS valid PostgreSQL, and it is refused
//! because there is nothing to attach the ordinality to: a set-returning
//! function in `FROM` has no SQLite form either.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

fn translate(pg: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(pg)?
        .translate_to_sql(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec)
}

fn translate_err(pg: &str) -> String {
    translate(pg).expect_err("expected a translation error").to_string()
}

const BASE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT);";

/// The function factor. Valid PostgreSQL, still refused, because the function
/// itself has no SQLite form to hang an ordinality column on.
#[test]
fn with_ordinality_on_a_function_is_rejected() {
    let error = translate_err(&format!(
        "{BASE} SELECT * FROM json_array_elements('[1,2]') WITH ORDINALITY;"
    ));
    assert!(
        error.to_uppercase().contains("ORDINALITY"),
        "the clause must be what is reported, not something else about the function: {error}"
    );
}
