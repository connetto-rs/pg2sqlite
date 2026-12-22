//! Guards on `make_date`, `make_time`, `make_timestamp`, `greatest`, `least`,
//! `left`, `right`, and `cbrt`: each lowering names an operand in more than
//! one output position, so a volatile operand would be evaluated more often
//! than PostgreSQL evaluates it, and the copies would answer from draws
//! PostgreSQL never made.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

fn translate_err(pg: &str, options: &Pg2SqliteOptions) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect_err("expected refusal")
        .to_string()
}

/// `make_time(h, m, s)` names each argument in both the NULL-presence guard and
/// the format expression. A volatile argument for `s` would be evaluated four
/// times at runtime where PostgreSQL evaluates it once, answering a time whose
/// seconds component advances with each draw.
#[test]
fn make_time_refuses_volatile_seconds() {
    let err = translate_err("SELECT make_time(12, 0, random())", &Pg2SqliteOptions::default());
    assert!(err.contains("make_time"), "error should name make_time: {err}");
}
