//! Tests for vector (sqlite-vec) with Row Level Security (RLS).
//!
//! These tests verify that when a table has RLS enabled, vec0 synchronization
//! triggers are correctly attached to the backing table (e.g.,
//! `embeddings_rls`) instead of the view (e.g., `embeddings`).

#![allow(dead_code, clippy::cast_sign_loss, clippy::cast_precision_loss)]

use diesel::prelude::*;
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

// Schema definitions for test tables
//
// NOTE: The `embeddings_rls` backing table schema is ONLY for testing.
// Real applications should only define the `embeddings` view schema.
// Backing tables are implementation details of RLS translation.

diesel::table! {
    /// Backing table for embeddings with RLS.
    ///
    /// **Testing only** - Real applications should use the `embeddings` view schema.
    embeddings_rls (id) {
        /// Embedding ID.
        id -> Nullable<Integer>,
        /// Document content.
        content -> Text,
        /// Vector embedding data.
        embedding -> Binary,
    }
}

diesel::table! {
    /// Embeddings view (RLS-filtered).
    ///
    /// **This is what real applications should use** for transparent RLS enforcement.
    embeddings (id) {
        /// Embedding ID.
        id -> Nullable<Integer>,
        /// Document content.
        content -> Text,
        /// Vector embedding data.
        embedding -> Binary,
    }
}

diesel::table! {
    /// Vec0 virtual table for vector similarity search.
    embeddings_embedding_vec (rowid) {
        /// Row ID.
        rowid -> Integer,
        /// Vector data.
        embedding -> Binary,
    }
}

/// An embedding record.
#[derive(Insertable)]
#[diesel(table_name = embeddings)]
struct Embedding<'a> {
    /// Document content.
    content: &'a str,
    /// Vector embedding data.
    embedding: &'a [u8],
}

/// Verifies `vec0` synchronization through an RLS view.
#[test]
fn test_vec0_sync_works_with_rls() -> Result<(), Box<dyn std::error::Error>> {
    helpers::register_sqlite_vec();
    let mut conn = establish_connection();
    let fixture = include_str!("../fixtures/vector_rls.sql");
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit".to_string());
    let translated = BothCatalogs::default().sql(fixture)?.translate(&options)?.into_vec();

    // Execute translated SQL
    for stmt in &translated {
        diesel::sql_query(stmt.to_string()).execute(&mut conn)?;
    }

    // Insert embedding via view (which has INSTEAD OF trigger)
    // The INSTEAD OF trigger should insert into embeddings_rls
    // Create a zeroblob of 1536 bytes for the embedding
    let zeroblob = vec![0u8; 1536];
    diesel::insert_into(embeddings::table)
        .values(&Embedding { content: "test document", embedding: &zeroblob })
        .execute(&mut conn)?;

    // Check that embedding was inserted into the backing table
    let count: i64 = embeddings_rls::table.count().get_result(&mut conn)?;

    assert_eq!(count, 1, "Should have 1 embedding in backing table");

    // Check that vec0 table was synchronized.
    let vec0_count: i64 = embeddings_embedding_vec::table.count().get_result(&mut conn)?;

    assert_eq!(vec0_count, 1, "Should have 1 entry in vec0 table");

    Ok(())
}
