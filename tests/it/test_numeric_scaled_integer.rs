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

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{
    manifest::ColumnStorage,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};
use run_translated_helper::run_translated_with;

use crate::helpers::{
    run_translated as run_translated_helper,
    translate::{assert_refused, translate_default},
};

fn refuse(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("this declaration cannot be represented as a scaled integer")
        .to_string()
}

#[test]
fn hexadecimal_default_emits_decimal_minor_units() {
    let sql = translate_default("CREATE TABLE t (x numeric(5,2) DEFAULT 0x1);");
    assert!(sql.contains("DEFAULT 100"), "{sql}");
    assert_eq!(
        run_translated_with(
            "CREATE TABLE t (x numeric(5,2) DEFAULT 0x1);
             INSERT INTO t DEFAULT VALUES;
             SELECT x FROM t;",
            &Pg2SqliteOptions::default(),
        ),
        [Some("100".to_string())]
    );
}

#[test]
fn exponent_default_rounds_at_scale_zero() {
    for (literal, expected) in [("1.5e0", "2"), ("-1.5e0", "-2")] {
        let sql = translate_default(&format!("CREATE TABLE t (y numeric(5,0) DEFAULT {literal});"));
        assert!(sql.contains(&format!("DEFAULT {expected}")), "{sql}");
        assert_eq!(
            run_translated_with(
                &format!(
                    "CREATE TABLE t (y numeric(5,0) DEFAULT {literal});
                     INSERT INTO t DEFAULT VALUES;
                     SELECT y FROM t;"
                ),
                &Pg2SqliteOptions::default(),
            ),
            [Some(expected.to_string())]
        );
    }
}

#[test]
fn quoted_exponent_default_emits_minor_units() {
    let sql = translate_default("CREATE TABLE t (x numeric(5,2) DEFAULT '1e-2');");
    assert!(sql.contains("DEFAULT 1"), "{sql}");
    assert_eq!(
        run_translated_with(
            "CREATE TABLE t (x numeric(5,2) DEFAULT '1e-2');
             INSERT INTO t DEFAULT VALUES;
             SELECT x FROM t;",
            &Pg2SqliteOptions::default(),
        ),
        [Some("1".to_string())]
    );
}

#[test]
fn bigint_default_emits_minor_units() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE t (x numeric(12,2) DEFAULT 2147483648);
             INSERT INTO t DEFAULT VALUES;
             SELECT x FROM t;",
            &Pg2SqliteOptions::default(),
        ),
        [Some("214748364800".to_string())]
    );
}

#[test]
fn negated_computed_default_is_refused() {
    let error = refuse("CREATE TABLE t (x numeric(5,2) DEFAULT -(1 + 2));");
    assert!(error.contains("DEFAULT"), "{error}");
}

#[test]
fn overflowing_minor_unit_default_is_refused() {
    let error = refuse("CREATE TABLE t (x numeric(18,2) DEFAULT 92233720368547759);");
    assert!(error.contains("exceeds integer minor units"), "{error}");
}

#[test]
fn overflowing_scale_zero_default_is_refused() {
    let error = refuse("CREATE TABLE t (x numeric(18,0) DEFAULT 9223372036854775808);");
    assert!(error.contains("exceeds an integer"), "{error}");
}

#[test]
fn overflowing_numeric_product_default_is_refused() {
    let error = refuse("CREATE TABLE t (x numeric(18,2) DEFAULT 1e131071);");
    assert!(error.contains("overflow"), "{error}");
}

#[test]
fn excessively_fine_literal_multiplier_is_refused() {
    let error =
        refuse("CREATE TABLE t (x numeric(18,1)); SELECT x * 0.0000000000000000001 FROM t;");
    assert!(error.contains("scale"), "{error}");
}

#[test]
fn quoted_exponent_insert_emits_minor_units() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE t (x numeric(5,2));
             INSERT INTO t VALUES ('1e-2');
             SELECT x FROM t;",
            &Pg2SqliteOptions::default(),
        ),
        [Some("1".to_string())]
    );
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

