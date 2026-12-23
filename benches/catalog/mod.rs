//! The PostgreSQL 18 catalog the statement and query benches translate over,
//! read once from a server running `tables.sql` and committed as `postcard` in
//! an `lz4` frame.

use std::io::Read as _;

use pg_diesel::{
    PgDieselDatabase,
    database::{CATALOG_ROWS_FORMAT_VERSION, PgCatalogRows},
};

const _: () = assert!(
    CATALOG_ROWS_FORMAT_VERSION == 12,
    "write tables.postcard.lz4 again as tests/it/test_bench_catalog.rs says, then set its format here"
);

/// The committed catalog, assembled with no server.
///
/// # Panics
///
/// Panics when the committed file is no catalog of the format `pg_diesel`
/// reads. `tests/it/test_bench_catalog.rs` says how to write it again.
#[must_use]
pub fn held_catalog() -> PgDieselDatabase {
    let mut serialized = Vec::new();
    lz4::Decoder::new(include_bytes!("tables.postcard.lz4").as_slice())
        .and_then(|mut decoder| decoder.read_to_end(&mut serialized))
        .expect("a complete LZ4 frame");
    let rows: PgCatalogRows = postcard::from_bytes(&serialized).expect("catalog rows");
    PgDieselDatabase::try_from(rows).expect("rows of one catalog")
}
