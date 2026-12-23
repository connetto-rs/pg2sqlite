//! A cast over an `ARRAY[...]` constructor reaches every element.
//!
//! PostgreSQL applies `ARRAY[...]::T[]` element by element, so on PostgreSQL 16
//! `ARRAY['2024-01-01 10:00:00+02']::timestamptz[]` is
//! `{"2024-01-01 08:00:00+00"}`, the same array `ARRAY['...'::timestamptz]`
//! builds.

use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions, UuidRepresentation};
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

const TABLE: &str = "CREATE TABLE z (id INT PRIMARY KEY, ats TIMESTAMPTZ[], ts TIMESTAMP[], \
                     d DATE[], t TIME[], iv INTERVAL[], ids UUID[], n INT[], dd DATE[][]);";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_array_representation(ArrayRepresentation::Json)
        .with_uuid_representation(UuidRepresentation::Text)
}

fn select(expression: &str) -> Option<String> {
    run_translated_with(&format!("SELECT {expression};"), &options())
        .into_iter()
        .next()
        .expect("one row")
}

/// The column after `write`, which is a statement writing row 1.
fn stored(write: &str, column: &str) -> Option<String> {
    run_translated_with(
        &format!("{TABLE} {write} SELECT {column} FROM z WHERE id = 1;"),
        &options(),
    )
    .into_iter()
    .next()
    .expect("one row")
}

const INSTANT: &str = r#"["2024-01-01 08:00:00.000000+00:00"]"#;

#[test]
fn a_cast_array_holds_the_utc_instant() {
    for value in [
        "ARRAY['2024-01-01 10:00:00+02']::timestamptz[]",
        "CAST(ARRAY['2024-01-01 10:00:00+02'] AS timestamptz[])",
        "(ARRAY['2024-01-01 10:00:00+02'])::timestamptz[]",
    ] {
        assert_eq!(select(value).as_deref(), Some(INSTANT), "{value}");
    }
}

/// PostgreSQL ignores declared dimensions, so `date[]` and `date[][]` cast a
/// nested constructor alike.
#[test]
fn a_nested_constructor_casts_its_inner_elements() {
    for array_type in ["date[][]", "date[]"] {
        assert_eq!(
            stored(
                &format!(
                    "INSERT INTO z (id, dd) VALUES \
                     (1, ARRAY[ARRAY['2024-1-1'], ARRAY['2024-1-2']]::{array_type});"
                ),
                "dd"
            )
            .as_deref(),
            Some(r#"[["2024-01-01"],["2024-01-02"]]"#),
            "{array_type}"
        );
    }
}
