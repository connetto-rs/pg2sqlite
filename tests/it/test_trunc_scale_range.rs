//! F35: the scales `trunc(x, n)` can actually be translated for.
//!
//! The translation multiplies by `10^n`, cuts to a whole number, and divides
//! back. That works only while the multiplied value still fits a 64-bit whole
//! number, and while `10^n` is a number a double can hold at all. Outside those
//! two bounds it used to answer wrongly in silence, and at a large enough scale
//! it built the factor one character at a time into a four gigabyte statement.
//!
//! Both bounds are properties of the destination, measured: `1e-323` is a
//! nonzero double and `1e-324` is zero, and `trunc(1.5, 18)` answers 1.5 while
//! `trunc(1.5, 19)` answers the saturated 64-bit maximum divided by the factor.
//!
//! Every expectation below was read off PostgreSQL 17 first. The tests run the
//! emitted SQL, because the whole defect was output that parses and answers the
//! wrong thing.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};
const FIXTURE: &str = "CREATE TABLE t (id INT PRIMARY KEY);";

fn translate(dml: &str) -> Result<Vec<String>, String> {
    helpers::translate_prefixed(FIXTURE, dml)
}

/// Runs the emitted script and returns the last statement's first column.
fn answer(dml: &str) -> String {
    let statements = translate(dml).expect("translate");
    let probe = statements.last().expect("a statement").clone();
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements[..statements.len() - 1] {
        connection.batch_execute(&format!("{statement};")).expect("emitted setup");
    }
    crate::helpers::raw_query::execute(&mut connection, "INSERT INTO t (id) VALUES (1)", [])
        .expect("row");
    crate::helpers::raw_query::query_value::<Option<String>>(
        &mut connection,
        &format!("SELECT CAST(({probe}) AS TEXT)"),
        [],
    )
    .unwrap_or_else(|error| panic!("emitted probe failed: {probe}: {error}"))
    .unwrap_or_else(|| panic!("emitted probe answered NULL: {probe}"))
}

fn refusal(dml: &str) -> String {
    translate(dml).expect_err("this scale cannot be translated")
}

// --- the negative side, which is exactly fixable ---------------------------

/// PostgreSQL answers 0. The factor used to round to a literal zero and the
/// emitted statement divided by it, so the answer was NULL.
#[test]
fn a_scale_past_ten_decimal_places_answers_zero_not_null() {
    assert_eq!(answer("SELECT trunc(12345.6, -11) FROM t;"), "0.0");
}

#[test]
fn literal_trunc_scales_outside_the_numeric_range_are_refused() {
    for (query, expected, math_available) in [
        ("SELECT trunc(12345.6, -324) FROM t;", "-324", false),
        ("SELECT trunc(12345.6, 19) FROM t;", "19", false),
        ("SELECT trunc(12345.6, 400) FROM t;", "400", true),
    ] {
        let error = if math_available {
            BothCatalogs::default()
                .sql(&format!("{FIXTURE}\n{query}"))
                .unwrap_or_else(|error| panic!("{query} {error}"))
                .translate_to_sql(&Pg2SqliteOptions::default().with_math_functions_available())
                .expect_err(query)
                .to_string()
        } else {
            refusal(query)
        };
        assert!(error.contains(expected), "{query} {error}");
    }
}
