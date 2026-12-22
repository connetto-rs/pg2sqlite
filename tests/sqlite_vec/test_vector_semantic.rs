//! Semantic tests for pgvector to sqlite-vec translation.
//!
//! These tests verify that the translated SQL actually works with sqlite-vec,
//! triggers sync correctly, and KNN queries return correct results.
//!
//! # Performance Limitation
//!
//! sqlite-vec v0.1.x uses brute-force search (O(n)), not ANN indexing (O(log
//! n)). The vec0 virtual table provides optimized storage and SIMD
//! acceleration, yielding ~1.5x speedup over naive table scans, but not the
//! O(log n) performance of true indexed search (HNSW, IVFFlat, etc.).
//!
//! ANN support is actively being developed:
//! <https://github.com/asg017/sqlite-vec/issues/25>
//!
//! The translation is correct and will automatically benefit when ANN is added.

#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]

use diesel::{QueryResult, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;
use zerocopy::IntoBytes;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, raw_query},
};

/// Translates `sql` with default options, applies every emitted statement to
/// a fresh in-memory database, and returns it.
fn translated_database(sql: &str) -> QueryResult<SqliteConnection> {
    let options = Pg2SqliteOptions::default();
    let translated =
        BothCatalogs::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let mut connection = helpers::vec_connection();
    for stmt in &translated {
        connection.batch_execute(&stmt.to_string())?;
    }
    Ok(connection)
}

#[test]
fn test_vec0_knn_query_correctness() -> QueryResult<()> {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            embedding vector(4)
        );
    ";

    let mut connection = translated_database(sql)?;

    // Insert vectors at known positions
    let v1: Vec<f32> = vec![1.0, 0.0, 0.0, 0.0]; // Unit vector along x
    let v2: Vec<f32> = vec![0.0, 1.0, 0.0, 0.0]; // Unit vector along y
    let v3: Vec<f32> = vec![0.9, 0.1, 0.0, 0.0]; // Close to v1

    raw_query::execute(
        &mut connection,
        "INSERT INTO items (id, name, embedding) VALUES (1, 'x-axis', ?)",
        crate::params![v1.as_bytes()],
    )?;
    raw_query::execute(
        &mut connection,
        "INSERT INTO items (id, name, embedding) VALUES (2, 'y-axis', ?)",
        crate::params![v2.as_bytes()],
    )?;
    raw_query::execute(
        &mut connection,
        "INSERT INTO items (id, name, embedding) VALUES (3, 'near-x', ?)",
        crate::params![v3.as_bytes()],
    )?;

    // Query for nearest neighbor to [1,0,0,0] - should be id=1 (exact match)
    // then id=3 (close)
    let query_vec: Vec<f32> = vec![1.0, 0.0, 0.0, 0.0];

    let results: Vec<(i32, f64)> = raw_query::query(
        &mut connection,
        "SELECT id_id, distance FROM items_embedding_vec \
         WHERE embedding MATCH ? \
         ORDER BY distance \
         LIMIT 3",
        crate::params![query_vec.as_bytes()],
    )?
    .into_iter()
    .map(|row| (row.get(0), row.get(1)))
    .collect();

    assert_eq!(results.len(), 3);
    // First result should be id=1 (exact match, distance ~0)
    assert_eq!(results[0].0, 1, "Nearest neighbor should be id=1");
    assert!(results[0].1 < 0.01, "Distance to exact match should be ~0");
    // Second should be id=3 (close to query)
    assert_eq!(results[1].0, 3, "Second nearest should be id=3");

    Ok(())
}

#[derive(Clone, Copy)]
enum Expectation<'case> {
    Nearest(i32, &'case [f32]),
    Count(i32),
    PrimaryKey(i32),
    Remaining(i32, i32),
}