#[test]
fn rounding_scale_expansion_checks_minor_unit_overflow() {
    for expression in ["round(value,5)", "trunc(value,5)"] {
        let error = run_translated_or_error(&format!(
            "CREATE TABLE amounts (id integer primary key, value numeric(18,2));
             INSERT INTO amounts VALUES (1, 9999999999999999.99);
             SELECT {expression} FROM amounts;"
        ))
        .expect_err("the expanded minor units exceed an integer");
        assert!(error.contains("overflow"), "{expression} {error}");
    }
}

#[test]
fn a_scaled_numeric_becomes_an_integer() {
    let stmts = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let sql = stmts.join("\n");
    assert!(sql.contains("price INTEGER"), "expected a scaled integer column: {sql}");
    assert!(!sql.to_uppercase().contains("REAL"), "REAL is what loses the exactness: {sql}");
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    for s in &stmts {
        conn.batch_execute(&format!("{s};")).unwrap();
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

/// `NUMERIC(p)` is scale 0 in PostgreSQL, so it is already a plain integer.
#[test]
fn an_unscaled_numeric_is_a_plain_integer() {
    let stmts = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, n NUMERIC(10));")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let sql = stmts.join("\n");
    assert!(sql.contains("n INTEGER"), "{sql}");
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    for s in &stmts {
        conn.batch_execute(&format!("{s};")).unwrap();
    }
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

/// The requirement D1 exists to serve, stated as PostgreSQL states it.
#[test]
fn exact_decimal_arithmetic_holds() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, a NUMERIC(10,2), b NUMERIC(10,2));
         INSERT INTO t VALUES (1, 0.10, 0.20);
         SELECT sum(a) + sum(b) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("30".to_string())], "minor units, so 0.30 reads as 30");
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
fn numeric_product_without_typmod_rejects_runtime_overflow() {
    let error = run_translated_or_error(
        "CREATE TABLE samples (amount numeric(10,2));
         INSERT INTO samples VALUES (99999999.99);
         SELECT (amount + amount) * amount FROM samples;",
    )
    .expect_err("the minor-unit product exceeds the integer range");
    assert!(error.contains("integer overflow"), "{error}");
}

#[test]
fn numeric_product_overflow_rejects_unrepresentable_intermediates_before_rescaling() {
    for product in ["amount * factor", "factor * amount", "amount * 1000000", "1000000 * amount"] {
        for amount in ["123456789012.123457", "-123456789012.123457"] {
            let error = run_translated_or_error(&format!(
                "CREATE TABLE samples (amount numeric(18,6), factor integer);
                 INSERT INTO samples VALUES ({amount}, 1000000);
                 SELECT ({product})::bigint FROM samples;"
            ))
            .expect_err("an overflowing minor-unit product must fail");
            assert!(error.contains("integer overflow"), "{product} returned {error}");
        }
    }
}

#[test]
fn numeric_product_overflow_preserves_fitting_products_and_nulls() {
    for product in ["amount * factor", "amount * 1000000", "1000000 * amount"] {
        assert_eq!(
            run_translated_with(
                &format!(
                    "CREATE TABLE samples (amount numeric(18,6), factor integer);
                     INSERT INTO samples VALUES
                       (1234567.123457, 1000000),
                       (-1234567.123457, 1000000),
                       (0, 1000000),
                       (NULL, 1000000);
                     SELECT ({product})::bigint FROM samples;"
                ),
                &Pg2SqliteOptions::default(),
            ),
            vec![
                Some("1234567123457".to_string()),
                Some("-1234567123457".to_string()),
                Some("0".to_string()),
                None,
            ]
        );
    }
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

#[test]
fn numeric_product_overflow_rounds_fitting_products_without_overflowing_the_bias() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE samples (amount numeric(18,6), factor integer);
             INSERT INTO samples VALUES
               (922337203685.477580, 10),
               (-922337203685.477580, 10);
             SELECT (amount * factor)::bigint FROM samples;",
            &Pg2SqliteOptions::default(),
        ),
        vec![Some("9223372036855".to_string()), Some("-9223372036855".to_string())]
    );
}

