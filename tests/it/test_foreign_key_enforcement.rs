//! Whether the emitted schema actually enforces the foreign keys it declares.
//!
//! SQLite enforces a foreign key only when the connection carries `PRAGMA
//! foreign_keys = ON`, which is off by default and is connection state rather
//! than database state. A replica applied on a default connection therefore
//! declared every foreign key and enforced none of them, silently: the delete
//! of a referenced parent row that PostgreSQL refuses left an orphan behind.
//!
//! The emitted script configures the connection it is applied to, which is
//! what the `case_sensitive_like` pragma already does, and the warning says
//! the part a script cannot do: every other connection that writes needs the
//! pragma too.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::helpers::catalogs::BothCatalogs;

const PARENT_AND_CHILD: &str = "CREATE TABLE p (id int primary key);
     CREATE TABLE c (id int primary key, pid int REFERENCES p(id));
     INSERT INTO p VALUES (1);
     INSERT INTO c VALUES (10, 1);";

/// Applies every emitted statement on a connection that starts with foreign
/// keys off, which is SQLite's own default, and answers the error of the
/// first statement that fails, or `None`.
///
/// Explicitly disabling foreign keys keeps the proof independent of driver
/// defaults.
fn apply_on_a_default_connection(pg: &str) -> Option<String> {
    let statements = Pg2Sqlite::default()
        .sql(pg)
        .expect("fixture parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    connection
        .batch_execute("PRAGMA foreign_keys = OFF;")
        .expect("a connection as SQLite hands it out");
    for statement in &statements {
        if let Err(error) = connection.batch_execute(&format!("{statement};")) {
            return Some(error.to_string());
        }
    }
    None
}

/// The warnings `pg` emits.
fn warnings(pg: &str) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(pg)
        .expect("fixture parses")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .warnings
}

#[test]
fn a_declared_foreign_key_is_enforced_on_a_default_connection() {
    // PostgreSQL: `update or delete on table "p" violates foreign key
    // constraint`. Without the pragma SQLite deleted the parent and left the
    // orphan.
    let failure = apply_on_a_default_connection(&format!(
        "{PARENT_AND_CHILD}
         DELETE FROM p WHERE id = 1;"
    ))
    .expect("the delete must fail as it does on the server");
    assert!(failure.to_uppercase().contains("FOREIGN KEY"), "{failure}");
}

#[test]
fn foreign_key_warnings_identify_the_connection_requirement() {
    for (name, input, expected_requirement) in &[
        ("foreign key", PARENT_AND_CHILD, true),
        ("no foreign key", "CREATE TABLE p (id int primary key, v text);", false),
    ] {
        let reported = std::panic::catch_unwind(|| warnings(input))
            .unwrap_or_else(|failure| panic!("{name} {failure:?}"));
        if *expected_requirement {
            let named: Vec<String> = reported
                .iter()
                .filter_map(|warning| {
                    match warning {
                        TranslationWarning::LossyDowngrade { construct, reason, .. }
                            if construct == "FOREIGN KEY" =>
                        {
                            Some(reason.clone())
                        }
                        _ => None,
                    }
                })
                .collect();
            assert_eq!(named.len(), 1, "{name} {reported:?}");
            assert!(named[0].contains("foreign_keys"), "{name} {}", named[0]);
            assert!(named[0].contains("connection"), "{name} {}", named[0]);
        } else {
            assert!(
                !reported.iter().any(|warning| format!("{warning:?}").contains("foreign_keys")),
                "{name} {reported:?}"
            );
        }
    }
}