/// Applies a mutation and checks the vector index.
fn check_vector_mutation(
    name: &str,
    initial: &[(i32, Option<&[f32]>)],
    initial_count: Option<i32>,
    mutation: &str,
    vector: Option<&[f32]>,
    expected: Expectation<'_>,
) -> QueryResult<()> {
    let mut connection = translated_database(
        "CREATE EXTENSION vector;
         CREATE TABLE items (id INTEGER PRIMARY KEY, embedding vector(4));",
    )?;
    for &(identifier, embedding) in initial {
        if let Some(embedding) = embedding {
            raw_query::execute(
                &mut connection,
                "INSERT INTO items (id, embedding) VALUES (?, ?)",
                crate::params![identifier, embedding.as_bytes()],
            )?;
        } else {
            raw_query::execute(
                &mut connection,
                "INSERT INTO items (id, embedding) VALUES (?, NULL)",
                crate::params![identifier],
            )?;
        }
    }
    if let Some(expected_count) = initial_count {
        let count: i32 = raw_query::query_value(
            &mut connection,
            "SELECT COUNT(*) FROM items_embedding_vec",
            [],
        )?;
        assert_eq!(count, expected_count, "{name}");
    }
    if let Some(vector) = vector {
        raw_query::execute(&mut connection, mutation, crate::params![vector.as_bytes()])?;
    } else {
        raw_query::execute(&mut connection, mutation, [])?;
    }
    match expected {
        Expectation::Nearest(expected_identifier, vector) => {
            let row = raw_query::query_row(
                &mut connection,
                "SELECT id_id, distance FROM items_embedding_vec WHERE embedding MATCH ? LIMIT 1",
                crate::params![vector.as_bytes()],
            )?;
            let identifier: i32 = row.get(0);
            let distance: f64 = row.get(1);
            assert_eq!(identifier, expected_identifier, "{name}");
            assert!(distance < 0.01, "{name}");
        }
        Expectation::Count(expected_count) => {
            let count: i32 = raw_query::query_value(
                &mut connection,
                "SELECT COUNT(*) FROM items_embedding_vec",
                [],
            )?;
            assert_eq!(count, expected_count, "{name}");
        }
        Expectation::PrimaryKey(expected_identifier) => {
            let identifier: i32 = raw_query::query_value(
                &mut connection,
                "SELECT id_id FROM items_embedding_vec",
                [],
            )?;
            assert_eq!(identifier, expected_identifier, "{name}");
        }
        Expectation::Remaining(expected_count, expected_identifier) => {
            let count: i32 = raw_query::query_value(
                &mut connection,
                "SELECT COUNT(*) FROM items_embedding_vec",
                [],
            )?;
            assert_eq!(count, expected_count, "{name}");
            let identifier: i32 = raw_query::query_value(
                &mut connection,
                "SELECT id_id FROM items_embedding_vec",
                [],
            )?;
            assert_eq!(identifier, expected_identifier, "{name}");
        }
    }
    Ok(())
}

#[test]
fn vector_index_tracks_embeddings_nulls_primary_keys_and_deletions() {
    let first = &[1.0_f32, 0.0, 0.0, 0.0][..];
    let second = &[0.0_f32, 1.0, 0.0, 0.0][..];
    for (name, initial, initial_count, mutation, vector, expected) in [
        (
            "changed embedding",
            &[(1, Some(first))][..],
            None,
            "UPDATE items SET embedding = ? WHERE id = 1",
            Some(second),
            Expectation::Nearest(1, second),
        ),
        (
            "vector to null",
            &[(1, Some(first))][..],
            Some(1),
            "UPDATE items SET embedding = NULL WHERE id = 1",
            None,
            Expectation::Count(0),
        ),
        (
            "null to vector",
            &[(1, None)][..],
            Some(0),
            "UPDATE items SET embedding = ? WHERE id = 1",
            Some(second),
            Expectation::Nearest(1, second),
        ),
        (
            "primary key",
            &[(1, Some(first))][..],
            None,
            "UPDATE items SET id = 2 WHERE id = 1",
            None,
            Expectation::PrimaryKey(2),
        ),
        (
            "deleted row",
            &[(1, Some(first)), (2, Some(second))][..],
            Some(2),
            "DELETE FROM items WHERE id = 1",
            None,
            Expectation::Remaining(1, 2),
        ),
    ] {
        std::panic::catch_unwind(|| {
            check_vector_mutation(name, initial, initial_count, mutation, vector, expected)
        })
        .expect(name)
        .unwrap_or_else(|error| panic!("{name} {error}"));
    }
}
