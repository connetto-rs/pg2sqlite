//! `cbrt` of a negative number is negative, not NULL.
//!
//! The lowering was `pow(x, 1.0/3.0)`, and IEEE `pow` of a negative base with
//! a non-integer exponent is NaN, which SQLite answers as NULL. So
//! `cbrt(-8)` came back empty where PostgreSQL answers -2.
//!
//! Taking the root of the magnitude and putting the sign back answers both
//! halves of the domain. It is not bit-exact against PostgreSQL, whose `cbrt`
//! calls the correctly rounded C function while `pow` is not correctly
//! rounded, so a value that is not a perfect cube agrees to about fifteen
//! significant figures rather than exactly.
//!
//! Every expected value below was read off PostgreSQL 17.

use diesel::Connection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{catalogs::BothCatalogs, raw_query::FromCell};

#[diesel::declare_sql_function]
extern "SQL" {
    fn pow(
        base: diesel::sql_types::Nullable<diesel::sql_types::Double>,
        exponent: diesel::sql_types::Nullable<diesel::sql_types::Double>,
    ) -> diesel::sql_types::Nullable<diesel::sql_types::Double>;
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_math_functions_available()
}

fn translate(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&options())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a probe statement")
}

fn translate_parserdb(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&options())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a probe statement")
}

/// The bundled SQLite is built without the math functions, so `pow` is
/// registered here. `abs` and `sign` are core and need nothing.
fn evaluate<T: FromCell>(pg: &str) -> T {
    let probe = translate(pg);
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    pow_utils::register_impl(&mut connection, |base: Option<f64>, exponent: Option<f64>| {
        base.zip(exponent).map(|(base, exponent)| base.powf(exponent))
    })
    .expect("register pow");
    crate::helpers::raw_query::query_value::<T>(&mut connection, &probe, [])
        .unwrap_or_else(|error| panic!("emitted probe failed: {error}\n{probe}"))
}

#[test]
fn a_null_operand_stays_null() {
    assert_eq!(evaluate::<Option<f64>>("SELECT cbrt(NULL);"), None);
}

/// Cubing the answer gets the operand back, which is the property the shape
/// exists to hold and which the old lowering broke for every negative value.
#[test]
fn cubing_the_answer_returns_the_operand() {
    for operand in [-8.0, -1.5, -0.001, 0.0, 0.001, 1.5, 8.0] {
        let root: f64 = evaluate(&format!("SELECT cbrt({operand});"));
        let cubed = root * root * root;
        assert!(
            (cubed - operand).abs() < 1e-12 * operand.abs().max(1.0),
            "cbrt({operand}) = {root}, cubed back to {cubed}"
        );
    }
}

#[test]
fn cbrt_still_needs_the_math_functions_option() {
    let error = BothCatalogs::default()
        .sql("SELECT cbrt(-8);")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("cbrt needs the math functions");
    assert!(error.to_string().contains("with_math_functions_available"), "{error}");
}

/// The emitted form is valid PostgreSQL as well, since PostgreSQL has all
/// three functions, so reading it back cannot fail even though it does not
/// recover the `cbrt` spelling.
#[test]
fn the_emitted_shape_reverses_to_valid_postgresql() {
    let translator = Pg2Sqlite::default().sql("CREATE TABLE t(x REAL);").expect("parse");
    let schema = translator.build_schema().expect("build the schema");
    let restored = translator
        .reverse_sql(
            &format!("{};", translate_parserdb("SELECT cbrt(x) FROM t;")),
            &schema,
            &options(),
        )
        .expect("reverse translate")
        .pop()
        .expect("a statement")
        .to_string();
    assert!(restored.contains("sign(x)") && restored.contains("abs(x)"), "{restored}");
}
