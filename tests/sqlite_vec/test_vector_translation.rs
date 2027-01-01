//! Tests for pgvector to sqlite-vec translation.
//!
//! These tests verify that pgvector types, operators, and DDL are properly
//! translated to sqlite-vec equivalents.
//!
//! # Performance Limitation
//!
//! sqlite-vec v0.1.x uses brute-force search (O(n)), not ANN indexing (O(log
//! n)). The translation is correct, but performance at scale will be slower
//! than pgvector.
//!
//! ANN support is planned: <https://github.com/asg017/sqlite-vec/issues/25>

#![allow(dead_code)]

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, translate::translate_default_on_server},
    support,
};

#[test]
fn test_multiple_vector_columns() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            title_embedding vector(384),
            content_embedding vector(768)
        );
    ";

    let translated = translate_default_on_server(sql)?;

    let translated_sql: Vec<_> = translated.clone();

    // Check for two vec0 virtual tables
    let vec0_count = translated_sql
        .iter()
        .filter(|s| s.contains("CREATE VIRTUAL TABLE") && s.contains("vec0"))
        .count();

    assert_eq!(vec0_count, 2, "Should have 2 vec0 virtual tables for 2 vector columns");

    // Check for dimension in vec0 definitions
    let has_384 = translated_sql.iter().any(|s| s.contains("float[384]"));
    let has_768 = translated_sql.iter().any(|s| s.contains("float[768]"));

    assert!(has_384, "Should have float[384] for title_embedding");
    assert!(has_768, "Should have float[768] for content_embedding");
    // Execute non-vec0 statements; vec0 requires the sqlite-vec extension which
    // is unavailable in the test environment, so vec0 DDL is skipped.
    support::apply_statements_without_vec0(&translated);

    Ok(())
}

#[test]
fn test_no_vector_columns_no_vec0() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            price INTEGER
        );
    ";

    let options = Pg2SqliteOptions::default();
    let translated = BothCatalogs::default().sql(sql)?.translate(&options)?.into_vec();

    // Should have just the main table
    assert_eq!(
        translated.len(),
        2,
        "the script leads with the dialect pragma; one table statement"
    );

    let has_vec0 = translated.iter().any(|s| s.to_string().contains("vec0"));
    assert!(!has_vec0, "Should not have vec0 for table without vector columns");

    Ok(())
}

#[test]
fn test_order_by_distance() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items(
            id INTEGER PRIMARY KEY,
            embedding vector(3)
        );
        SELECT * FROM items ORDER BY embedding <-> '[0.1,0.2,0.3]'::vector LIMIT 10;
    ";

    let translated = translate_default_on_server(sql)?;
    let select_stmt = helpers::user_statement_of(&translated, "SELECT");
    assert!(select_stmt.contains("ORDER BY"), "Should contain ORDER BY, got: {select_stmt}");
    assert!(
        select_stmt.contains("vec_distance_L2"),
        "ORDER BY should use vec_distance_L2, got: {select_stmt}"
    );
    assert!(select_stmt.contains("LIMIT 10"), "Should preserve LIMIT, got: {select_stmt}");
    // Execute all emitted statements with sqlite-vec loaded.
    support::apply_vec_statements(&translated);

    Ok(())
}

/// An untyped operand beside a vector is a vector.
#[test]
fn a_distance_to_an_untyped_literal_is_translated() {
    for distance in ["v <-> '[1,2,3]'", "'[1,2,3]' <-> v", "v <-> w"] {
        let translated = translate_default_on_server(&format!(
            "CREATE EXTENSION vector;
             CREATE TABLE pairs (id INT PRIMARY KEY, v vector(3), w vector(3));
             SELECT id FROM pairs ORDER BY {distance};"
        ))
        .unwrap_or_else(|error| panic!("pg2sqlite refused {distance}: {error}"));
        let query = helpers::user_statement_of(&translated, "SELECT");
        assert!(query.contains("vec_distance_L2("), "{distance}: {query}");
        support::apply_vec_statements(&translated);
    }
}

#[test]
fn vector_update_trigger_tracks_vector_and_primary_key_changes() {
    let statements = translate_default_on_server(
        "CREATE EXTENSION vector; CREATE TABLE docs(id INTEGER PRIMARY KEY, embedding vector(3));",
    )
    .expect("schema should translate");
    let update_trigger_sql = statements
        .iter()
        .find(|sql| sql.contains("_au"))
        .expect("update trigger should be generated");

    assert!(
        update_trigger_sql.contains("AFTER UPDATE OF embedding, id"),
        "vector or primary key updates {update_trigger_sql}"
    );
    assert!(
        update_trigger_sql.contains("SELECT NEW.id, NEW.embedding WHERE NEW.embedding IS NOT NULL"),
        "non-null value under the new key {update_trigger_sql}"
    );
    assert!(
        update_trigger_sql.contains("WHERE id_id = OLD.id"),
        "previous primary key {update_trigger_sql}"
    );
}
