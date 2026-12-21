//! Step 6 (always-on): when a query's WHERE clause contains a
//! bbox-narrowable PostGIS predicate over a column whose table was given a
//! `USING gist (...)` index in the same translation unit, pg2sqlite
//! rewrites the SELECT to JOIN against the rtree shadow so SQLite's planner
//! actually uses the index. Anything outside the conservative single-table,
//! flat-AND, simple-column-ref shape falls through to passthrough.

use diesel::connection::SimpleConnection;
use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};

use crate::helpers;
fn translate_with_sqlitegis(sql: &str) -> Result<Vec<String>, Error> {
    helpers::translate_pg(sql, &Pg2SqliteOptions::default().with_sqlitegis_enabled())
}

fn user_select(stmts: &[String]) -> String {
    helpers::user_statement_of(stmts, "SELECT").clone()
}

fn user_dml(stmts: &[String], kind: &str) -> String {
    helpers::user_statement_of(stmts, kind).clone()
}

/// Verifies that the translated spatial SQL is accepted by real SQLite.
///
/// Runs DDL against a live connection (skipping CreateSpatialIndex which needs
/// the SQLiteGIS UDF), pre-creates the rtree shadow, then runs each
/// SELECT/UPDATE/DELETE. ST_* functions are SQLiteGIS extensions absent in the
/// test process; `no such function: ST_` is accepted as proof that SQLite
/// parsed the rest of the statement without error.
fn verify_spatial_sql(stmts: &[String]) {
    let mut conn = helpers::establish_connection();
    // Pre-create the rtree shadow so DML that joins it can run.
    conn.batch_execute(
        "CREATE VIRTUAL TABLE IF NOT EXISTS features_geom_rtree \
         USING rtree(id, xmin, xmax, ymin, ymax);",
    )
    .unwrap();
    for s in stmts {
        if s.contains("CreateSpatialIndex") {
            continue; // requires the SQLiteGIS UDF at execution time
        }
        let up = s.trim_start().to_ascii_uppercase();
        if up.starts_with("SELECT") || up.starts_with("UPDATE") || up.starts_with("DELETE") {
            // Translated SQL is the artifact under test. ST_* functions are
            // SQLiteGIS extensions not present in the test process.
            match conn.batch_execute(s) {
                Ok(()) => {}
                Err(e) if e.to_string().contains("no such function: ST_") => {}
                Err(e) => panic!("translated SQL must work in SQLite: {e}\n{s}"),
            }
        } else {
            conn.batch_execute(s)
                .unwrap_or_else(|e| panic!("translated DDL must execute: {e}\n{s}"));
        }
    }
}

#[test]
fn spatial_filtering_preserves_queries_without_safe_index_narrowing() {
    for &(name, source, kind, absent, lowercase) in &[
        (
            "st_disjoint_does_not_rewrite",
            "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              SELECT id FROM features \
               WHERE ST_Disjoint(geom, ST_MakeEnvelope(0, 0, 10, 10));",
            "SELECT",
            "features_geom_rtree",
            false,
        ),
        (
            "intersects_on_unindexed_column_does_not_rewrite",
            "CREATE TABLE features (id INTEGER PRIMARY KEY, g geometry); \
              SELECT id FROM features \
               WHERE ST_Intersects(g, ST_MakeEnvelope(0, 0, 10, 10));",
            "SELECT",
            "_rtree",
            true,
        ),
        (
            "or_in_where_disables_rewrite",
            "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry, kind text); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              SELECT id FROM features \
               WHERE ST_Intersects(geom, ST_MakeEnvelope(0, 0, 10, 10)) OR kind = 'pinned';",
            "SELECT",
            "features_geom_rtree",
            false,
        ),
        (
            "non_simple_first_arg_disables_rewrite",
            "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              SELECT id FROM features \
               WHERE ST_Intersects(ST_Buffer(geom, 1.0), ST_MakeEnvelope(0, 0, 10, 10));",
            "SELECT",
            "features_geom_rtree",
            false,
        ),
        (
            "update_without_where_does_not_rewrite",
            "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry, name text); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              UPDATE features SET name = 'all';",
            "UPDATE",
            "_rtree",
            false,
        ),
    ] {
        std::panic::catch_unwind(|| {
            let statements = translate_with_sqlitegis(source).expect(name);
            let statement = if kind == "SELECT" {
                user_select(&statements)
            } else {
                user_dml(&statements, kind)
            };
            let contains = if lowercase {
                statement.to_ascii_lowercase().contains(absent)
            } else {
                statement.contains(absent)
            };
            assert!(!contains, "{name} {statement}");
            verify_spatial_sql(&statements);
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

#[test]
fn join_in_from_disables_rewrite() {
    // Multi-table FROM list. v1 conservatively skips these.
    let pg = "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              CREATE TABLE tags (feature_id INTEGER, label text); \
              SELECT f.id FROM features f JOIN tags t ON t.feature_id = f.id \
               WHERE ST_Intersects(f.geom, ST_MakeEnvelope(0, 0, 10, 10));";
    let stmts = translate_with_sqlitegis(pg).expect("translate");
    let select = user_select(&stmts);
    assert!(
        !select.contains("features_geom_rtree"),
        "multi-table FROM must disable the rewrite in v1, got:\n{select}"
    );
    verify_spatial_sql(&stmts);
}

#[test]
fn update_indexed_column_rewrites_via_rtree() {
    let pg = "CREATE TABLE features (id INTEGER PRIMARY KEY, geom geometry, name text); \
              CREATE INDEX features_geom_idx ON features USING gist (geom); \
              UPDATE features SET name = 'hit' \
               WHERE ST_Intersects(geom, ST_MakeEnvelope(0, 0, 10, 10));";
    let stmts = translate_with_sqlitegis(pg).expect("translate");
    let update = user_dml(&stmts, "UPDATE");
    assert!(
        update.contains("features_geom_rtree"),
        "expected rtree filter in rewritten UPDATE, got:\n{update}"
    );
    assert!(
        update.to_ascii_uppercase().contains("ST_INTERSECTS"),
        "original predicate must remain as final-pass filter, got:\n{update}"
    );
    verify_spatial_sql(&stmts);
}