#[test]
fn numeric_product_overflow_checks_two_unscaled_numeric_operands() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE samples (amount numeric(18,0), factor numeric(18,0));
             INSERT INTO samples VALUES (2, 3);
             SELECT amount * factor FROM samples;",
            &Pg2SqliteOptions::default(),
        ),
        vec![Some("6".to_string())]
    );
    let error = run_translated_or_error(
        "CREATE TABLE samples (amount numeric(18,0), factor numeric(18,0));
         INSERT INTO samples VALUES (999999999999999999, 10);
         SELECT amount * factor FROM samples;",
    )
    .expect_err("an unscaled numeric product must remain an integer");
    assert!(error.contains("integer overflow"), "{error}");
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

/// An integer is a whole number, so casting it up is an exact multiply.
#[test]
fn a_cast_from_an_integer_multiplies_up() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t VALUES (1, 7);
         SELECT CAST(n AS NUMERIC(10,2)) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("700".to_string())], "7 becomes 7.00, which is 700 minor units");
}

/// A decimal literal written against a scaled column has to be scaled too, at
/// translation time, or the INSERT stores a float into an INTEGER column and
/// STRICT rejects it.
#[test]
fn a_decimal_literal_is_scaled_on_insert() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 19.99), (2, 5), (3, -0.05);
         SELECT price FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        vec![Some("1999".to_string()), Some("500".to_string()), Some("-5".to_string())]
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

#[test]
fn signed_decimal_literals_are_scaled_in_comparisons() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, -1.50), (2, 1.50);
         SELECT count(*) FROM t WHERE price = -1.50 OR price = +1.50;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("2".to_string())]);
}

/// The same scaling where the comparison is against an aggregate, which keeps
/// its operand's scale. Left unscaled, `sum(price) > 19.98` compares 1999
/// against 19.98 and answers every row.
#[test]
fn a_literal_is_scaled_against_a_scale_preserving_aggregate() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 19.99);
         SELECT count(*) FROM (SELECT id FROM t GROUP BY id
                               HAVING sum(price) = 19.99 AND max(price) > 19.98
                                  AND min(price) < 20);",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// An `IN` list is a comparison spelled another way.
#[test]
fn a_literal_is_scaled_in_an_in_list() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 19.99), (2, 5.00);
         SELECT count(*) FROM t WHERE price IN (19.99, 1.25);",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

#[test]
fn literals_are_scaled_in_a_between() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 19.99), (2, 5.00);
         SELECT count(*) FROM t WHERE price BETWEEN 19.00 AND 20.00;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// A literal beside a scaled column inside a scale-preserving call is on that
/// column's scale too: `coalesce(price, 9.99)` answers 9.99, which is 999
/// minor units, not 9.99 of them.
#[test]
fn a_literal_argument_is_scaled_inside_a_scale_preserving_call() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, NULL);
         SELECT coalesce(price, 9.99) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("999".to_string())]);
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

#[test]
fn a_literal_argument_is_scaled_in_nullif_and_greatest() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 1.50);
         SELECT nullif(price, 1.50) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![None], "1.50 equals the stored value, so the answer is NULL");

    let greatest = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 1.50);
         SELECT greatest(price, 2.50) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(greatest, vec![Some("250".to_string())], "2.50, which is 250 minor units");
}

/// The refusal division already carries for two columns. A literal divisor
/// used to slip past it and emit `price / 200`, which truncates to zero.
#[test]
fn dividing_a_numeric_by_a_literal_is_refused() {
    let error = Pg2Sqlite::default()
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
    let error = Pg2Sqlite::default()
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

/// A product needing more than 18 digits cannot be held, and rescaling it
/// silently would change the value, so it is refused with both operand types
/// named.
#[test]
fn a_product_past_the_precision_ceiling_is_refused() {
    let error = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, a NUMERIC(10,2), b NUMERIC(10,2));
              SELECT a * b FROM t;",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("20 digits do not fit")
        .to_string();
    assert!(error.contains("NUMERIC(10,2)"), "the error must name the operands, got: {error}");
}

