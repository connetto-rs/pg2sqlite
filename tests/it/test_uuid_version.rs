//! PostgreSQL's two UUID generators reach two different destination
//! functions, and the time-ordered one is refused until the caller names it.
//!
//! `gen_random_uuid()`, `uuid_generate_v4()` and `uuidv4()` make a random
//! version 4 UUID. `uuidv7()` makes a version 7 one, whose first 48 bits are
//! the millisecond it was created, which is what schemas leaning on sortable
//! identifiers and index locality are buying.
//!
//! Both used to collapse onto the single `with_uuid_function_name` value, so
//! the translation was wrong in whichever direction that name pointed: left at
//! its `uuid` default a `uuidv7()` came back random, and set to a version 7
//! function a `gen_random_uuid()` came back carrying its own creation time.
//!
//! The destination's spelling is its own: SQLite's bundled `uuid.c` registers
//! `uuid()` and has no version 7 at all, and SQLean's `uuid` module calls its
//! version 7 generator `uuid7()`. So the name is configured rather than
//! assumed.

use helpers::translate_pg;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};

use crate::helpers;

fn without_v7() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

fn translate(pg: &str, options: &Pg2SqliteOptions) -> String {
    translate_pg(pg, options)
        .expect("translate")
        .into_iter()
        .filter(|s| !s.starts_with("PRAGMA"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The two names are independent, so a caller can point each at its own
/// destination function.
#[test]
fn the_two_generator_names_are_configured_separately() {
    let options = without_v7().with_uuid_function_name("uuid4").with_uuid_v7_function_name("uuid7");
    assert_eq!(translate("SELECT gen_random_uuid();", &options), "SELECT uuid4()");
    assert_eq!(translate("SELECT uuidv7();", &options), "SELECT uuid7()");
}

#[test]
fn the_declared_v7_function_reverses_to_uuidv7() {
    let options = without_v7().with_uuid_v7_function_name("uuid7");
    let translator = Pg2Sqlite::default().sql("CREATE TABLE t (id INT);").expect("parse");
    let schema = translator.build_schema().expect("build the schema");
    let reversed =
        translator.reverse_sql("SELECT uuid7();", &schema, &options).expect("reverse translate");
    assert!(reversed.last().expect("a statement").to_string().contains("uuidv7()"));
}
