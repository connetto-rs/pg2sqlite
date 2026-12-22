//! `EXCEPTION` blocks in a PL/pgSQL body.
//!
//! SQLite triggers have no exception handling, so there is nothing to emit. The
//! deliverable is the error: it has to name exception handling rather than the
//! statement that happens to follow the keyword, which is what the SQL parser
//! reports when the block reaches it unrecognised.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers::catalogs::BothCatalogs, support};

fn refuse(body: &str) -> String {
    BothCatalogs::default()
        .sql(&support::plpgsql::plpgsql_trigger_sql(body))
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("SQLite has no exception handling")
        .to_string()
}

#[test]
fn an_exception_block_names_exception_handling() {
    let error = refuse(
        "BEGIN
             INSERT INTO log (note) VALUES ('before');
         EXCEPTION
             WHEN unique_violation THEN
                 INSERT INTO log (note) VALUES ('caught');
         END;",
    );
    // The body is echoed in a parser error, so merely containing the word
    // proves nothing. The message has to be the translator's own.
    assert!(
        !error.contains("sql parser error"),
        "the parser error names the statement after the keyword, not the cause: {error}"
    );
    assert!(
        error.to_lowercase().contains("exception handling"),
        "the error must name exception handling, got: {error}"
    );
}