/// PostgreSQL picks a division result scale from both operand precisions,
/// measured as `NUMERIC(10,2) / integer` answering at scale 20, and SQLite's
/// integer division truncates toward zero on top of that. Any scale chosen here
/// would disagree by a different amount for every pair of operands, so the
/// operation is refused rather than approximated.
#[test]
fn dividing_two_numerics_is_refused() {
    let error = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, a NUMERIC(10,2), b NUMERIC(10,2));
              SELECT a / b FROM t;",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("division has no faithful form")
        .to_string();
    assert!(error.contains("scale"), "the error must explain why, got: {error}");
}

/// `sum`, `min`, and `max` keep the operand's scale, so they need nothing
/// beyond the representation itself.
#[test]
fn scale_preserving_aggregates_stay_exact() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 0.10), (2, 0.20), (3, 19.99);
         SELECT sum(price) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("2029".to_string())], "20.29 at scale 2, exactly");
}

/// Ordering is native integer ordering, which is the same order as the decimal
/// values, unlike a TEXT representation.
#[test]
fn ordering_is_numeric() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 9.90), (2, 10.10), (3, 2.00);
         SELECT group_concat(price) FROM (SELECT price FROM t ORDER BY price);",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("200,990,1010".to_string())], "2.00, 9.90, 10.10");
}

/// `round(numeric, n)` becomes integer arithmetic, which is where R35's `trunc`
/// fix has to agree: both round away from zero on a negative operand, measured
/// on PostgreSQL 16 as `round(-2.5, 0) = -3` and `round(1.005, 2) = 1.01`.
/// Rounding to no places answers a whole number, so the result is at scale 0
/// like `floor`, `ceil` and `trunc`, not at the column's.
#[test]
fn round_matches_postgres_on_both_signs() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, v NUMERIC(10,3));
         INSERT INTO t VALUES (1, 2.500), (2, -2.500), (3, 1.005);
         SELECT round(v, 0) FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        vec![Some("3".to_string()), Some("-3".to_string()), Some("1".to_string())],
        "3, -3 and 1, at scale 0, which is the scale PostgreSQL answers at"
    );
}

/// A consumer reading `price` gets 1999 where PostgreSQL gave 19.99, so the
/// representation has to be discoverable rather than guessed. The manifest
/// already describes the logical-to-physical mapping, so it carries the scale.
#[test]
fn the_manifest_publishes_the_scale() {
    let manifest = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2), note TEXT);")
        .expect("parse")
        .translation_manifest(&Pg2SqliteOptions::default())
        .expect("manifest")
        .tables;

    let table = manifest.iter().find(|entry| entry.logical == "t").expect("the table");
    let scaled: Vec<_> = table
        .columns
        .iter()
        .filter_map(|column| {
            match column.storage {
                ColumnStorage::MinorUnits { scale } => Some((column.name.as_str(), scale)),
                _ => None,
            }
        })
        .collect();
    assert_eq!(scaled, vec![("price", 2)], "only the NUMERIC column carries a scale");
}

/// An `UPDATE` writes into the same scaled column an `INSERT` does, so the same
/// literal has to mean the same thing. Measured on PostgreSQL 16: after
/// `UPDATE ... SET price = 1.50` the column reads 1.50, and after
/// `SET price = 3` it reads 3.00.
#[test]
fn a_literal_is_scaled_on_update() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 2.00), (2, 2.00), (3, 2.00);
         UPDATE t SET price = 1.50 WHERE id = 1;
         UPDATE t SET price = 3 WHERE id = 2;
         UPDATE t SET price = -1.50 WHERE id = 3;
         SELECT price FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        vec![Some("150".to_string()), Some("300".to_string()), Some("-150".to_string())],
        "1.50, 3.00 and -1.50 in minor units"
    );
}

/// The tuple spelling of the same assignment. SQLite accepts
/// `SET (a, b) = (1, 2)`, measured on 3.51.1, so the only thing that can go
/// wrong with it is the scaling.
#[test]
fn a_literal_is_scaled_in_a_tuple_assignment() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 0, 2.00);
         UPDATE t SET (n, price) = (7, 1.50) WHERE id = 1;
         SELECT n || ':' || price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        vec![Some("7:1.50".to_string())],
        "the plain column is untouched, the scaled one moves"
    );
}

