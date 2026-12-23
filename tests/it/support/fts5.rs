//! FTS5 fixtures shared by the FTS5 tests.

/// A plain `documents` table with a GIN index over the whole document, the
/// schema the FTS5 search tests seed.
pub const DOCUMENTS_SQL: &str = "
    CREATE TABLE documents (
        id SERIAL PRIMARY KEY,
        title TEXT NOT NULL,
        body TEXT NOT NULL
    );
    CREATE INDEX idx_documents_search ON documents
        USING GIN (to_tsvector('english', title || ' ' || body));
";
