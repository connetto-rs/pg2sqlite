//! Step 4 (always-on): GiST indexes on geometry/geography columns translate
//! into `SELECT CreateSpatialIndex('tbl', 'col')` calls that SQLiteGIS
//! executes at runtime to set up an rtree shadow table.
//!
//! These tests cover the dispatch behavior only, no SQLite execution.
//! The end-to-end Diesel variant lives in `test_postgis_gist_diesel.rs`.

use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};

use crate::helpers;
fn translate(sql: &str, opts: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    helpers::translate_pg_parserdb(sql, opts)
}

fn translate_with_sqlitegis(sql: &str) -> Result<Vec<String>, Error> {
    translate(sql, &Pg2SqliteOptions::default().with_sqlitegis_enabled())
}

#[test]
fn gist_partial_index_on_geometry_errors() {
    // SQLiteGIS's CreateSpatialIndex doesn't honor a WHERE predicate, so a
    // PG partial spatial index can't round-trip.
    let sql = "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry, active boolean); \
               CREATE INDEX features_geom_idx ON features USING gist (geom) WHERE active;";
    let err = translate_with_sqlitegis(sql).expect_err("partial spatial index must error");
    let msg = format!("{err:?}").to_ascii_lowercase();
    assert!(
        msg.contains("partial") || msg.contains("where") || msg.contains("predicate"),
        "error should explain partial-index limitation, got: {err:?}"
    );
}
