//! F22: the PostgreSQL-only index clauses the translation drops in silence.
//!
//! `CreateIndex::translate` drops four things a `PostgreSqlDialect` parse can
//! actually deliver, and said nothing about any of them. Under D2 a drop that
//! cannot change a result is still reportable, which is what the operator-class
//! site next door already does.
//!
//! The index still applies and still enforces what it enforced, so these are
//! warnings rather than refusals. The tests assert the emitted DDL runs as well
//! as the warning being raised, since a warning about SQL nobody executes is
//! worth nothing.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{prelude::Pg2SqliteOptions, warnings::TranslationWarning};

use crate::helpers::catalogs::BothCatalogs;

const FIXTURE: &str = "CREATE TABLE ic (a INT, b INT, c TEXT);";

/// Translates, runs every emitted statement, and returns the warnings.
fn warnings_for(ddl: &str) -> Vec<TranslationWarning> {
    let report = BothCatalogs::default()
        .sql(&format!("{FIXTURE}\n{ddl}"))
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate");

    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in report.script.iter() {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted statement failed: {statement}: {error}"));
    }
    report.warnings
}

fn downgrade(warnings: &[TranslationWarning], construct: &str) -> (String, String, String) {
    for warning in warnings {
        if let TranslationWarning::LossyDowngrade { construct: kind, from, to, reason, .. } =
            warning
            && kind == construct
        {
            return (from.clone(), to.clone(), reason.clone());
        }
    }
    panic!("no LossyDowngrade for {construct} in {warnings:?}");
}

fn drop_reason(warnings: &[TranslationWarning], construct: &str) -> String {
    for warning in warnings {
        if let TranslationWarning::LossyDrop { construct: kind, reason } = warning
            && kind == construct
        {
            return reason.clone();
        }
    }
    panic!("no LossyDrop for {construct} in {warnings:?}");
}

#[test]
fn dropped_index_clauses_report_their_effects() {
    enum ExpectedWarning<'a> {
        Included(&'a str, &'a str, &'a str),
        Method(&'a str, &'a str, &'a str),
        Dropped(&'a str, &'a [&'a str]),
    }
    for (statement, expected) in &[
        (
            "CREATE INDEX i ON ic (a) INCLUDE (b);",
            ExpectedWarning::Included("b", "a", "index-only"),
        ),
        (
            "CREATE INDEX i ON ic USING hash (a);",
            ExpectedWarning::Method("hash", "tree", "default"),
        ),
        (
            "CREATE INDEX CONCURRENTLY i ON ic (a);",
            ExpectedWarning::Dropped("CREATE INDEX CONCURRENTLY", &["lock"]),
        ),
        (
            "CREATE INDEX i ON ic (a) WITH (fillfactor = 70);",
            ExpectedWarning::Dropped("index storage parameters", &["fillfactor", "storage"]),
        ),
    ] {
        let warnings = warnings_for(statement);
        match expected {
            ExpectedWarning::Included(column, key, consequence) => {
                let (from, to, reason) = downgrade(&warnings, "index INCLUDE");
                assert!(from.contains(*column), "{statement} {from}");
                assert!(to.contains(*key), "{statement} {to}");
                assert!(reason.contains(*consequence), "{statement} {reason}");
            }
            ExpectedWarning::Method(method, tree, default) => {
                let (from, to, _) = downgrade(&warnings, "index method");
                assert!(from.to_lowercase().contains(*method), "{statement} {from}");
                assert!(
                    to.to_lowercase().contains(*tree) || to.contains(*default),
                    "{statement} {to}"
                );
            }
            ExpectedWarning::Dropped(construct, consequences) => {
                let reason = drop_reason(&warnings, construct);
                assert!(
                    consequences.iter().any(|consequence| reason.contains(*consequence)),
                    "{statement} {reason}"
                );
            }
        }
    }
}

#[test]
fn a_partial_unique_index_warns_about_nothing() {
    let warnings = warnings_for("CREATE UNIQUE INDEX i ON ic (a) WHERE b > 0;");
    assert!(warnings.is_empty(), "{warnings:?}");
}
