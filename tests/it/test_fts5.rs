//! Tests for FTS5 full-text search translation from PostgreSQL GIN/tsvector.

#![allow(dead_code, clippy::cast_sign_loss, clippy::cast_precision_loss)]

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs, support::fts5::DOCUMENTS_SQL};

diesel::table! {
    /// Documents table for full-text search testing.
    documents (id) {
        /// Document ID.
        id -> Integer,
        /// Document title.
        title -> Text,
        /// Document body content.
        body -> Text,
    }
}

diesel::table! {
    /// Articles table for multi-column full-text search testing.
    articles (id) {
        /// Article ID.
        id -> Integer,
        /// Article title.
        title -> Text,
        /// Article summary.
        summary -> Text,
        /// Article content.
        content -> Text,
    }
}

/// A new document to be inserted (without ID, as it's auto-generated).
#[derive(Insertable)]
#[diesel(table_name = documents)]
struct NewDocument<'a> {
    /// Document title.
    title: &'a str,
    /// Document body content.
    body: &'a str,
}

/// A new article to be inserted (without ID, as it's auto-generated).
#[derive(Insertable)]
#[diesel(table_name = articles)]
struct NewArticle<'a> {
    /// Article title.
    title: &'a str,
    /// Article summary.
    summary: &'a str,
    /// Article content.
    content: &'a str,
}

/// Query result for FTS5 search operations returning id and title.
#[derive(QueryableByName, Debug)]
struct SearchResult {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Text)]
    title: String,
}

#[test]
fn a_conditional_fts_document_is_refused() {
    let sql = "
        CREATE TABLE docs (
            id INT PRIMARY KEY,
            title TEXT,
            body TEXT,
            extra TEXT,
            flag BOOL
        );
        CREATE INDEX docs_search ON docs USING GIN (
            to_tsvector('english', (CASE WHEN flag THEN title ELSE body END) || extra)
        );
    ";
    let error = BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("FTS5 cannot reproduce a conditional document")
        .to_string();
    assert!(error.contains("CASE") && error.contains("FTS5"), "unexpected error: {error}");
}

#[test]
fn test_fts5_multi_column_search() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE articles (
            id SERIAL PRIMARY KEY,
            title TEXT NOT NULL,
            summary TEXT NOT NULL,
            content TEXT NOT NULL
        );
        CREATE INDEX idx_articles_search ON articles
            USING GIN (to_tsvector('english', title || ' ' || summary || ' ' || content));
    ";

    let mut connection = helpers::apply_default(sql)?;

    // Insert articles with search terms in different columns using Diesel ORM
    diesel::insert_into(articles::table)
        .values(&[
            NewArticle {
                title: "UniqueTitle",
                summary: "Generic summary",
                content: "Generic content",
            },
            NewArticle {
                title: "Normal Title",
                summary: "UniqueSummary here",
                content: "Generic content",
            },
            NewArticle {
                title: "Normal Title",
                summary: "Generic summary",
                content: "UniqueContent inside",
            },
        ])
        .execute(&mut connection)?;

    // No manual rebuild needed - triggers keep FTS5 in sync automatically!

    // Search should find term in title
    #[derive(QueryableByName, Debug)]
    struct ArticleResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
    }

    let results = diesel::sql_query(
        "SELECT a.id FROM articles a \
         WHERE a.id IN (SELECT rowid FROM idx_articles_search_fts WHERE idx_articles_search_fts MATCH 'uniquetitle')",
    )
    .load::<ArticleResult>(&mut connection)?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, 1);

    // Search should find term in summary
    let results = diesel::sql_query(
        "SELECT a.id FROM articles a \
         WHERE a.id IN (SELECT rowid FROM idx_articles_search_fts WHERE idx_articles_search_fts MATCH 'uniquesummary')",
    )
    .load::<ArticleResult>(&mut connection)?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, 2);

    // Search should find term in content
    let results = diesel::sql_query(
        "SELECT a.id FROM articles a \
         WHERE a.id IN (SELECT rowid FROM idx_articles_search_fts WHERE idx_articles_search_fts MATCH 'uniquecontent')",
    )
    .load::<ArticleResult>(&mut connection)?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, 3);

    Ok(())
}

