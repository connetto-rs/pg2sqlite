//! Storage wrappers on both sides of the translation, where the value's
//! PostgreSQL type is not the type it is stored as.
//!
//! Going out, a `bytea` hex literal was cast rather than decoded, so the
//! replica held the six characters of `\x00ff` instead of two bytes. Coming
//! back, `unhex`, `hex`, `json_array` and `json_array_length` were mapped by
//! name, which named the storage type: the server answered `operator does not
//! exist: uuid = bytea`, `cannot cast type uuid to bytea`, `column "xs" is of
//! type integer[] but expression is of type json` and `function
//! json_array_length(integer[]) does not exist`.
//!
//! `tests/it/gauntlet/reverse.rs` runs the reversed statements against a real
//! server and compares its answers with the replica's. This file pins the
//! forms without needing one.

use pg2sqlite::prelude::{ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};
use run_translated_helper::run_translated_with;

use crate::helpers::run_translated as run_translated_helper;

const DDL: &str =
    "CREATE TABLE stored (id int PRIMARY KEY, u uuid, raw bytea, xs int[], doc jsonb);
     CREATE VIEW stored_view AS SELECT id, u, raw, xs FROM stored;
     CREATE VIEW renamed AS SELECT id, u AS owner FROM stored_view;";

/// Options naming both storage representations, which a uuid or array column
/// needs in either direction.
fn options() -> Pg2SqliteOptions {
    crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_array_representation(ArrayRepresentation::Json)
}

/// The PostgreSQL `sqlite` reverses to.
fn reversed(sqlite: &str) -> String {
    let schema =
        Pg2Sqlite::default().sql(DDL).expect("the schema parses").build_schema().expect("builds");
    Pg2Sqlite::default()
        .reverse_sql(sqlite, &schema, &options())
        .expect("the statement reverses")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// The refusal `sqlite` earns coming back.
fn reverse_refusal(sqlite: &str, reverse_options: &Pg2SqliteOptions) -> String {
    let schema =
        Pg2Sqlite::default().sql(DDL).expect("the schema parses").build_schema().expect("builds");
    Pg2Sqlite::default()
        .reverse_sql(sqlite, &schema, reverse_options)
        .expect_err("expected a refusal")
        .to_string()
}

#[test]
fn a_bytea_hex_literal_beside_the_column_is_decoded_too() {
    // The bare literal is how PostgreSQL is usually written, and it never
    // matched: a text value compared with a blob is never equal in SQLite.
    assert_eq!(
        run_translated_with(
            &format!(
                "{DDL} INSERT INTO stored (id, raw) VALUES (1, '\\x00ff'); \
                 SELECT count(*) FROM stored WHERE raw = '\\x00ff';"
            ),
            &options()
        ),
        vec![Some("1".to_string())]
    );
}

#[test]
fn a_hex_blob_beside_a_uuid_column_held_as_text_is_refused() {
    // SQLite compares a blob with text and matches nothing, and no PostgreSQL
    // expression answers that.
    let text_options = crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_uuid_representation(UuidRepresentation::Text)
        .with_array_representation(ArrayRepresentation::Json);
    let message = reverse_refusal(
        "SELECT id FROM stored WHERE u = unhex('550e8400e29b41d4a716446655440000')",
        &text_options,
    );
    assert!(message.contains("uuid"), "{message}");
    assert!(message.contains("text"), "{message}");
}

#[test]
fn a_blob_literal_of_another_length_beside_a_uuid_column_is_refused() {
    let message = reverse_refusal("SELECT id FROM stored WHERE u = X'00FF'", &options());
    assert!(message.contains("16 bytes"), "{message}");
}

/// A reference the schema cannot resolve leaves the wrapper undecided, so the
/// statement is refused rather than reversed by the storage type.
///
/// `unhex` over a column held as a blob is a uuid, a bytea or neither, and the
/// three reverse differently. Reading it as bytea because the relation is
/// absent emitted `decode(..., 'hex')` against what the server may hold as a
/// uuid, where it answers `operator does not exist: uuid = bytea`.
#[test]
fn an_unresolvable_reference_refuses_rather_than_guessing_the_storage_type() {
    let message = reverse_refusal(
        "SELECT id FROM absent WHERE u = unhex('550e8400e29b41d4a716446655440000')",
        &options(),
    );
    assert!(message.contains('u'), "the refusal names the reference: {message}");
}

#[test]
fn a_blob_written_to_an_undeclared_column_is_left_for_the_server_to_refuse() {
    for relation in ["stored", "stored_view"] {
        let inserted = reversed(&format!(
            "INSERT INTO {relation} (id, nope) VALUES (1, X'550E8400E29B41D4A716446655440000')"
        ));
        assert!(inserted.contains("(1, X'550E8400E29B41D4A716446655440000')"), "{inserted}");
        let updated =
            reversed(&format!("UPDATE {relation} SET nope = X'550E8400E29B41D4A716446655440000'"));
        assert!(updated.contains("nope = X'550E8400E29B41D4A716446655440000'"), "{updated}");
    }
}
