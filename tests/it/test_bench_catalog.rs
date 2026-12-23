//! The serialized catalog the benches translate over, checked against a server.

use std::io::Write as _;

use pg_diesel::PgDieselDatabase;
use sql_traits::{
    structs::SchemaFingerprint,
    traits::{DatabaseLike, TableLike},
};

use crate::{
    bench_catalog::held_catalog,
    helpers::postgres::{ServerDatabase, apply},
};

/// The tables the committed catalog holds.
const TABLES_SQL: &str = include_str!("../../benches/catalog/tables.sql");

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

/// Run with `PG2SQLITE_WRITE_CATALOG=1` to write the committed file again
/// after `benches/catalog/tables.sql` or `pg_diesel`'s row format changes.
#[test]
fn the_committed_bench_catalog_holds_the_tables_its_sql_creates() {
    let mut database = ServerDatabase::empty();
    apply(database.connection(), TABLES_SQL).expect("the tables");
    let rows = database.catalog_rows(["public"]);
    if std::env::var_os("PG2SQLITE_WRITE_CATALOG").is_some() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/benches/catalog/tables.postcard.lz4");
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
    assert_eq!(tables(&held_catalog()), tables(&served));
}