#[test]
fn test_fts5_triggers_update_delete() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = helpers::apply_default(DOCUMENTS_SQL)?;

    // Insert a document using Diesel ORM (use unique terms in body only, not in
    // title)
    diesel::insert_into(documents::table)
        .values(NewDocument { title: "Test Document", body: "initial content here" })
        .execute(&mut connection)?;

    // Verify it's searchable using FTS5 MATCH (must use raw SQL for
    // FTS5-specific syntax)
    #[derive(QueryableByName, Debug)]
    struct DocResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
    }

    let results = diesel::sql_query(
        "SELECT d.id FROM documents d \
         WHERE d.id IN (SELECT rowid FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'initial')",
    )
    .load::<DocResult>(&mut connection)?;
    assert_eq!(results.len(), 1, "Should find 'initial' after insert");

    // UPDATE the document using Diesel ORM - trigger should update FTS5 index
    diesel::update(documents::table.filter(documents::id.eq(1)))
        .set(documents::body.eq("modified content now"))
        .execute(&mut connection)?;

    // 'initial' should no longer be found
    let results = diesel::sql_query(
        "SELECT d.id FROM documents d \
         WHERE d.id IN (SELECT rowid FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'initial')",
    )
    .load::<DocResult>(&mut connection)?;
    assert_eq!(results.len(), 0, "Should NOT find 'initial' after update");

    // 'modified' should now be found
    let results = diesel::sql_query(
        "SELECT d.id FROM documents d \
         WHERE d.id IN (SELECT rowid FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'modified')",
    )
    .load::<DocResult>(&mut connection)?;
    assert_eq!(results.len(), 1, "Should find 'modified' after update");

    // DELETE the document using Diesel ORM - trigger should remove from FTS5
    // index
    diesel::delete(documents::table.filter(documents::id.eq(1))).execute(&mut connection)?;

    // 'modified' should no longer be found
    let results = diesel::sql_query(
        "SELECT d.id FROM documents d \
         WHERE d.id IN (SELECT rowid FROM idx_documents_search_fts WHERE idx_documents_search_fts MATCH 'modified')",
    )
    .load::<DocResult>(&mut connection)?;
    assert_eq!(results.len(), 0, "Should NOT find 'modified' after delete");

    Ok(())
}

#[test]
fn test_prefix_matching_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = format!(
        "{DOCUMENTS_SQL}
        SELECT * FROM documents WHERE to_tsvector('english', title) @@ to_tsquery('prog:*');"
    );

    let options = Pg2SqliteOptions::default();
    let translated = helpers::translate_pg(&sql, &options).expect("parse and translate");
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test documents
    diesel::insert_into(documents::table)
        .values(&[
            NewDocument { title: "Programming Guide", body: "Learn to program" },
            NewDocument { title: "Cooking Recipes", body: "Delicious food" },
            NewDocument { title: "Progress Report", body: "Project status" },
        ])
        .execute(&mut connection)?;

    // Get and execute the SELECT statement with prefix search
    let select_stmt = helpers::user_statement_of(&translated, "SELECT").clone();

    let results = diesel::sql_query(&select_stmt).load::<SearchResult>(&mut connection)?;

    // Should match "Programming" and "Progress" (both start with "prog")
    assert_eq!(results.len(), 2, "Prefix 'prog*' should match 'Programming' and 'Progress'");

    Ok(())
}

