//! The hex conversion, whose two halves disagreed on case.
//!
//! Measured against both engines rather than recalled: PostgreSQL's
//! `encode(x, 'hex')` answers lowercase (`0abcde`) and SQLite's `hex(x)`
//! answers uppercase (`0ABCDE`). So neither direction may carry the name across
//! bare, and each has to fold the case back.
//!
//! Before this, the outbound direction refused `encode` outright while advising
//! "Consider using hex()/unhex()", which is what the inbound direction had just
//! rewritten away, so a SQLite hex call could not survive a round trip.
//!
//! PostgreSQL also takes the encoding name in any case and takes a computed
//! argument, both measured, which is why the spelling is matched
//! case-insensitively and a non-literal argument is refused rather than
//! guessed.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::helpers::catalogs::BothCatalogs;

const DDL: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, bin BYTEA, enc TEXT);";

fn schema() -> ParserDB {
    Pg2Sqlite::default()
        .sql(DDL)
        .expect("fixture parses")
        .build_schema()
        .expect("fixture builds a schema")
}

/// The statement a row's translation adds on top of the translated fixture.
fn forward(postgres: &str) -> Result<String, pg2sqlite::errors::Error> {
    let statements = BothCatalogs::default()
        .sql(&format!("{DDL}{postgres};"))?
        .translate_to_sql(&Pg2SqliteOptions::default())?
        .into_vec();
    Ok(statements.last().cloned().unwrap_or_default())
}

fn reverse(sqlite: &str) -> Result<String, pg2sqlite::errors::Error> {
    let statements =
        Pg2Sqlite::default().reverse_sql(sqlite, &schema(), &Pg2SqliteOptions::default())?;
    Ok(statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
}

/// Runs a translated expression over a fixture row and answers the one value.
fn value_of(sqlite: &str) -> String {
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("open SQLite");
    connection
        .batch_execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, bin BLOB, enc TEXT);
             INSERT INTO t VALUES (1, '0abcde', x'0abcde', 'hex');",
        )
        .expect("fixture");
    crate::helpers::raw_query::query_value::<String>(&mut connection, sqlite, [])
        .expect("one value")
}

// ---------- outbound: PostgreSQL to SQLite ----------

#[test]
fn decode_hex_becomes_unhex() {
    let emitted = forward("SELECT encode(decode(s, 'hex'), 'hex') FROM t")
        .expect("both halves are translatable");
    assert_eq!(value_of(&emitted), "0abcde", "got: {emitted}");
}

/// SQLite has no name for either, so they keep the refusal. Without this the
/// hex arm could quietly answer every encoding.
#[test]
fn the_other_encodings_are_still_refused() {
    for encoding in ["base64", "escape"] {
        for call in [format!("encode(bin, '{encoding}')"), format!("decode(s, '{encoding}')")] {
            let error = forward(&format!("SELECT {call} FROM t"))
                .expect_err("SQLite has no name for this encoding");
            assert!(
                error.to_string().contains(encoding),
                "the refusal should name {encoding}, got: {error}"
            );
        }
    }
}

/// PostgreSQL takes a computed encoding, measured, so this is valid input whose
/// encoding cannot be known at translation time. Guessing hex would be wrong
/// whenever the column held anything else.
#[test]
fn a_computed_encoding_is_refused_rather_than_guessed() {
    let error =
        forward("SELECT encode(bin, enc) FROM t").expect_err("the encoding is not knowable");
    assert!(error.to_string().contains("encode"), "got: {error}");
}

// ---------- inbound: SQLite to PostgreSQL ----------

/// SQLite answers uppercase, so the lowercase `encode` has to be folded back.
/// This half was wrong in the same way the outbound half was missing.
#[test]
fn hex_keeps_sqlite_uppercase() {
    let postgres = reverse("SELECT hex(bin) FROM t").expect("hex reverses");
    Parser::parse_sql(&PostgreSqlDialect {}, &postgres)
        .unwrap_or_else(|error| panic!("`{postgres}` should parse as PostgreSQL: {error}"));
    assert!(
        postgres.to_lowercase().contains("upper("),
        "SQLite hex is uppercase and encode is lowercase: {postgres}"
    );
}
