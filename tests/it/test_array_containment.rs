//! R2-16: array `@>` / `<@` containment operators.
//!
//! PostgreSQL array containment ignores multiplicity: `{1} @> {1,1}` is true.
//! The operators are distinct from jsonb containment: for declared array
//! columns under `ArrayRepresentation::Json` a `NOT EXISTS` / `json_each`
//! rewrite is faithful; for jsonb the refusal must name jsonb specifically.
//!
//! PostgreSQL ground truth measured on postgres:18-alpine:
//!   ARRAY[1,2,3] @> ARRAY[1,2]    -> true
//!   ARRAY[1,2,3] @> ARRAY[1,4]    -> false
//!   ARRAY[1,2]   @> ARRAY[1,1]    -> true  (duplicates ignored)
//!   ARRAY[1,2]   @> ARRAY[]::int[]-> true  (empty right side)
//!   ARRAY[1,2]   <@ ARRAY[1,2,3]  -> true
//!   ARRAY[3]     <@ ARRAY[1,2]    -> false

use diesel::{QueryableByName, RunQueryDsl, sql_query, sql_types};
use helpers::establish_connection;
use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions};

use crate::{helpers, helpers::catalogs::BothCatalogs};

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json)
}

/// Translate a single PG statement with the array representation enabled,
/// skipping the leading dialect pragma.
fn tr(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&opts())
        .expect("translate")
        .into_vec()
        .into_iter()
        .find(|s| !s.starts_with("PRAGMA"))
        .expect("at least one statement")
}

#[derive(QueryableByName, Debug)]
struct ScalarInt {
    #[diesel(sql_type = sql_types::Integer)]
    r: i32,
}

#[test]
fn array_containment_ignores_duplicates_and_contains_empty_arrays() {
    for (name, query, expected) in &[
        ("duplicates", "SELECT (ARRAY[1,2] @> ARRAY[1,1])::int AS r", 1),
        ("empty array", "SELECT (ARRAY[1,2] @> ARRAY[]::int[])::int AS r", 1),
    ] {
        let translated = tr(query);
        let mut connection = establish_connection();
        // Execute the emitted expression under test.
        let rows = sql_query(&translated)
            .load::<ScalarInt>(&mut connection)
            .unwrap_or_else(|error| panic!("{name} {error}"));
        assert_eq!(rows[0].r, *expected, "{name} {translated}");
    }
}

// Schema for the column-based tests: a table with an int[] column.

/// The existing jsonb-containment refusal message must name jsonb specifically.
/// Previously both array and jsonb cases shared the same generic message; after
/// the fix, the jsonb path says "jsonb" and the array path succeeds.
#[test]
fn jsonb_at_arrow_refusal_names_jsonb() {
    // Use default opts (no array representation) so both operands look like
    // jsonb.
    let err = BothCatalogs::default()
        .sql("SELECT '{\"a\":1}'::jsonb @> '{}'::jsonb")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("jsonb containment must be refused")
        .to_string();
    assert!(
        err.to_lowercase().contains("jsonb"),
        "refusal for jsonb @> must name jsonb, got: {err}"
    );
}
