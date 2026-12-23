//! The serialized catalogs the benches and the fuzz targets read, checked
//! against a server.

use std::{io::Write as _, path::Path};

use pg_diesel::PgDieselDatabase;
use sql_traits::{
    structs::SchemaFingerprint,
    traits::{DatabaseLike, TableLike},
};

use crate::{
    committed_catalog::held_catalog,
    helpers::postgres::{ServerDatabase, apply},
};

/// The name and fingerprint of every table of `database`, in name order.
fn tables(database: &PgDieselDatabase) -> Vec<(&str, SchemaFingerprint)> {
    let mut tables: Vec<_> = database
        .tables()
        .map(|table| {
            (table.table_name(), table.schema_fingerprint(database).expect("a fingerprint"))
        })
        .collect();
    tables.sort_by_key(|(name, _)| *name);
    tables
}

/// Asserts that the catalog at `path` holds the tables `sql` creates.
///
/// Run with `PG2SQLITE_WRITE_CATALOG=1` to write the file again after `sql` or
/// `pg_diesel`'s row format changes.
fn assert_committed(path: &str, sql: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    let mut database = ServerDatabase::empty();
    apply(database.connection(), sql).expect("the tables");
    let rows = database.catalog_rows(["public"]);
    if std::env::var_os("PG2SQLITE_WRITE_CATALOG").is_some() {
        let mut encoder = lz4::EncoderBuilder::new()
            .build(std::fs::File::create(path).expect("a writable file"))
            .expect("an encoder");
        encoder
            .write_all(&postcard::to_stdvec(&rows).expect("the rows serialize"))
            .expect("the rows are written");
        encoder.finish().1.expect("a complete frame");
        return;
    }
    let served = PgDieselDatabase::try_from(rows).expect("the catalog assembles");
    let committed = std::fs::read(path).expect("a committed file");
    assert_eq!(tables(&held_catalog(&committed)), tables(&served));
}

#[test]
fn the_committed_bench_catalog_holds_the_tables_its_sql_creates() {
    assert_committed(
        "benches/catalog/tables.postcard.lz4",
        include_str!("../../benches/catalog/tables.sql"),
    );
}

#[test]
fn the_committed_fuzz_catalog_holds_the_tables_its_sql_creates() {
    assert_committed(
        "fuzz/catalog/schema.postcard.lz4",
        include_str!("../../fuzz/catalog/schema.sql"),
    );
}
