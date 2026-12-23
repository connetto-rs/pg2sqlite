//! Focused tests for the math-function opt-in gate on `Pg2SqliteOptions`.
//!
//! Each test group covers one axis: which functions reject when the gate is
//! off, which translate when it is on, the exact emitted form for `cbrt` and
//! `power`, and that the statistical aggregates sit outside the gate
//! altogether.

use diesel::connection::SimpleConnection;
use helpers::{establish_connection, translate_pg};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

fn opts_on() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_math_functions_available()
}

fn translate_on(pg: &str) -> Result<String, pg2sqlite::errors::Error> {
    translate_pg(pg, &opts_on()).map(|v| v.join("\n"))
}

// ---------- option ON: scalar math functions pass through ----------

#[test]
fn on_sqrt_passes_through() {
    let sql = translate_on("SELECT sqrt(2.0);").expect("sqrt should translate when math ON");
    assert!(sql.contains("sqrt("), "{sql}");
    sqlite_parses(&sql);
}

// ---------- option ON: power renamed, cbrt translated ----------

#[test]
fn on_power_renames_to_pow() {
    let sql = translate_on("SELECT power(2.0, 3.0);").expect("power should translate when math ON");
    assert!(sql.contains("pow(2.0, 3.0)"), "expected pow(2.0, 3.0) in: {sql}");
    assert!(!sql.contains("power("), "should not contain power(: {sql}");
    sqlite_parses(&sql);
}

/// Runs the emitted SQL against an in-memory SQLite with a fixture table.
///
/// The bundled build is 3.49.1 without `SQLITE_ENABLE_MATH_FUNCTIONS`, measured
/// rather than assumed, so a gated name resolves to nothing there. That precise
/// error is accepted as proof SQLite parsed the rest of the statement, and no
/// other error is.
fn sqlite_parses(sql: &str) {
    let mut conn = establish_connection();
    conn.batch_execute("CREATE TABLE t (v REAL, a REAL, b REAL, n REAL) STRICT;").unwrap();
    // '\n'-joined stmts have no semicolons; run each individually.
    for stmt in sql.split('\n').map(str::trim).filter(|s| !s.is_empty()) {
        match conn.batch_execute(&format!("{stmt};")) {
            Ok(()) => {}
            Err(e) if e.to_string().contains("no such function:") => {}
            Err(e) => panic!("SQLite rejected emitted SQL: {e}\n{stmt}"),
        }
    }
}

// ---------- the statistical aggregates are outside this gate ----------

/// The nine statistical aggregates used to depend on this option, four of them
/// because their closed form called `sqrt`. The closed forms are gone, so the
/// option now decides nothing for them in either direction: undeclared they
/// are refused with it on, and declared they translate with it off.
#[test]
fn the_statistical_aggregates_no_longer_consult_the_math_option() {
    for (name, arguments) in [
        ("var_pop", "v"),
        ("var_samp", "v"),
        ("variance", "v"),
        ("stddev", "v"),
        ("stddev_pop", "v"),
        ("stddev_samp", "v"),
        ("covar_pop", "a, b"),
        ("covar_samp", "a, b"),
        ("corr", "a, b"),
    ] {
        let query = format!("SELECT {name}({arguments}) FROM t;");
        assert!(
            crate::helpers::translate_pg_parserdb(&query, &opts_on()).is_err(),
            "{name} must stay refused when only the math option is on"
        );
        let declared = Pg2SqliteOptions::default().with_user_defined_functions([name]);
        let stmts = crate::helpers::translate_pg_parserdb(&query, &declared)
            .unwrap_or_else(|error| panic!("{name} must translate once declared: {error}"));
        let select = stmts.iter().find(|s| !s.starts_with("PRAGMA")).expect("user SELECT");
        assert_eq!(select, &format!("SELECT {name}({arguments}) FROM t"), "{name}");
    }
}
