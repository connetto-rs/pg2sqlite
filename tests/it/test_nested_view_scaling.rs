//! Translation time of views and `WITH` queries stacked over one another grows
//! with their number, however many times each names the columns below it.

use std::{
    fmt::Write,
    time::{Duration, Instant},
};

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    catalogs::{BothCatalogs, translate_on_server},
    run_translated::run_translated_default,
};

/// What a stack is built of.
#[derive(Clone, Copy)]
struct Shape {
    /// The type of `items.size`.
    size: &'static str,
    /// The query of each level over the one below it, named `below`.
    level: &'static str,
}

const COMPARED: &str = "SELECT a.id, CASE WHEN a.size > b.size THEN a.size ELSE b.size END AS size \
                        FROM below a JOIN below b ON b.id = a.id";

fn level(shape: Shape, below: &str) -> String {
    shape.level.replace("below", below)
}

/// A table under `views` views, the last read by a view chaining `queries`
/// `WITH` queries.
fn schema(shape: Shape, views: usize, queries: usize) -> String {
    let mut sql = format!(
        "CREATE TABLE items (id INT PRIMARY KEY, size {});\n\
         CREATE VIEW v0 AS SELECT i.id, i.size FROM items i;\n",
        shape.size
    );
    for view in 1..=views {
        let body = level(shape, &format!("v{}", view - 1));
        writeln!(sql, "CREATE VIEW v{view} AS {body};").unwrap();
    }
    write!(sql, "CREATE VIEW shown AS WITH q0 AS (SELECT v.id, v.size FROM v{views} v)").unwrap();
    for query in 1..=queries {
        let body = level(shape, &format!("q{}", query - 1));
        write!(sql, ", q{query} AS ({body})").unwrap();
    }
    writeln!(sql, " SELECT q.id, q.size FROM q{queries} q;").unwrap();
    sql
}

/// A stack of 12 levels fails the bound when each level multiplies the time,
/// before one of 30 would never end. Only the translation is timed, since
/// reading the server's catalog waits for a cluster.
fn assert_bounded(shape: Shape) {
    let options = Pg2SqliteOptions::default();
    for (views, queries) in [(12, 0), (0, 12), (30, 0), (0, 30), (15, 15)] {
        let translator = BothCatalogs::default().sql(&schema(shape, views, queries)).unwrap();
        let start = Instant::now();
        translator.batch().translate(&options).unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "{views} views and {queries} WITH queries over {} took {elapsed:?}",
            shape.size
        );
        translator.translate(&options).unwrap();
    }
}

#[test]
fn stacked_comparisons_translate_in_bounded_time() {
    for size in ["INT", "NUMERIC(10,2)", "TEXT"] {
        assert_bounded(Shape { size, level: COMPARED });
    }
}

#[test]
fn stacked_collated_text_translates_in_bounded_time() {
    assert_bounded(Shape {
        size: "TEXT",
        level: "SELECT a.id, lower(a.size) || upper(b.size) AS size FROM below a \
                JOIN below b ON b.id = a.id WHERE a.size > 'c' ORDER BY a.size",
    });
}

/// The same alias and column name mean another definition at each level.
#[test]
fn each_level_reads_its_own_definitions() {
    let rows = run_translated_default(
        "CREATE TABLE items (id INT PRIMARY KEY, price NUMERIC(10,2), label TEXT, made DATE);
         INSERT INTO items VALUES (1, 2.50, 'b', '2024-01-31');
         CREATE VIEW v0 AS SELECT a.id, a.price AS x, a.label AS y, a.made AS z FROM items a;
         CREATE VIEW v1 AS SELECT a.id, a.y AS x, a.z AS y, a.x AS z FROM v0 a;
         CREATE VIEW v2 AS
             SELECT a.id, CASE WHEN a.z > b.z THEN a.z ELSE b.z END AS x,
                    a.x || b.x AS y, a.y + 1 AS z
             FROM v1 a JOIN v1 b ON b.id = a.id;
         CREATE VIEW v3 AS
             SELECT a.id, (SELECT a.x + b.x FROM v2 b WHERE b.id = a.id) AS x,
                    a.y || b.z::TEXT AS y
             FROM v2 a JOIN v2 b ON b.id = a.id;
         SELECT a.x::TEXT || ' ' || a.y FROM v3 a;",
    );
    assert_eq!(rows, [Some("5.00 bb2024-02-01".to_owned())]);
}

/// A distance reads the type of its operands through the computed columns and
/// scalar subqueries below it.
#[test]
fn a_distance_over_computed_vectors_translates() {
    let script = translate_on_server(
        "CREATE EXTENSION vector;
         CREATE TABLE docs (id INT PRIMARY KEY, here vector(2), there vector(2));
         CREATE VIEW nearest AS
             SELECT d.id, CASE WHEN d.id > 1 THEN d.here ELSE d.there END AS spot FROM docs d;
         CREATE VIEW apart AS
             SELECT n.id, n.spot <-> (SELECT m.spot FROM nearest m WHERE m.id = 1) AS distance
             FROM nearest n;",
        &Pg2SqliteOptions::default(),
    )
    .unwrap();
    let view = script.iter().map(ToString::to_string).find(|sql| sql.contains("VIEW apart"));
    let view = view.expect("the view over the distance");
    let distance = "vec_distance_L2(n.spot, (SELECT m.spot FROM nearest AS m WHERE m.id = 1))";
    assert!(view.contains(distance), "{view}");
}
