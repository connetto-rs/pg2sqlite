//! `NUMERIC(p,s)` as an INTEGER scaled by `10^s`, per decision D1.
//!
//! Measured on PostgreSQL 16 over `NUMERIC(10,2)` columns holding 0.10 and
//! 0.20: `sum(price)` is 0.30 and `0.1 + 0.2 = 0.3` is TRUE. Measured on SQLite
//! 3.51.1 with the same columns mapped to REAL: the sum is
//! 0.30000000000000004 and the comparison is FALSE.
//!
//! Minor units make both exact, at the cost of a visible representation change:
//! the column now holds 10 and 20, and 0.30 reads as 30. R46g publishes the
//! scale through the manifest so a consumer can adapt.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;

use crate::helpers::{
    catalogs::BothCatalogs,
    run_translated as run_translated_helper,
    translate::{assert_refused, translate_default},
};

fn refuse(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("this declaration cannot be represented as a scaled integer")
        .to_string()
}

#[test]
fn overflowing_minor_unit_default_is_refused() {
    let error = refuse("CREATE TABLE t (x numeric(18,2) DEFAULT 92233720368547759);");
    assert!(error.contains("exceeds integer minor units"), "{error}");
}

#[test]
fn products_without_typmods_refuse_unrepresentable_storage_scales() {
    for expression in
        ["(abs(value) * abs(value))::text", "(abs(value) * abs(value) * abs(value))::text"]
    {
        let error = refuse(&format!(
            "CREATE TABLE amounts (id integer primary key, value numeric(18,18)); SELECT {expression} FROM amounts;"
        ));
        assert!(error.contains("18"), "{expression} {error}");
    }
}

/// SQLite promotes an overflowing integer to REAL with no error, so the bound
/// is the only thing that turns overflow into a failure. Measured:
/// `SELECT 9223372036854775807 + 1` answers 9.223372036854776e+18.
#[test]
fn the_precision_bound_is_emitted_and_enforced() {
    let sql = translate_default("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(4,2));");
    assert!(sql.contains("9999"), "expected the 10^p - 1 bound as a literal: {sql}");

    let error = run_translated_or_error(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(4,2));
         INSERT INTO t VALUES (1, 1000);
         SELECT price FROM t;",
    )
    .expect_err("a value past the declared precision must fail");
    assert!(error.contains("CHECK"), "expected the bound to reject it, got: {error}");
}

/// i64 holds 10^18 - 1 but not 10^19 - 1, so 19 digits cannot be a scaled
/// integer and silently degrading to REAL is what this item removes.
#[test]
fn a_precision_past_eighteen_is_refused() {
    assert_refused("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(19,2));", "19");
    assert!(
        translate_default("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(18,2));")
            .contains("price INTEGER"),
        "18 is the last one that fits"
    );
}

/// Bare NUMERIC has arbitrary unconstrained scale, so there is no `10^s` to
/// scale by and choosing one would corrupt data.
#[test]
fn a_bare_numeric_or_decimal_is_refused() {
    for declaration in ["NUMERIC", "DECIMAL", "DEC"] {
        let error = refuse(&format!("CREATE TABLE t (id INT PRIMARY KEY, price {declaration});"));
        assert!(
            error.to_lowercase().contains("scale"),
            "the error must say what is missing, got: {error}"
        );
    }
}

fn run_translated_or_error(pg: &str) -> Result<Vec<Option<String>>, String> {
    std::panic::catch_unwind(|| run_translated_with(pg, &Pg2SqliteOptions::default())).map_err(
        |payload| {
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(ToString::to_string))
                .unwrap_or_default()
        },
    )
}

#[test]
fn numeric_product_overflow_checks_unscaled_numeric_and_signed_integer_limits() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE samples (amount numeric(18,0), factor bigint);
             INSERT INTO samples VALUES
               (1, 9223372036854775807),
               (1, -9223372036854775808),
               (0, -9223372036854775808),
               (1, NULL);
             SELECT amount * factor FROM samples;",
            &Pg2SqliteOptions::default(),
        ),
        vec![
            Some("9223372036854775807".to_string()),
            Some("-9223372036854775808".to_string()),
            Some("0".to_string()),
            None,
        ]
    );
    let error = run_translated_or_error(
        "CREATE TABLE samples (amount numeric(18,0), factor bigint);
         INSERT INTO samples VALUES (-1, -9223372036854775808);
         SELECT amount * factor FROM samples;",
    )
    .expect_err("negating the minimum integer must fail");
    assert!(error.contains("integer overflow"), "{error}");
}

#[test]
fn numeric_product_overflow_refuses_to_duplicate_volatile_operands() {
    assert_refused(
        "CREATE TABLE samples (amount numeric(18,6));
         SELECT amount * CAST(random() AS bigint) FROM samples;",
        "may answer a different value",
    );
}

