//! Hazards for reading a PL/pgSQL body.
//!
//! Every case here puts something that looks like PL/pgSQL syntax where the
//! body reader must not react to it, inside a string literal, inside a
//! comment, or inside a longer identifier. Each must translate correctly or
//! fail with a clear error, never silently corrupt the body.
//!
//! The literal cases read the declared value back out of the row, so a default
//! that is mangled rather than lost is visible.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};

use crate::helpers;

#[derive(Debug, thiserror::Error)]
enum TriggerError {
    #[error("{0}")]
    Translation(String),
    #[error(transparent)]
    Execution(#[from] diesel::result::Error),
}

/// The schema and trigger around the body under test.
fn template(body: &str) -> String {
    format!(
        "CREATE TABLE t (id INT PRIMARY KEY, val INT, note TEXT);
         CREATE TABLE log (note TEXT);
         CREATE FUNCTION f() RETURNS trigger AS $$
         {body}
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER go BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
    )
}

/// Translate a trigger whose function body is `body`, then apply it.
fn apply(body: &str) -> Result<SqliteConnection, TriggerError> {
    let statements = helpers::translate_default_statements(&template(body))
        .map_err(TriggerError::Translation)?;

    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection.batch_execute(&format!("{statement};"))?;
    }
    Ok(connection)
}

/// Declare `v_msg` with `default`, write it into the row, and return what was
/// stored. A default the scanner cut short comes back short.
fn stored_default(default: &str) -> Result<Option<String>, TriggerError> {
    let mut connection = apply(&format!(
        "DECLARE
             v_msg TEXT := {default};
         BEGIN
             INSERT INTO log (note) VALUES (v_msg);
             RETURN NEW;
         END;"
    ))?;
    crate::helpers::raw_query::execute(&mut connection, "INSERT INTO t VALUES (1, 5, NULL)", [])?;
    crate::helpers::raw_query::query_value(&mut connection, "SELECT note FROM log", [])
        .map_err(TriggerError::from)
}

/// R56: the SQL `''` escape ends the string early for three of the four
/// scanners, so the rest of the body is read as unquoted text.
#[test]
fn a_doubled_quote_stays_inside_the_string() {
    assert_eq!(
        stored_default("'it''s done; RAISE EXCEPTION here'").expect("must translate"),
        Some("it's done; RAISE EXCEPTION here".to_string())
    );
}

/// A keyword inside a comment is not a keyword.
#[test]
fn a_keyword_inside_a_comment_is_not_a_keyword() {
    for comment in ["-- RAISE EXCEPTION never happens; END", "/* RAISE EXCEPTION happens; END */"] {
        let mut connection = apply(&format!(
            "BEGIN
                 {comment}
                 INSERT INTO log (note) VALUES ('ok');
                 RETURN NEW;
             END;"
        ))
        .unwrap_or_else(|error| panic!("`{comment}` must be ignored: {error}"));
        crate::helpers::raw_query::execute(
            &mut connection,
            "INSERT INTO t VALUES (1, 5, NULL)",
            [],
        )
        .expect("insert");
        let note: Option<String> =
            crate::helpers::raw_query::query_value(&mut connection, "SELECT note FROM log", [])
                .expect("row");
        assert_eq!(note, Some("ok".to_string()), "{comment}");
    }
}
