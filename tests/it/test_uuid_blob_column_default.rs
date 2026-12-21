//! A UUID column's text-literal `DEFAULT` under Blob representation must fire
//! as sixteen bytes, not as the text string that a BLOB STRICT column refuses.
//!
//! PostgreSQL coerces a text-literal UUID default to the column's type at
//! `CREATE TABLE` time, so the stored default is already sixteen bytes on the
//! server. Under `UuidRepresentation::Blob` the translator must emit the same
//! binary form, or any insert that omits the column answers "cannot store TEXT
//! value in BLOB column".
//!
//! The `INSTEAD OF INSERT` trigger the RLS path builds reads the same default
//! expression from the same accessor the column definition does, so the fix has
//! to reach both consumers.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};
use rosetta_uuid::Uuid;

use crate::helpers;

const LITERAL: &str = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";

/// The sixteen bytes a parse of `LITERAL` gives, which is what the stored
/// default must equal under the Blob representation.
fn expected_bytes() -> Vec<u8> {
    <[u8; 16]>::from(LITERAL.parse::<Uuid>().expect("valid UUID literal")).to_vec()
}

fn blob_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

fn rls_options() -> Pg2SqliteOptions {
    blob_options().with_rls_audit_table_name("rls_audit")
}

/// Tables for the Blob representation tests.
mod blob_tables {
    diesel::table! {
        /// The view (or plain table) callers write through.
        t (id) {
            id -> Binary,
            owner -> Text,
        }
    }

    diesel::table! {
        /// The RLS backing table, read directly to verify what was stored.
        t_rls (id) {
            id -> Binary,
            owner -> Text,
        }
    }
}

const TABLE_RLS: &str = "
    CREATE TABLE t (
        id   UUID PRIMARY KEY DEFAULT 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
        owner TEXT NOT NULL
    );
    ALTER TABLE t ENABLE ROW LEVEL SECURITY;
    CREATE POLICY p ON t USING (owner = 'alice');
";

/// The same default must appear in the INSTEAD OF INSERT trigger the RLS path
/// builds, so a write through the view also stores the correct bytes.
#[test]
fn blob_default_fires_as_bytes_through_rls_view() {
    use blob_tables::{t, t_rls};
    let mut conn = helpers::apply_translated_ddl(TABLE_RLS, &rls_options());

    diesel::insert_into(t::table)
        .values(t::owner.eq("alice"))
        .execute(&mut conn)
        .expect("an insert through the view omitting the UUID column must succeed");

    let stored: Vec<u8> = t_rls::table.select(t_rls::id).first(&mut conn).expect("row");

    assert_eq!(
        stored,
        expected_bytes(),
        "stored UUID through the RLS view must match the 16-byte binary form of the literal"
    );
}
