//! Bind-parameter contract: a caller binds what PostgreSQL takes.
//!
//! The emitted SQL performs every re-representation conversion so the stored
//! value and the bound value are always in the same terms.

use diesel::{Connection, RunQueryDsl, SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{is_user_statement, user_statement_of};

/// Translates `pg` with `options`, applies every emitted statement other than
/// the first of `kind`, and returns the connection alongside that statement.
///
/// The statements are the translator's own output, which the typed query
/// builder cannot express.
///
/// # Panics
///
/// Panics when translation fails, when no statement of `kind` is emitted, or
/// when an applied statement is rejected.
fn setup_and_probe(pg: &str, options: &Pg2SqliteOptions, kind: &str) -> (SqliteConnection, String) {
    let statements =
        crate::helpers::translate_pg_parserdb(pg, options).expect("translation should succeed");
    let probe = user_statement_of(&statements, kind).clone();
    let mut connection = SqliteConnection::establish(":memory:").expect("open");
    for statement in statements.iter().filter(|statement| !is_user_statement(statement, kind)) {
        diesel::sql_query(statement).execute(&mut connection).expect("setup");
    }
    (connection, probe)
}

// ── NUMERIC(p,s)
// ──────────────────────────────────────────────────────────────

mod numeric {
    use diesel::{RunQueryDsl, prelude::*, sql_query};
    use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

    use super::setup_and_probe;

    diesel::table! {
        t (id) {
            id -> Integer,
            amount -> BigInt,
        }
    }

    /// The manifest publishes the scale so consumers can recover the original
    /// value. Binding 1.50 stores 150; dividing by 10^2 recovers the
    /// integer parts.
    #[test]
    fn manifest_scale_round_trips_bound_value() {
        let opts = Pg2SqliteOptions::default();
        let manifest = Pg2Sqlite::default()
            .sql("CREATE TABLE t (id INT PRIMARY KEY, amount NUMERIC(10,2));")
            .expect("parse")
            .translation_manifest(&opts)
            .expect("manifest")
            .tables;

        let entry = manifest.iter().find(|e| e.logical == "t").expect("table t");
        let col = entry.columns.iter().find(|c| c.name == "amount").expect("amount");
        let pg2sqlite::manifest::ColumnStorage::MinorUnits { scale } = col.storage else {
            panic!("a NUMERIC column must publish its scale, got {:?}", col.storage);
        };
        assert_eq!(scale, 2_u32);

        let (mut conn, insert) = setup_and_probe(
            "CREATE TABLE t (id INT PRIMARY KEY, amount NUMERIC(10,2));
             INSERT INTO t (id, amount) VALUES (1, $1);",
            &Pg2SqliteOptions::default(),
            "INSERT",
        );
        sql_query(&insert)
            .bind::<diesel::sql_types::Double, _>(1.5_f64)
            .execute(&mut conn)
            .expect("INSERT");

        let raw: i64 =
            t::table.filter(t::id.eq(1_i32)).select(t::amount).first(&mut conn).expect("read");
        // Integer arithmetic recovers the bound value without f64 conversion.
        let divisor = 10_i64.pow(scale);
        assert_eq!(raw / divisor, 1_i64, "integer part of 1.50");
        assert_eq!(raw % divisor, 50_i64, "fractional part of 1.50 in hundredths");
    }
}

// ── UUID / blob representation
// ────────────────────────────────────────────────

mod uuid_blob {
    use diesel::{RunQueryDsl, prelude::*, sql_query};
    use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

    use super::setup_and_probe;

    diesel::table! {
        u (id) {
            id -> Binary,
            name -> Text,
        }
    }

    const UUID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const UUID_BYTES: [u8; 16] = [
        0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00,
        0x00,
    ];

    /// Inserting with a bound canonical UUID string stores the 16-byte binary
    /// form.
    #[test]
    fn param_insert_stores_correct_bytes() {
        // Translator wraps ?1 in unhex/replace; typed DSL cannot reproduce it.
        let (mut conn, insert) = setup_and_probe(
            "CREATE TABLE u (id UUID PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO u (id, name) VALUES ($1, 'alice');",
            &Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob),
            "INSERT",
        );
        sql_query(&insert)
            .bind::<diesel::sql_types::Text, _>(UUID)
            .execute(&mut conn)
            .expect("INSERT must succeed");

        let stored: Vec<u8> = u::table.select(u::id).first(&mut conn).expect("read");
        assert_eq!(stored, UUID_BYTES);
    }
}