/// The upsert's assignment list is the same write through a different door.
#[test]
fn a_literal_is_scaled_in_an_upsert_assignment() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 2.00);
         INSERT INTO t VALUES (1, 9.99) ON CONFLICT (id) DO UPDATE SET price = 1.50;
         SELECT price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("150".to_string())], "the DO UPDATE literal is scaled too");
}

/// A maintenance trigger body is an `UPDATE` this crate builds itself, so it
/// needs the same treatment rather than its own.
#[test]
fn a_literal_is_scaled_in_a_trigger_row_assignment() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         CREATE FUNCTION f() RETURNS TRIGGER AS $$
         BEGIN
             NEW.price := 1.50;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f();
         INSERT INTO t VALUES (1, 0, 2.00);
         UPDATE t SET n = 1 WHERE id = 1;
         SELECT price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("150".to_string())], "the trigger's literal is scaled");
}

/// The same refusal the insert path gives, so the two doors answer alike.
#[test]
fn a_literal_finer_than_the_column_is_refused_on_update() {
    let error = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
             UPDATE t SET price = 19.999 WHERE id = 1;",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("19.999 does not fit a scale of 2")
        .to_string();
    assert!(error.contains("19.999"), "the error must name the literal, got: {error}");
}

/// Guards the fix rather than testing it. Arithmetic is scaled by the
/// expression translator, which already brings a literal operand onto the
/// column's scale, so the new assignment-level scaling must leave it alone
/// rather than multiply it a second time.
#[test]
fn an_arithmetic_assignment_is_not_scaled_twice() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 2.00);
         UPDATE t SET price = price + 1 WHERE id = 1;
         SELECT price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("300".to_string())], "2.00 plus 1 is 3.00, which is 300");
}

/// Guards the fix. A column with no scale must keep its literal untouched.
#[test]
fn a_plain_integer_column_is_not_scaled_on_update() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t VALUES (1, 0);
         UPDATE t SET n = 3 WHERE id = 1;
         SELECT n FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("3".to_string())], "a plain INTEGER column stores 3");
}

/// The declared `DEFAULT` writes into the same scaled column every statement
/// does, so it has to land in minor units. Unscaled it either dies on the
/// first omitting insert, `cannot store REAL value in INTEGER column`, or
/// stores a hundredth of the PostgreSQL value.
#[test]
fn a_declared_default_is_scaled() {
    let rows = run_translated_with(
        "CREATE TABLE t (
             id INT PRIMARY KEY,
             a NUMERIC(10,2) DEFAULT 1.50,
             b NUMERIC(10,2) DEFAULT 5,
             c NUMERIC(10,2) DEFAULT -1.50
         );
         INSERT INTO t (id) VALUES (1);
         SELECT a || '|' || b || '|' || c FROM t;",
        &Pg2SqliteOptions::default(),
    );
    // Concatenation renders the decimal PostgreSQL renders, which is what
    // the server answers for this query: a default landing unscaled would
    // read 0.01 here.
    assert_eq!(rows, vec![Some("1.50|5.00|-1.50".to_string())], "as PostgreSQL prints them");
}

/// PostgreSQL coerces a quoted default, `DEFAULT '1.50'` reads back 1.50, and
/// a parenthesised literal is the same literal, so both spellings scale.
/// Measured on PostgreSQL 16.
#[test]
fn a_quoted_or_parenthesised_default_is_scaled() {
    let rows = run_translated_with(
        "CREATE TABLE t (
             id INT PRIMARY KEY,
             a NUMERIC(10,2) DEFAULT '1.50',
             b NUMERIC(10,2) DEFAULT (2.50)
         );
         INSERT INTO t (id) VALUES (1);
         SELECT a || '|' || b FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1.50|2.50".to_string())], "both spellings are the literal");
}