#[test]
fn test_tsquery_operators_translation() {
    // Test AND operator (&)
    let sql_and = "
        CREATE TABLE docs (id SERIAL PRIMARY KEY, body TEXT NOT NULL);
        CREATE INDEX idx ON docs USING GIN (to_tsvector('english', body));
        SELECT * FROM docs WHERE to_tsvector('english', body) @@ to_tsquery('rust & safety');
    ";
    let select = helpers::translate::translate_default_first_query(sql_and);
    assert!(
        select.contains("rust safety") || select.contains("rust  safety"),
        "AND operator should translate to space, got: {select}"
    );
    // Prove the emitted DDL and DQL run, which the typed DSL cannot express.
    helpers::apply_default(sql_and).expect("translated AND statement must execute");

    // Test OR operator (|)
    let sql_or = "
        CREATE TABLE docs2 (id SERIAL PRIMARY KEY, body TEXT NOT NULL);
        CREATE INDEX idx2 ON docs2 USING GIN (to_tsvector('english', body));
        SELECT * FROM docs2 WHERE to_tsvector('english', body) @@ to_tsquery('rust | python');
    ";
    let select = helpers::translate::translate_default_first_query(sql_or);
    assert!(select.contains("rust OR python"), "OR operator should translate to OR, got: {select}");
    // Prove the emitted DDL and DQL run, which the typed DSL cannot express.
    helpers::apply_default(sql_or).expect("translated OR statement must execute");

    // Test NOT operator (!)
    let sql_not = "
        CREATE TABLE docs3 (id SERIAL PRIMARY KEY, body TEXT NOT NULL);
        CREATE INDEX idx3 ON docs3 USING GIN (to_tsvector('english', body));
        SELECT * FROM docs3 WHERE to_tsvector('english', body) @@ to_tsquery('rust & !python');
    ";
    let select = helpers::translate::translate_default_first_query(sql_not);
    assert!(select.contains("NOT python"), "NOT operator should translate to NOT, got: {select}");
    // Prove the emitted DDL and DQL run, which the typed DSL cannot express.
    helpers::apply_default(sql_not).expect("translated NOT statement must execute");
}

#[test]
fn test_ts_rank_error_message() {
    let sql = "
        CREATE TABLE documents (
            id SERIAL PRIMARY KEY,
            body TEXT NOT NULL
        );
        SELECT ts_rank(to_tsvector('english', body), to_tsquery('rust')) FROM documents;
    ";

    let options = Pg2SqliteOptions::default();
    let result = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);

    assert!(result.is_err(), "ts_rank should produce an error");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("ts_rank") || err.contains("bm25"),
        "Error should mention ts_rank or bm25: {err}"
    );
}

#[test]
fn a_table_without_a_primary_key_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE notes (body TEXT);
             CREATE INDEX notes_search ON notes USING GIN (to_tsvector('english', body));",
        )
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("FTS5 has no key to tie its rows to")
        .to_string();
    assert!(error.contains("primary key"), "unexpected error: {error}");
}

/// PostgreSQL schema with a partial full-text index over published posts.
const PARTIAL_GIN_SQL: &str = "
    CREATE TABLE filterable_posts (
        id INTEGER PRIMARY KEY,
        title TEXT NOT NULL,
        published BOOLEAN NOT NULL
    );
    CREATE INDEX filterable_posts_fts_idx ON filterable_posts
        USING gin (to_tsvector('english', title))
        WHERE published = true;
";

/// The search every partial-index test reads, over every post.
const GARDEN_SEARCH: &str = "SELECT id FROM filterable_posts
    WHERE to_tsvector('english', title) @@ to_tsquery('garden') ORDER BY id;";

/// The backfill of a partial index reaches the rows its predicate leaves out.
#[test]
fn a_partial_index_backfills_rows_outside_its_predicate() {
    let found = helpers::run_translated::run_translated_default(&format!(
        "CREATE TABLE filterable_posts (
            id INTEGER PRIMARY KEY,
            title TEXT NOT NULL,
            published BOOLEAN NOT NULL
        );
        INSERT INTO filterable_posts VALUES (1, 'garden lamp', true), (2, 'garden kettle', false);
        CREATE INDEX filterable_posts_fts_idx ON filterable_posts
            USING gin (to_tsvector('english', title))
            WHERE published = true;
        {GARDEN_SEARCH}"
    ));
    assert_eq!(found, [Some("1".to_string()), Some("2".to_string())]);
}

/// Indexing the rows the predicate leaves out changes no answer, only the
/// index's size, so the dropped predicate is reported as a warning.
#[test]
fn a_partial_full_text_index_warns_that_it_drops_its_predicate() {
    let warnings = BothCatalogs::default()
        .sql(PARTIAL_GIN_SQL)
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate")
        .warnings;

    assert!(
        warnings.iter().any(|warning| {
            matches!(
                warning,
                pg2sqlite::warnings::TranslationWarning::LossyDrop { construct, .. }
                    if *construct == "partial full-text index predicate"
            )
        }),
        "expected a LossyDrop naming the predicate, got {warnings:?}"
    );
}
