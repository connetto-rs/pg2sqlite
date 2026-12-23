//! What an expression over a `NUMERIC(p,s)` column answers, once the column
//! holds minor units.
//!
//! Arithmetic and comparison already honour the scaled representation. The
//! positions here did not: text, modulo, integer division, the integer and
//! float casts and one-argument rounding read the stored count instead of the
//! value, so `100.00 || 'x'` answered `10000x`. Every expected value below is
//! what PostgreSQL 17.3 prints for the same input, measured in Docker.
//!
//! The convention the answers follow, which `floor_numeric_of` states: an
//! expression whose PostgreSQL result has scale 0 is a plain integer, and one
//! that keeps a fractional part stays at the column's scale.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

/// The rows of `SELECT <expression> FROM z` over a two-column scaled table
/// holding `1.50` and `0.50`.
fn answer(expression: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!(
            "CREATE TABLE z (v numeric(10,2), w numeric(10,2));
             INSERT INTO z (v, w) VALUES (1.50, 0.50);
             SELECT {expression} FROM z;"
        ),
        &Pg2SqliteOptions::default(),
    )
}

/// The refusal `expression` earns over the same table.
fn refusal(expression: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!(
            "CREATE TABLE z (v numeric(10,2), w numeric(10,2));
             SELECT {expression} FROM z;"
        ))
        .expect("fixture parses")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("expected a refusal")
        .to_string()
}

#[test]
fn concatenating_two_numerics_is_refused_as_postgresql_refuses_it() {
    // PostgreSQL: operator does not exist: numeric || numeric.
    let message = refusal("v || w");
    assert!(message.contains("||"), "{message}");
}

#[test]
fn integer_division_brings_the_plain_operand_onto_the_scale() {
    // PostgreSQL: div(1.50, 2) is 0 and div(2, 1.50) is 1, both at scale 0.
    assert_eq!(answer("div(v, 2)"), vec![Some("0".to_string())]);
    assert_eq!(answer("div(2, v)"), vec![Some("1".to_string())]);
    assert_eq!(answer("div(v, w)"), vec![Some("3".to_string())]);
}

#[test]
fn numeric_display_scale_renders_rounding_and_remainders() {
    for (expression, expected) in [
        ("round(v, 1)::text", "1.5"),
        ("round(v, 5)::text", "1.50000"),
        ("trunc(v, 1)::text", "1.5"),
        ("trunc(v, 5)::text", "1.50000"),
        ("trunc(v, -20)::text", "0"),
        ("mod(v, 2)::text", "1.50"),
        ("(SELECT round(v, 1))::text", "1.5"),
        ("(v * 1.5)::text", "2.250"),
        ("(v + 0.125)::text", "1.625"),
    ] {
        assert_eq!(answer(expression), vec![Some(expected.to_string())], "{expression}");
    }
}
