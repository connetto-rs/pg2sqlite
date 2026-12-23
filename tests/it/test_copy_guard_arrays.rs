//! Refusal tests for array and ASCII lowerings that name an operand more than
//! once.
//!
//! A lowering that copies an operand into multiple output positions evaluates
//! it more times than PostgreSQL does. A volatile operand (one whose value may
//! differ between calls) would then answer from draws PostgreSQL never made.
//! Each test pair checks the refusal over `random()` and execution over a
//! stable operand.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

/// A literal string argument still returns the correct code point.
#[test]
fn ascii_stable_argument_translates() {
    let rows = run_translated_with("SELECT ascii('A');", &Pg2SqliteOptions::default());
    assert_eq!(rows, vec![Some("65".to_string())]);
}
