//! Red tests: text UUID literals (and the PG `'...'::uuid` cast) at
//! INSERT/UPDATE positions targeting a UUID column must be wrapped
//! with a binary-conversion call when
//! `with_uuid_representation(Blob)` is in effect.
//!
//! The translator already emits `BLOB STRICT` for the UUID column,
//! so STRICT rejects raw TEXT at apply time. This is the direct
//! analogue of the pgvector text-literal wrap implemented in
//! `src/impls/translator_impls/{vector.rs,insert.rs}` and
//! `src/impls/shared_helpers.rs::translate_update`; a UUID-shaped
//! equivalent is missing.
//!
//! These tests are intentionally RED. They define the behaviour the
//! fix has to produce: INSERT and UPDATE of a textual UUID literal,
//! and the `::uuid` cast, must apply against the translated schema
//! without registering any additional UDF. The conversion strategy
//! (parse-time emission of `x'...'`, an unhex-based expression, a
//! pseudo UDF, ...) is intentionally not prescribed.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::catalogs::BothCatalogs;

const UUID_HEX_STR: &str = "550e8400-e29b-41d4-a716-446655440000";
const UUID_BYTES: [u8; 16] = [
    0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00, 0x00,
];

fn blob_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_sqlitegis_enabled()
        .with_uuid_representation(UuidRepresentation::Blob)
}

fn translate(schema: &str, opts: &Pg2SqliteOptions) -> String {
    let stmts = BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate(opts)
        .expect("translate")
        .into_vec();
    stmts.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n")
}

#[test]
fn check_constraint_rejects_short_blob_under_blob_representation() {
    // Parameterised inserts that bind a non-16-byte BLOB bypass the
    // translate-time text-literal wrap. The column-level CHECK that
    // pg2sqlite attaches under `UuidRepresentation::Blob` must catch
    // them at apply time so a malformed UUID never lands in the table.
    let schema = "CREATE TABLE u (id UUID PRIMARY KEY, name TEXT NOT NULL);";
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute(&translate(schema, &blob_opts())).expect("apply schema");
    let short: [u8; 4] = [0, 1, 2, 3];
    let err = crate::helpers::raw_query::execute(
        &mut conn,
        "INSERT INTO u (id, name) VALUES (?1, 'alice')",
        crate::params![&short[..]],
    )
    .expect_err("4-byte blob must trip the length(id) = 16 CHECK constraint");
    assert!(
        err.to_string().to_lowercase().contains("check"),
        "expected CHECK constraint failure, got: {err}"
    );
}

#[test]
fn uuid_text_to_blob_function_name_override_is_honoured() {
    // With a custom UDF name configured, the translator must emit a
    // call to that function instead of the default
    // unhex(replace(literal, '-', '')) shape.
    let schema = format!(
        "CREATE TABLE u (id UUID PRIMARY KEY, name TEXT NOT NULL);\n\
         INSERT INTO u (id, name) VALUES ('{UUID_HEX_STR}', 'alice');"
    );
    let opts = Pg2SqliteOptions::default()
        .with_sqlitegis_enabled()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_text_to_blob_function_name("uuid_text_to_blob");
    let translated = translate(&schema, &opts);
    assert!(
        translated.contains("uuid_text_to_blob('"),
        "expected custom UDF call in output, got:\n{translated}"
    );
    assert!(
        !translated.contains("unhex(replace("),
        "default unhex+replace must not appear when a UDF is configured, got:\n{translated}"
    );
    // `EXPLAIN` validates the `INSERT` without executing it.
    let stmts = BothCatalogs::default().sql(&schema).unwrap().translate(&opts).unwrap().into_vec();
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    for stmt in &stmts {
        let s = stmt.to_string();
        let up = s.trim_start().to_ascii_uppercase();
        if up.starts_with("CREATE") || up.starts_with("ALTER") {
            conn.batch_execute(&format!("{s};"))
                .unwrap_or_else(|e| panic!("DDL must execute in SQLite: {e}\n{s}"));
        } else {
            // uuid_text_to_blob is a caller-registered UDF absent in the test
            // process; accept that specific error so SQLite still validates the
            // table and column references.
            match crate::helpers::raw_query::query(&mut conn, &format!("EXPLAIN {s}"), []) {
                Ok(_) => {}
                Err(e) if e.to_string().contains("no such function: uuid_text_to_blob") => {}
                Err(e) => panic!("translated SQL must prepare in SQLite: {e}\n{s}"),
            }
        }
    }
}

/// PostgreSQL accepts more than the canonical spelling. Measured on
/// PostgreSQL 16, all of these are the same UUID: upper case digits, the whole
/// thing in braces, every hyphen omitted, and a hyphen after any group of four
/// digits. `unhex` answers NULL for any of them but the first two, and a
/// `CHECK (length(id) = 16)` passes on NULL, so the row went in holding
/// nothing.
#[test]
fn every_postgres_uuid_spelling_stores_the_same_blob() {
    for spelling in [
        "550e8400-e29b-41d4-a716-446655440000",
        "550E8400-E29B-41D4-A716-446655440000",
        "{550e8400-e29b-41d4-a716-446655440000}",
        "550e8400e29b41d4a716446655440000",
        "{550e8400e29b41d4a716446655440000}",
        "550e-8400-e29b-41d4-a716-4466-5544-0000",
    ] {
        let schema = format!(
            "CREATE TABLE u (id UUID PRIMARY KEY, name TEXT NOT NULL);\n\
             INSERT INTO u (id, name) VALUES ('{spelling}', 'alice');"
        );
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute(&translate(&schema, &blob_opts()))
            .unwrap_or_else(|error| panic!("`{spelling}` must apply: {error}"));
        let row: Vec<u8> = crate::helpers::raw_query::query_value(
            &mut conn,
            "SELECT id FROM u WHERE name = 'alice'",
            [],
        )
        .unwrap();
        assert_eq!(row, UUID_BYTES, "`{spelling}` must store the same 16 bytes");
    }
}

