//! Tests for FTS5 full-text search with Row Level Security (RLS).
//!
//! These tests verify that when a table has RLS enabled, FTS5 synchronization
//! triggers are correctly attached to the backing table (e.g., `documents_rls`)
//! instead of the view (e.g., `documents`).

#![allow(dead_code, clippy::cast_sign_loss, clippy::cast_precision_loss)]

use diesel::prelude::*;
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

// Schema definitions for test tables
//
// NOTE: The `documents_rls` backing table schema is ONLY for testing.
// Real applications should only define the `documents` view schema.
// Backing tables are implementation details of RLS translation.

diesel::table! {
    /// Backing table for documents with RLS.
    ///
    /// **Testing only** - Real applications should use the `documents` view schema.
    documents_rls (id) {
        /// Document ID.
        id -> Nullable<Integer>,
        /// Document title.
        title -> Text,
        /// Document content.
        content -> Text,
    }
}

diesel::table! {
    /// Documents view (RLS-filtered).
    ///
    /// **This is what real applications should use** for transparent RLS enforcement.
    documents (id) {
        /// Document ID.
        id -> Nullable<Integer>,
        /// Document title.
        title -> Text,
        /// Document content.
        content -> Text,
    }
}

/// A document record.
#[derive(Insertable)]
#[diesel(table_name = documents)]
struct Document<'a> {
    /// Document title.
    title: &'a str,
    /// Document content.
    content: &'a str,
}

/// Diesel functionality test: verify that FTS5 search actually works with RLS
/// tables.
#[test]
fn test_fts5_search_works_with_rls() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = establish_connection();
    let fixture = include_str!("../fixtures/fts5_rls.sql");
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit".to_string());
    let translated = BothCatalogs::default().sql(fixture)?.translate(&options)?.into_vec();

    // Execute translated SQL
    for stmt in &translated {
        diesel::sql_query(stmt.to_string()).execute(&mut conn)?;
    }

    // Insert document via view (which has INSTEAD OF trigger)
    // The INSTEAD OF trigger should insert into documents_rls
    diesel::insert_into(documents::table)
        .values(&Document {
            title: "Rust Programming",
            content: "Learn about Rust systems programming language",
        })
        .execute(&mut conn)?;

    diesel::insert_into(documents::table)
        .values(&Document { title: "Python Tutorial", content: "Python for data science" })
        .execute(&mut conn)?;

    // Check that documents were inserted into the backing table
    let count: i64 = documents_rls::table.count().get_result(&mut conn)?;

    assert_eq!(count, 2, "Should have 2 documents in backing table");

    // Search using FTS5. Note: FTS5 queries require raw SQL since they use
    // the MATCH operator.
    let results: Vec<helpers::Count> = diesel::sql_query(
        "SELECT COUNT(*) as count FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'Rust'",
    )
    .load(&mut conn)?;

    assert!(!results.is_empty() && results[0].count > 0, "Should find search results for 'Rust'");

    // Verify we can find both documents with different search terms
    let rust_count: i64 = diesel::sql_query(
        "SELECT COUNT(*) as count FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'programming'",
    )
    .get_result::<helpers::Count>(&mut conn)?
    .count;

    assert_eq!(rust_count, 1, "Should find 1 result for 'programming'");

    let python_count: i64 = diesel::sql_query(
        "SELECT COUNT(*) as count FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'Python'",
    )
    .get_result::<helpers::Count>(&mut conn)?
    .count;

    assert_eq!(python_count, 1, "Should find 1 result for 'Python'");

    Ok(())
}
