//! PostgreSQL 18 catalogs read once from a server and committed as `postcard`
//! in an `lz4` frame.

use std::io::Read as _;

use pg_diesel::{PgDieselDatabase, database::PgCatalogRows};

/// The catalog `committed` holds, assembled with no server.
///
/// # Panics
///
/// Panics when `committed` is no catalog of the format `pg_diesel` reads.
/// `tests/it/test_committed_catalogs.rs` says how to write the files again.
#[must_use]
pub fn held_catalog(committed: &[u8]) -> PgDieselDatabase {
    let mut serialized = Vec::new();
    lz4::Decoder::new(committed)
        .and_then(|mut decoder| decoder.read_to_end(&mut serialized))
        .expect("a complete LZ4 frame");
    let rows: PgCatalogRows = postcard::from_bytes(&serialized).expect("catalog rows");
    PgDieselDatabase::try_from(rows).expect("rows of one catalog")
}