/// PostgreSQL 16 rejects each of these with `invalid input syntax for type
/// uuid`, so they are not PostgreSQL input and must not translate. The URN
/// form is included because it is a common UUID spelling elsewhere and
/// PostgreSQL still refuses it.
#[test]
fn a_malformed_uuid_literal_is_refused() {
    for spelling in [
        "urn:uuid:550e8400-e29b-41d4-a716-446655440000",
        "550e8400-e29b-41d4-a716-44665544000",
        "550-e8400e29b41d4a716446655440000",
        "{550e8400-e29b-41d4-a716-446655440000",
        "not-a-uuid",
        "550e8400-e29b-41d4-a716-44665544zzzz",
    ] {
        let schema = format!(
            "CREATE TABLE u (id UUID PRIMARY KEY, name TEXT NOT NULL);\n\
             INSERT INTO u (id, name) VALUES ('{spelling}', 'alice');"
        );
        let error = Pg2Sqlite::default()
            .sql(&schema)
            .expect("parse")
            .translate(&blob_opts())
            .expect_err(&format!("`{spelling}` is not a PostgreSQL UUID"));
        assert!(error.to_string().contains("uuid"), "the error must name the type, got: {error}");
    }
}

/// Tests for the runtime bind-parameter UUID path (L10).
mod bind_param {
    use diesel::{RunQueryDsl, prelude::*};
    use pg2sqlite::prelude::Pg2Sqlite;

    use super::{UUID_BYTES, blob_opts};

    diesel::table! {
        /// The `u` table created by the L10 schema.
        u (pk) {
            /// Integer primary key.
            pk -> Integer,
            /// UUID column stored as BLOB (nullable: no NOT NULL on the column).
            id -> Nullable<Binary>,
        }
    }

    /// [L10] PostgreSQL accepts brace-format UUIDs as bind parameters for UUID
    /// columns. The translated INSERT for a uuid-blob column passes the bind
    /// placeholder through unchanged, so binding a braced string fails because
    /// the BLOB STRICT column rejects TEXT. After the fix the emitted INSERT
    /// wraps the placeholder in a brace-stripping unhex call so that a bound
    /// braced UUID is stored as the correct 16-byte binary.
    #[test]
    fn brace_format_uuid_bind_param_stores_correct_blob() {
        let opts = blob_opts();
        // The schema has a nullable UUID column and a parameterized INSERT.
        let schema = "
            CREATE TABLE u (pk INT PRIMARY KEY, id UUID);
            INSERT INTO u (pk, id) VALUES (1, $1);
        ";
        let stmts = Pg2Sqlite::default()
            .sql(schema)
            .expect("parse")
            .translate(&opts)
            .expect("translate")
            .into_vec();

        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").expect("open db");

        // Apply CREATE TABLE. diesel::sql_query is used because the emitted DDL
        // includes STRICT and CHECK clauses that the Diesel typed DSL cannot
        // express.
        let create_sql = stmts
            .iter()
            .find(|s| s.to_string().to_ascii_uppercase().trim_start().starts_with("CREATE"))
            .expect("CREATE TABLE in translated output")
            .to_string();
        diesel::sql_query(create_sql).execute(&mut conn).expect("create table");

        // Find the translated INSERT which carries `?1` as the placeholder for
        // id.
        let insert_sql = stmts
            .iter()
            .find(|s| s.to_string().to_ascii_uppercase().trim_start().starts_with("INSERT"))
            .expect("INSERT in translated output")
            .to_string();

        let braced = "{550e8400-e29b-41d4-a716-446655440000}";

        // Execute the translator-emitted INSERT with a braced UUID bound to ?1.
        // diesel::sql_query is used because we are testing the translator's
        // exact output: the typed DSL would generate different SQL and
        // would not exercise the placeholder-wrapping behavior this
        // test pins.
        let result = diesel::sql_query(&insert_sql)
            .bind::<diesel::sql_types::Text, _>(braced)
            .execute(&mut conn);

        // PostgreSQL accepts the braced UUID and stores the 16-byte
        // representation. Currently fails: the BLOB STRICT column
        // rejects a TEXT bind value because the translator does not
        // wrap the placeholder in an unhex call.
        assert!(
            result.is_ok(),
            "INSERT with braced UUID bind must succeed; got: {}",
            result.unwrap_err()
        );

        // The stored value must be the 16-byte binary form, not NULL and not
        // text.
        let stored: Option<Vec<u8>> = u::table
            .select(u::id)
            .filter(u::pk.eq(1i32))
            .first(&mut conn)
            .expect("read stored value");
        assert_eq!(
            stored,
            Some(UUID_BYTES.to_vec()),
            "stored blob must be the 16-byte UUID binary form"
        );
    }
}
