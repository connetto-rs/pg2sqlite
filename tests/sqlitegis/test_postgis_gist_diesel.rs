//! Step 4 (sqlitegis-gated): the translated GiST->CreateSpatialIndex DDL
//! executes against a real SQLiteGIS-loaded SQLite, producing the rtree
//! shadow table at `<table>_<col>_rtree`, and subsequent spatial queries
//! work against the indexed column.
//!
//! Run with: `cargo test --features sqlitegis --test test_postgis_gist_diesel`

#![cfg(feature = "sqlitegis")]

use diesel::{
    QueryableByName, RunQueryDsl, SqliteConnection, sql_query,
    sql_types::{Integer, Text},
};
use helpers::sqlitegis::sqlitegis_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

#[derive(QueryableByName)]
struct CountRow {
    #[diesel(sql_type = Integer)]
    n: i32,
}

#[derive(QueryableByName)]
struct PlanRow {
    #[diesel(sql_type = Text)]
    detail: String,
}

/// Runs `EXPLAIN QUERY PLAN <sql>` and returns the planner's `detail` column
/// rows joined with newlines. Tests assert substrings (such as
/// `"VIRTUAL TABLE INDEX"`) on the returned string.
fn explain_plan_text(conn: &mut SqliteConnection, sql: &str) -> String {
    let plan: Vec<PlanRow> = sql_query(format!("EXPLAIN QUERY PLAN {sql}"))
        .load(conn)
        .unwrap_or_else(|e| panic!("EXPLAIN QUERY PLAN for `{sql}`: {e:?}"));
    plan.iter().map(|p| p.detail.as_str()).collect::<Vec<_>>().join("\n")
}

/// Inserts a 100x100 grid of `ST_Point(i, j)` rows into `table`. The caller
/// manages the transaction (with `BEGIN` / `COMMIT`) so paired tests can
/// populate two tables atomically inside a single transaction.
fn populate_grid_points(conn: &mut SqliteConnection, table: &str) {
    for i in 0..100 {
        for j in 0..100 {
            let id = i * 100 + j;
            sql_query(format!("INSERT INTO {table} (id, geom) VALUES ({id}, ST_Point({i}, {j}))"))
                .execute(conn)
                .unwrap_or_else(|e| panic!("insert into {table}: {e:?}"));
        }
    }
}

#[test]
fn spatial_reads_and_writes_use_an_rtree_only_for_indexed_tables() {
    for (kind, column, statement, count_query, expected_count, require_scan) in [
        (
            "SELECT",
            "",
            "SELECT id FROM {table}",
            "SELECT count(*) AS n FROM ({statement})",
            121,
            true,
        ),
        (
            "UPDATE",
            ", marker text",
            "UPDATE {table} SET marker = 'hit'",
            "SELECT count(*) AS n FROM {table} WHERE marker = 'hit'",
            121,
            false,
        ),
        ("DELETE", "", "DELETE FROM {table}", "SELECT count(*) AS n FROM {table}", 9879, false),
    ] {
        std::panic::catch_unwind(|| {
            let mut connection = sqlitegis_connection();
            let options = Pg2SqliteOptions::default().with_sqlitegis_enabled();
            let predicate = " WHERE ST_Intersects(geom, ST_MakeEnvelope(20, 20, 30, 30));";
            let full_sql = format!(
                "CREATE TABLE indexed_grid (id INTEGER PRIMARY KEY, geom geometry{column});
                CREATE TABLE unindexed_grid (id INTEGER PRIMARY KEY, geom geometry{column});
                CREATE INDEX indexed_grid_geom_idx ON indexed_grid USING gist (geom);
                {}{predicate}{}{predicate}",
                statement.replace("{table}", "indexed_grid"),
                statement.replace("{table}", "unindexed_grid")
            );
            let translated = helpers::translate_pg_parserdb(&full_sql, &options).expect(kind);
            let statements: Vec<&str> = translated
                .iter()
                .map(String::as_str)
                .filter(|statement| helpers::is_user_statement(statement, kind))
                .collect();
            assert_eq!(statements.len(), 2, "{kind} {statements:?}");
            let indexed = statements
                .iter()
                .find(|statement| {
                    statement.contains("indexed_grid") && !statement.contains("unindexed_grid")
                })
                .copied()
                .expect(kind);
            let unindexed = statements
                .iter()
                .find(|statement| {
                    statement.contains("unindexed_grid")
                        && !statement.contains("indexed_grid_geom_rtree")
                })
                .copied()
                .expect(kind);
            assert!(indexed.contains("indexed_grid_geom_rtree"), "{kind} {indexed}");
            assert!(!unindexed.contains("_rtree"), "{kind} {unindexed}");
            for statement in &translated {
                if !helpers::is_user_statement(statement, kind) {
                    // Translation output must execute verbatim.
                    sql_query(statement).execute(&mut connection).expect(kind);
                }
            }
            sql_query("BEGIN").execute(&mut connection).expect(kind);
            populate_grid_points(&mut connection, "indexed_grid");
            populate_grid_points(&mut connection, "unindexed_grid");
            sql_query("COMMIT").execute(&mut connection).expect(kind);
            let indexed_plan = explain_plan_text(&mut connection, indexed);
            let unindexed_plan = explain_plan_text(&mut connection, unindexed);
            assert!(indexed_plan.contains("VIRTUAL TABLE INDEX"), "{kind} {indexed_plan}");
            assert!(!unindexed_plan.contains("VIRTUAL TABLE INDEX"), "{kind} {unindexed_plan}");
            if require_scan {
                assert!(unindexed_plan.contains("SCAN"), "{kind} {unindexed_plan}");
            }
            if kind != "SELECT" {
                sql_query(indexed).execute(&mut connection).expect(kind);
                sql_query(unindexed).execute(&mut connection).expect(kind);
            }
            let indexed_count: Vec<CountRow> = sql_query(
                count_query.replace("{table}", "indexed_grid").replace("{statement}", indexed),
            )
            .load(&mut connection)
            .expect(kind);
            let unindexed_count: Vec<CountRow> = sql_query(
                count_query.replace("{table}", "unindexed_grid").replace("{statement}", unindexed),
            )
            .load(&mut connection)
            .expect(kind);
            assert_eq!(indexed_count[0].n, expected_count, "{kind}");
            assert_eq!(unindexed_count[0].n, indexed_count[0].n, "{kind}");
        })
        .expect(kind);
    }
}