/// Guards the fix. `DEFAULT NULL` is result-neutral and must survive, and a
/// scale-zero NUMERIC and a plain INTEGER take no scaling at all.
#[test]
fn null_and_unscaled_defaults_are_untouched() {
    let rows = run_translated_with(
        "CREATE TABLE t (
             id INT PRIMARY KEY,
             a NUMERIC(10,2) DEFAULT NULL,
             b NUMERIC(10,0) DEFAULT 5,
             c INT DEFAULT 7
         );
         INSERT INTO t (id) VALUES (1);
         SELECT coalesce(a, -1) || '|' || b || '|' || c FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(
        rows,
        // `coalesce(a, -1)` renders at the column's scale, where PostgreSQL
        // prints `-1`: its coalesce drops the type modifier, so the value is
        // the same and the text is not. Recorded rather than chased.
        vec![Some("-1.00|5|7".to_string())],
        "the column kept its NULL, and the coalesce fallback reads at that column's scale, so \
         -1 is -1.00, which is -100 minor units; 5 and 7 take no scaling"
    );
}

/// A default the translator cannot land as one number at the column's scale is
/// refused rather than guessed, the same rule as an over-precise literal.
/// PostgreSQL evaluates `(1.0 + 0.5)` to 1.50 at insert time, which minor
/// units cannot reproduce without evaluating arithmetic at translate time.
#[test]
fn a_computed_default_on_a_scaled_column_is_refused() {
    let error = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2) DEFAULT (1.0 + 0.5));")
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a computed default cannot be scaled at translate time")
        .to_string();
    assert!(error.contains("price"), "the refusal must name the column, got: {error}");
}

/// The malformed quoted spelling PostgreSQL itself rejects at CREATE TABLE,
/// measured on PostgreSQL 16: invalid input syntax for type numeric.
#[test]
fn a_malformed_quoted_default_is_refused() {
    let error = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, price NUMERIC(10,2) DEFAULT 'abc');")
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("PostgreSQL rejects this declaration too")
        .to_string();
    assert!(error.contains("price"), "the refusal must name the column, got: {error}");
}

// ---------------------------------------------------------------------------
// INSERT ... SELECT scaling (R112)
// ---------------------------------------------------------------------------

/// The SELECT spelling of an insert must store what the VALUES spelling
/// stores. Before the fix the projected literal reached the STRICT table at
/// face value, so a fractional literal failed as a REAL into an INTEGER
/// column and a whole number stored a hundredfold too small.
#[test]
fn an_insert_select_literal_is_scaled_like_values() {
    let select = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         INSERT INTO t SELECT 1, 0, 1.50;
         SELECT price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    let values = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         INSERT INTO t VALUES (1, 0, 1.50);
         SELECT price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(select, values, "the two spellings of the same insert must agree");
    assert_eq!(select, vec![Some("150".to_string())]);
}

/// An alias on the projection does not change the value, so `1.50 AS price`
/// scales exactly like the bare literal.
#[test]
fn an_aliased_projected_literal_is_scaled() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         INSERT INTO t SELECT 1, 0, 1.50 AS price;
         SELECT price FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("150".to_string())]);
}

/// Every arm of a set operation feeds the same target columns, so the
/// literals of each arm scale, exactly as every VALUES row does.
#[test]
fn every_arm_of_a_set_operation_scales() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         INSERT INTO t SELECT 1, 0, 1.50 UNION ALL SELECT 2, 0, 2.50;
         SELECT price FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("150".to_string()), Some("250".to_string())]);
}

/// Guards the fix. A projected column is already in minor units and a
/// computed projection cannot be scaled without guessing, so a SELECT from
/// another table passes through untouched, wildcard and named alike.
#[test]
fn a_select_from_another_table_is_unchanged() {
    let rows = run_translated_with(
        "CREATE TABLE src (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         CREATE TABLE t (id INT PRIMARY KEY, n INT, price NUMERIC(10,2));
         INSERT INTO src VALUES (1, 0, 1.50);
         INSERT INTO t SELECT * FROM src;
         INSERT INTO t SELECT id + 1, n, price FROM src;
         SELECT price FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("150".to_string()), Some("150".to_string())]);
}

// ---------------------------------------------------------------------------
// DEC, the standard alias for DECIMAL (R114)
// ---------------------------------------------------------------------------