/// A cast moves the point. Measured on PostgreSQL 16: `1.005::numeric(10,2)` is
/// 1.01 and `(-1.005)::numeric(10,2)` is -1.01, so the rounding is away from
/// zero on both signs, where SQLite's integer division truncates toward it.
#[test]
fn a_cast_rescales_and_rounds_away_from_zero() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, fine NUMERIC(10,3));
         INSERT INTO t VALUES (1, 1.005), (2, -1.005), (3, 2.675);
         SELECT CAST(fine AS NUMERIC(10,2)) FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        vec![Some("101".to_string()), Some("-101".to_string()), Some("268".to_string())],
        "1.005 to 1.01, -1.005 to -1.01, 2.675 to 2.68, all in minor units"
    );
}

/// The same scaling at a comparison site, which is where a missed literal
/// silently returns no rows rather than failing.
#[test]
fn a_decimal_literal_is_scaled_in_a_comparison() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 19.99);
         SELECT count(*) FROM t WHERE price = 19.99 AND price > 19.98 AND price < 20;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// Arguments held at different scales are brought to the scale the call
/// answers on, which PostgreSQL reaches by giving the call the common type.
/// Left alone, the coarser column's minor units are read as the finer
/// column's and the answer is off by a factor of a hundred.
#[test]
fn arguments_of_a_scale_preserving_call_are_brought_to_one_scale() {
    let rows = run_translated_with(
        "CREATE TABLE m (id INT PRIMARY KEY, cents NUMERIC(10,2), micros NUMERIC(10,4));
         INSERT INTO m VALUES (1, NULL, 1.5000), (2, 2.00, NULL);
         SELECT coalesce(cents, micros) FROM m ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        vec![Some("15000".to_string()), Some("20000".to_string())],
        "1.5 and 2.0, both at scale 4"
    );
}

/// The refusal division already carries for two columns. A literal divisor
/// used to slip past it and emit `price / 200`, which truncates to zero.
#[test]
fn dividing_a_numeric_by_a_literal_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
              SELECT price / 2 FROM t;",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("division has no faithful form, whatever the divisor is")
        .to_string();
    assert!(error.contains("scale"), "the error must explain why, got: {error}");
}

/// A literal carrying more decimals than the column can hold is a translation
/// error rather than a silent round, since PostgreSQL would round and the
/// author probably meant a different scale.
#[test]
fn a_literal_finer_than_the_column_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
              INSERT INTO t VALUES (1, 19.999);",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("19.999 does not fit a scale of 2")
        .to_string();
    assert!(error.contains("19.999"), "the error must name the literal, got: {error}");
}

/// Addition needs both sides at one scale. Measured on PostgreSQL 16 with
/// `a NUMERIC(10,2) = 1.50` and `b NUMERIC(10,4) = 2.2500`: `a + b` is 3.7500
/// and `a - b` is -0.7500, both at the greater of the two scales.
#[test]
fn addition_brings_both_sides_to_one_scale() {
    const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, a NUMERIC(10,2), b NUMERIC(10,4));
         INSERT INTO t VALUES (1, 1.50, 2.2500);";
    let sum =
        run_translated_with(&format!("{TABLE} SELECT a + b FROM t;"), &Pg2SqliteOptions::default());
    assert_eq!(sum, vec![Some("37500".to_string())], "3.7500 at scale 4");
    let difference =
        run_translated_with(&format!("{TABLE} SELECT a - b FROM t;"), &Pg2SqliteOptions::default());
    assert_eq!(difference, vec![Some("-7500".to_string())], "-0.7500 at scale 4");
}

/// Multiplication lands at the sum of the scales with no rescaling, which is
/// what makes minor units elegant here: PostgreSQL answers 3.375000 for
/// `1.50 * 2.2500`, scale 6, and the integer product is already that.
#[test]
fn multiplication_lands_at_the_sum_of_the_scales() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, a NUMERIC(5,2), b NUMERIC(5,4));
         INSERT INTO t VALUES (1, 1.50, 2.2500);
         SELECT a * b FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("3375000".to_string())], "3.375000 at scale 6");
}

/// A default the translator cannot land as one number at the column's scale is
/// refused rather than guessed, the same rule as an over-precise literal.
/// PostgreSQL evaluates `(1.0 + 0.5)` to 1.50 at insert time, which minor
/// units cannot reproduce without evaluating arithmetic at translate time.
#[test]
fn a_computed_default_on_a_scaled_column_is_refused() {
    let error = BothCatalogs::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2) DEFAULT (1.0 + 0.5));")
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a computed default cannot be scaled at translate time")
        .to_string();
    assert!(error.contains("price"), "the refusal must name the column, got: {error}");
}
