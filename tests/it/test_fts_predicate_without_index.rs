//! Red test: `to_tsvector(...) @@ to_tsquery(...)` predicates must
//! NOT silently emit a SQLite SELECT that references an FTS5 virtual
//! table the schema never declared. Today pg2sqlite happily rewrites
//! the predicate into `... IN (SELECT rowid FROM <name>_fts WHERE
//! <name>_fts MATCH '...')` even when no `CREATE INDEX ... USING
//! GIN (to_tsvector(...))` exists for the column, producing SQL that
//! runtime-errors with `no such table: <name>_fts`.
//!
//! The expected behaviour is one of:
//!
//! - error at translate time (preferred): "no FTS5 index over
//!   `<table>.<column>`; declare `CREATE INDEX ... USING GIN
//!   (to_tsvector(...))` to enable the rewrite."
//! - leave the predicate untranslated, so SQLite errors on the unknown
//!   `to_tsvector` / `to_tsquery` calls, which still surfaces the gap clearly.
//!
//! Either outcome would help the user; the current silent rewrite
//! against a missing table does not. This test passes when the
//! translator rejects the predicate AT TRANSLATE TIME, and fails when
//! it silently emits a rewrite (the current behaviour) or when the
//! emitted SQL applies cleanly against an FTS5 vtable that has not
//! been declared.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::catalogs::BothCatalogs;

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_sqlitegis_enabled()
        .with_uuid_representation(UuidRepresentation::Blob)
}

#[test]
fn fts_predicate_against_wrong_column_errors() {
    // GIN over `body` only. A query that matches `title` instead must error
    // with a message naming the actual column being matched, not silently
    // succeed against a non-existent vtable.
    let schema = "\
CREATE TABLE docs (
    id INTEGER PRIMARY KEY,
    title TEXT,
    body TEXT
);
CREATE INDEX docs_body_fts ON docs USING GIN (to_tsvector('english', body));
SELECT id FROM docs WHERE to_tsvector('english', title) @@ to_tsquery('test');
";
    let err =
        BothCatalogs::default().sql(schema).expect("parse").translate(&opts()).expect_err(
            "FTS rewrite against a column with no GIN index must error at translate time",
        );
    let msg = err.to_string();
    assert!(
        msg.contains("title") && msg.contains("not declared"),
        "expected error to name `title`, got: {msg}"
    );
}

#[test]
fn a_search_naming_a_column_no_index_holds_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, body TEXT);
             CREATE INDEX docs_title ON docs USING GIN (to_tsvector('english', title));
             SELECT id FROM docs
             WHERE to_tsvector('english', title || ' ' || body) @@ to_tsquery('test');",
        )
        .expect("parse")
        .translate(&opts())
        .expect_err("the index holds no word of `body`")
        .to_string();
    assert!(error.contains("`body`") && error.contains("not declared"), "{error}");
}

#[test]
fn a_search_for_the_text_of_a_column_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, body TEXT);
             CREATE INDEX docs_body ON docs USING GIN (to_tsvector('english', body));
             SELECT id FROM docs WHERE to_tsvector('english', body) @@ to_tsquery(title);",
        )
        .expect("parse")
        .translate(&opts())
        .expect_err("the search is unknown when translating")
        .to_string();
    assert!(error.contains("Only string literal arguments are supported"), "{error}");
}

#[test]
fn qualified_fts_predicate_resolves_the_indexed_relation() {
    let schema = "
CREATE TABLE a (id INTEGER PRIMARY KEY, title TEXT);
CREATE TABLE b (id INTEGER PRIMARY KEY, title TEXT);
CREATE INDEX b_title_fts ON b USING GIN (to_tsvector('english', title));
INSERT INTO a (id, title) VALUES (1, 'other');
INSERT INTO b (id, title) VALUES (1, 'needle');
SELECT b.id FROM a CROSS JOIN b
WHERE to_tsvector('english', b.title) @@ to_tsquery('needle');
";
    let statements = BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate(&opts())
        .expect("the qualified document names the indexed relation")
        .into_vec();
    let joined =
        statements.iter().map(|statement| statement.to_string()).collect::<Vec<_>>().join("\n");
    assert!(
        joined.contains("b_title_fts_fts MATCH 'needle'") && !joined.contains("a_fts"),
        "the rewrite should use the relation named by the document, got:\n{joined}"
    );
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in statements {
        connection
            .batch_execute(&statement.to_string())
            .unwrap_or_else(|error| panic!("SQLite rejected emitted SQL: {error}\n{statement}"));
    }
}

#[test]
fn a_search_over_columns_of_two_indexes_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, body TEXT);
             CREATE INDEX docs_title ON docs USING GIN (to_tsvector('english', title));
             CREATE INDEX docs_body ON docs USING GIN (to_tsvector('english', body));
             SELECT id FROM docs
             WHERE to_tsvector('english', title || ' ' || body) @@ to_tsquery('test');",
        )
        .expect("parse")
        .translate(&opts())
        .expect_err("no index holds the words of both columns")
        .to_string();
    assert!(error.contains("`title, body`") && error.contains("not declared"), "{error}");
}

/// A search reads the narrowest index created by then, so one written between
/// two indexes runs.
#[test]
fn a_search_reads_an_index_created_before_it() {
    let search = "SELECT id FROM docs WHERE to_tsvector('english', title) @@ to_tsquery('test');";
    let statements = BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, body TEXT);
             CREATE INDEX docs_whole ON docs
                 USING GIN (to_tsvector('english', title || ' ' || body));
             {search}
             CREATE INDEX docs_title ON docs USING GIN (to_tsvector('english', title));
             {search}"
        ))
        .expect("parse")
        .translate_to_sql(&opts())
        .expect("translate")
        .into_vec();
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(statement)
            .unwrap_or_else(|error| panic!("SQLite rejected emitted SQL: {error}\n{statement}"));
    }
    let searches: Vec<&String> =
        statements.iter().filter(|statement| statement.contains(" MATCH ")).collect();
    let [first, second] = searches.as_slice() else { panic!("two searches: {searches:?}") };
    assert!(first.contains("docs_whole_fts") && second.contains("docs_title_fts"), "{searches:?}");
}

#[test]
fn an_index_choosing_its_language_by_row_is_refused() {
    let error = BothCatalogs::default()
        .sql(
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT);
             CREATE INDEX docs_body ON docs USING GIN (to_tsvector(
                 CASE WHEN id > 9 THEN 'english'::regconfig ELSE 'simple'::regconfig END, body));",
        )
        .expect("parse")
        .translate(&opts())
        .expect_err("FTS5 splits every row by one language")
        .to_string();
    assert!(error.contains("GIN index on expression 'to_tsvector(CASE"), "{error}");
}
