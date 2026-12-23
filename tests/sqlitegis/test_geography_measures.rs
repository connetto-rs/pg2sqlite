//! A measurement over a `geography` column is curved-earth, not planar.
//!
//! PostgreSQL measures `geography` on the WGS84 ellipsoid and answers metres.
//! The translator treated `geography` and `geometry` as one type, so every
//! measure forwarded to SQLiteGIS's planar implementation and answered
//! degrees: `ST_Distance` over a one-degree diagonal gave 1.41 where
//! PostgreSQL gives 156899.57, out by a factor of 110000 and in the wrong
//! unit.
//!
//! SQLiteGIS 0.1.5 carries an ellipsoid variant of all five measures, so every
//! one routes and every one is exact. The 0.1.0 the crate pinned before had
//! only a sphere length and no curved-earth area or perimeter at all, which is
//! why the dependency floor moved with this.
//!
//! Every PostgreSQL number below was read off PostGIS 3.5 on PostgreSQL 17.

#![cfg(feature = "sqlitegis")]

use diesel::{QueryableByName, RunQueryDsl, sql_query, sql_types::Double};
use helpers::sqlitegis::sqlitegis_connection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

const SCHEMA: &str = "CREATE TABLE g (id INT PRIMARY KEY, geog geography, geom geometry);";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_sqlitegis_enabled()
}

fn translate(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}\n{pg}"))
        .expect("parse")
        .translate_to_sql(&options())
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a probe statement")
}

#[derive(QueryableByName)]
struct Measure {
    #[diesel(sql_type = Double)]
    val: f64,
}

/// Runs the emitted expression against SQLiteGIS, with the operands supplied
/// as SRID 4326 literals, which is what the curved-earth functions require.
fn evaluate(pg: &str, substitutions: &[(&str, &str)]) -> f64 {
    let mut probe = translate(pg);
    for (column, literal) in substitutions {
        probe = probe.replace(column, literal);
    }
    let sql =
        probe.replace(" FROM g", "").replacen("SELECT ", "SELECT CAST(", 1) + " AS REAL) AS val";
    let mut connection = sqlitegis_connection();
    sql_query(&sql)
        .load::<Measure>(&mut connection)
        .unwrap_or_else(|error| panic!("emitted probe failed: {error}\n{sql}"))
        .first()
        .expect("a row")
        .val
}

const POINT_A: &str = "ST_SetSRID(ST_Point(0, 0), 4326)";
const POINT_B: &str = "ST_SetSRID(ST_Point(1, 1), 4326)";
const LINE: &str = "ST_SetSRID(ST_GeomFromText('LINESTRING(0 0, 1 1)'), 4326)";
const SQUARE: &str = "ST_SetSRID(ST_GeomFromText('POLYGON((0 0,1 0,1 1,0 1,0 0))'), 4326)";

// ---------- what is routed ----------

#[test]
fn geography_measurements_use_ellipsoidal_metric_units() {
    enum Expectation<'case> {
        Emitted(&'case str),
        Measure { column: &'case str, literal: &'case str, expected: f64, tolerance: f64 },
    }
    let points = format!("{POINT_A}, {POINT_B}");
    for (query, expected) in [
        (
            "SELECT ST_Distance(geog, geog) FROM g;",
            Expectation::Measure {
                column: "geog, geog",
                literal: &points,
                expected: 156_899.568_291_34,
                tolerance: 1e-6,
            },
        ),
        (
            "SELECT ST_DWithin(geog, geog, 100) FROM g;",
            Expectation::Emitted("SELECT ST_DWithinSpheroid(geog, geog, 100) FROM g"),
        ),
        (
            "SELECT ST_Length(geog) FROM g;",
            Expectation::Measure {
                column: "geog",
                literal: LINE,
                expected: 156_899.568_291_340_29,
                tolerance: 1.0,
            },
        ),
        (
            "SELECT ST_Area(geog) FROM g;",
            Expectation::Measure {
                column: "geog",
                literal: SQUARE,
                expected: 12_308_778_361.469_454,
                tolerance: 1_000.0,
            },
        ),
        (
            "SELECT ST_Perimeter(geog) FROM g;",
            Expectation::Measure {
                column: "geog",
                literal: SQUARE,
                expected: 443_770.917_248_302,
                tolerance: 1.0,
            },
        ),
    ] {
        std::panic::catch_unwind(|| {
            match expected {
                Expectation::Emitted(expected) => assert_eq!(translate(query), expected, "{query}"),
                Expectation::Measure { column, literal, expected, tolerance } => {
                    let measurement = evaluate(query, &[(column, literal)]);
                    assert!((measurement - expected).abs() < tolerance, "{query} {measurement}");
                }
            }
        })
        .expect(query);
    }
}

// ---------- geometry is untouched ----------

/// A `geometry` column is planar in PostgreSQL too, so nothing about it
/// changes. This is what stops the routing from being applied to the whole
/// spatial family.
#[test]
fn every_measure_over_geometry_stays_planar() {
    for call in
        ["ST_Distance(geom, geom)", "ST_Length(geom)", "ST_Area(geom)", "ST_Perimeter(geom)"]
    {
        assert_eq!(translate(&format!("SELECT {call} FROM g;")), format!("SELECT {call} FROM g"));
    }
    assert_eq!(
        translate("SELECT ST_DWithin(geom, geom, 100) FROM g;"),
        "SELECT ST_DWithin(geom, geom, 100) FROM g"
    );
}

// ---------- ST_Buffer unit-mismatch refusal (R2-19) ----------

/// PostGIS `ST_Buffer` on a `geography` column computes in metres on the WGS84
/// ellipsoid. The SQLiteGIS passthrough is planar and reads the radius in
/// degrees, giving a result wrong by ~111000. The translator must refuse
/// rather than silently emit a wrong buffer.
///
/// Measured state before fix: both geometry and geography ST_Buffer passed
/// through without error. After the fix the geography case is refused.
#[test]
fn st_buffer_over_geography_is_refused() {
    let err = Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}\nSELECT ST_Buffer(geog, 100) FROM g;"))
        .expect("parse")
        .translate_to_sql(&options())
        .expect_err("ST_Buffer on geography must be refused")
        .to_string();
    // The message must name the unit problem.
    assert!(
        err.to_lowercase().contains("metre")
            || err.to_lowercase().contains("meter")
            || err.to_lowercase().contains("degree")
            || err.to_lowercase().contains("unit"),
        "refusal must name the unit mismatch (metres vs degrees), got: {err}"
    );
}
