//! `floor`, `ceil`, and `trunc` over a `NUMERIC(p,s)` column.
//!
//! A `NUMERIC(10,2)` column stores `1.50` as `150` (minor units). Before this
//! fix, the three functions ran on the raw stored integer, so `floor(1.50)`
//! answered `150` where PostgreSQL answers `1`.
//!
//! All expected values were read from PostgreSQL 17 before the fix was written.

use crate::helpers::run_translated::run_translated_default;

const FIXTURE: &str = "
    CREATE TABLE t (id INT PRIMARY KEY, amount NUMERIC(10,2));
    INSERT INTO t VALUES
        (1,  1.50),
        (2, -1.50),
        (3,  0.25),
        (4,  1.55),
        (5, -0.25),
        (6,  2.00);
";

#[test]
fn integral_numeric_rounding_follows_postgresql_signed_rules() {
    for (function, expected) in
        [("floor", ["1", "-2", "0"]), ("ceil", ["2", "-1", "1"]), ("trunc", ["1", "-1", "0"])]
    {
        let rows = run_translated_default(&format!(
            "{FIXTURE}
         SELECT {function}(amount) FROM t WHERE id IN (1, 2, 3) ORDER BY id;"
        ));
        assert_eq!(rows, expected.map(|value| Some(value.to_string())).to_vec(), "{function}");
    }
}

/// `floor` over a REAL column uses CASE WHEN — no math functions needed.
#[test]
fn floor_of_real_column_works_without_math_functions() {
    let rows = run_translated_default(
        "CREATE TABLE r (id INT PRIMARY KEY, x REAL);
         INSERT INTO r VALUES (1, 1.7), (2, -1.7);
         SELECT floor(x) FROM r ORDER BY id;",
    );
    assert_eq!(
        rows,
        vec![Some("1".to_string()), Some("-2".to_string())],
        "floor(REAL) via CASE WHEN gives INTEGER"
    );
}

// ── trunc (two-argument) ─────────────────────────────────────────────────────

/// Two-argument `trunc` stores the requested minor-unit scale.
#[test]
fn trunc_two_arg_of_numeric_column_answers_like_postgres() {
    let rows = run_translated_default(&format!(
        "{FIXTURE}
         SELECT trunc(amount, 1) FROM t WHERE id IN (4, 2) ORDER BY id;"
    ));
    assert_eq!(rows, vec![Some("-15".to_string()), Some("15".to_string())],);
}

/// `trunc(amount, -1)` truncates to the tens place.
/// `trunc(1.55, -1)` = `0` in PostgreSQL.
#[test]
fn trunc_two_arg_negative_scale_of_numeric() {
    let rows = run_translated_default(&format!(
        "{FIXTURE}
         SELECT trunc(amount, -1) FROM t WHERE id = 4;"
    ));
    // trunc(1.55, -1) = 0 in PostgreSQL
    assert_eq!(rows, vec![Some("0".to_string())], "trunc(1.55, -1) = 0");
}