/// `DEC` is standard SQL and valid PostgreSQL, one type under three
/// spellings, so the three must translate byte for byte across DDL, insert,
/// and update. Before the fix `DEC(10,2)` fell to the catch-all refusal.
#[test]
fn dec_is_decimal_under_another_name() {
    let spell = |ty: &str| {
        translate_default(&format!(
            "CREATE TABLE t (id INT PRIMARY KEY, price {ty});
             INSERT INTO t VALUES (1, 19.99);
             UPDATE t SET price = 5.50 WHERE price = 19.99;"
        ))
    };
    let dec = spell("DEC(10,2)");
    assert_eq!(dec, spell("DECIMAL(10,2)"), "byte for byte across DDL, insert, and update");
    assert_eq!(dec, spell("NUMERIC(10,2)"));
}

/// The same literal scaling the other spellings get, asserted by execution:
/// the stored value is minor units and a comparison literal scales too.
#[test]
fn a_dec_column_scales_across_the_pipeline() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, price DEC(10,2));
         INSERT INTO t VALUES (1, 19.99);
         SELECT price FROM t WHERE price = 19.99;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1999".to_string())]);
}

/// The cast path dispatches on the same destructure, so a cast to `DEC`
/// rescales and rounds away from zero exactly as a cast to `NUMERIC` does.
#[test]
fn a_cast_to_dec_rescales_like_decimal() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, fine NUMERIC(10,3));
         INSERT INTO t VALUES (1, 1.005), (2, -1.005);
         SELECT CAST(fine AS DEC(10,2)) FROM t ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("101".to_string()), Some("-101".to_string())]);
}

/// The manifest reads the declared type through its own match, so a `DEC`
/// column must publish its scale like its synonyms.
#[test]
fn the_manifest_publishes_a_dec_scale() {
    let manifest = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, price DEC(10,2), note TEXT);")
        .expect("parse")
        .translation_manifest(&Pg2SqliteOptions::default())
        .expect("manifest")
        .tables;

    let table = manifest.iter().find(|entry| entry.logical == "t").expect("the table");
    let scaled: Vec<_> = table
        .columns
        .iter()
        .filter_map(|column| {
            match column.storage {
                ColumnStorage::MinorUnits { scale } => Some((column.name.as_str(), scale)),
                _ => None,
            }
        })
        .collect();
    assert_eq!(scaled, vec![("price", 2)], "only the DEC column carries a scale");
}

// ── M10: NUMERIC(p,0) DEFAULT with a fractional literal ──────────────────────

/// M10: NUMERIC(10,0) DEFAULT 5.5 must round the default to 6 at translation
/// time. PostgreSQL's rule is half-away from zero (5.5 rounds to 6). The
/// current emission keeps DEFAULT 5.5, which SQLite STRICT rejects at the
/// first defaulted INSERT with "cannot store REAL value in INTEGER column".
#[test]
fn scale_zero_fractional_default_rounds_to_integer() {
    let result = run_translated_or_error(
        "CREATE TABLE t (
             id INT PRIMARY KEY,
             n NUMERIC(10,0) DEFAULT 5.5
         );
         INSERT INTO t (id) VALUES (1);
         SELECT n FROM t;",
    );
    assert!(
        result.is_ok(),
        "defaulted INSERT into a scale-0 NUMERIC column must succeed: {result:?}"
    );
    assert_eq!(result.unwrap(), vec![Some("6".to_string())], "5.5 rounds to 6 half-away from zero");
}

/// M10: the same rule on the negative side (half-away from zero means -5.5
/// rounds to -6, not -5).
#[test]
fn scale_zero_negative_fractional_default_rounds_away_from_zero() {
    let result = run_translated_or_error(
        "CREATE TABLE t (
             id INT PRIMARY KEY,
             n NUMERIC(10,0) DEFAULT -5.5
         );
         INSERT INTO t (id) VALUES (1);
         SELECT n FROM t;",
    );
    assert!(result.is_ok(), "defaulted INSERT with negative default must succeed: {result:?}");
    assert_eq!(
        result.unwrap(),
        vec![Some("-6".to_string())],
        "-5.5 rounds to -6 half-away from zero"
    );
}
