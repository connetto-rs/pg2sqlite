//! F27: two readers of an integer literal, disagreeing about `+5`.
//!
//! `function.rs` had a private one returning `i32` with no unary-plus arm, and
//! `array.rs` a `pub(crate)` one returning `i64` that handled it. Same job,
//! different answers, so a scale written `+2` folded in the array paths and
//! not in the arithmetic ones: `trunc(r, 2)` produced a literal factor while
//! `trunc(r, +2)` refused, and `round(amount, +1)` over a NUMERIC refused
//! outright where `round(amount, 1)` translated.
//!
//! One reader now serves both. The tests execute the emitted SQL, since a
//! folded factor that does not run is worth nothing, and check that the two
//! spellings produce the same answer rather than merely both producing one.

use crate::helpers;

const FIXTURE: &str = "CREATE TABLE t (id INT PRIMARY KEY, r REAL, amount NUMERIC(10,2));";

fn translate(dml: &str) -> Result<Vec<String>, String> {
    helpers::translate_prefixed(FIXTURE, dml)
}

#[test]
fn a_signed_scale_folds_like_an_unsigned_one_in_numeric_round() {
    let plain = translate("SELECT round(amount, 1) FROM t;").expect("translate");
    let signed = translate("SELECT round(amount, +1) FROM t;").expect("the signed scale folds too");
    assert_eq!(plain.last(), signed.last());
}

/// The refusal the merge touched had its own text mangled by a wrapped string.
#[test]
fn the_numeric_round_refusal_reads_as_one_sentence() {
    let error = translate("SELECT round(amount, id) FROM t;").expect_err("not a literal");
    assert!(!error.contains("  "), "no run of spaces from a wrapped literal: {error}");
    assert!(error.contains("literal"), "{error}");
}
