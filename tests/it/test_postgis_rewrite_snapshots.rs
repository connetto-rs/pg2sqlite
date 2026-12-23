//! Verbatim-text snapshots of the translated SQL for the SELECT, UPDATE,
//! and DELETE spatial predicate rewrites. Substring assertions in
//! `test_postgis_predicate_rewrite.rs` confirm the rewrite fires; these
//! snapshots additionally lock down the exact emitted text so any
//! unintentional drift in projection ordering, bbox bounds, parenthesization,
//! or the rtree subquery shape surfaces as a snapshot diff rather than a
//! silent semantic change.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;
fn translate_to_text(pg: &str) -> String {
    let opts = Pg2SqliteOptions::default().with_sqlitegis_enabled();
    helpers::translate_pg_parserdb(pg, &opts).expect("translate").join("\n")
}

#[test]
fn snapshot_select_with_extra_conjuncts() {
    // Mixed WHERE: spatial conjunct + non-spatial conjunct. The rewrite must
    // preserve the non-spatial filter as a final-pass condition alongside
    // the original ST_Intersects.
    let pg = "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry, kind text); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              SELECT id FROM features \
               WHERE kind = 'park' \
                 AND ST_Intersects(geom, ST_MakeEnvelope(0, 0, 10, 10));";
    insta::assert_snapshot!("select_with_extra_conjuncts", translate_to_text(pg));
}
