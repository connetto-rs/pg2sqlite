//! Assignments whose right-hand side spans several lines.
//!
//! The transform read one line at a time, so `v := ` on its own line found an
//! empty expression, gave up, and left the raw `:=` for the SQL parser, which
//! reported `Expected: an SQL statement, found: v`. A statement ends at an
//! unquoted semicolon, not at a newline.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers::catalogs::BothCatalogs, support};

/// Run `body` as a BEFORE INSERT trigger and return what it logged.
fn logged(body: &str) -> Result<Option<String>, String> {
    let statements = BothCatalogs::default()
        .sql(&support::plpgsql::plpgsql_trigger_sql(body))
        .map_err(|error| error.to_string())?
        .translate_to_sql(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec)
        .map_err(|error| error.to_string())?;

    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .map_err(|error| format!("{error}\n{statement}"))?;
    }
    crate::helpers::raw_query::execute(&mut connection, "INSERT INTO t VALUES (1, 5)", [])
        .map_err(|e| e.to_string())?;
    crate::helpers::raw_query::query_value(&mut connection, "SELECT note FROM log", [])
        .map_err(|error| error.to_string())
}

/// A CASE spread over several lines, which is the shape the item names.
#[test]
fn a_multi_line_case_assignment_translates() {
    assert_eq!(
        logged(
            "DECLARE
                 v_label TEXT;
             BEGIN
                 v_label :=
                     CASE
                         WHEN NEW.val > 3 THEN 'big'
                         ELSE 'small'
                     END;
                 INSERT INTO log (note) VALUES (v_label);
                 RETURN NEW;
             END;"
        )
        .expect("a multi-line assignment must translate"),
        Some("big".to_string())
    );
}
