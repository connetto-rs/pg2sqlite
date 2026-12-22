//! The nine statistical aggregates pass through to the destination's own
//! implementation, and refuse when the caller has not declared one.
//!
//! SQLite has none of them. They used to be lowered onto closed forms over
//! `avg`, `sum` and `count`, which cancel catastrophically: measured against
//! PostgreSQL 17, ten money values one cent apart around 123456789.01 gave
//! 2.0 where PostgreSQL gives 0.000824999, and fifty values of `1e9 + random()`
//! drove the population variance to -128, so the standard deviation over them
//! came back NULL. The closed forms also took the argument out of the call and
//! rebuilt a bare aggregate, which discarded `OVER` and `DISTINCT`.
//!
//! Every expected number below was read off PostgreSQL 17 in Docker before the
//! change went in.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, statistical_aggregates::STATISTICAL_AGGREGATES};

/// Options declaring all nine, which is what a caller who registered them
/// writes.
fn declared() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_user_defined_functions(STATISTICAL_AGGREGATES.iter().copied())
}

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec()
}

/// The closed forms are gone, so a bare `avg`/`sum` shape must never be
/// emitted again. This is what would silently return to the wrong numbers.
#[test]
fn no_statistical_aggregate_is_lowered_onto_avg_or_sum() {
    for name in STATISTICAL_AGGREGATES {
        let arguments =
            if ["covar_pop", "covar_samp", "corr"].contains(name) { "x, y" } else { "x" };
        let emitted = translate(
            &format!("CREATE TABLE t (x REAL, y REAL); SELECT {name}({arguments}) FROM t;"),
            &declared(),
        )
        .pop()
        .expect("a probe");
        assert_eq!(emitted, format!("SELECT {name}({arguments}) FROM t"), "{name}");
    }
}
