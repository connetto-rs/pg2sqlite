//! Tests for reverse DELETE, UPDATE, and INSERT paths.
//!
//! Covers uncovered code in:
//! - `src/impls/reverse_translator_impls/delete.rs` (RETURNING, FROM clause,
//!   Derived table)
//! - `src/impls/reverse_translator_impls/update.rs` (RETURNING, complex SET,
//!   joins, Derived)
//! - `src/impls/reverse_translator_impls/insert.rs` (OR ROLLBACK/ABORT/FAIL, ON
//!   CONFLICT DO UPDATE + WHERE, RETURNING)

use helpers::reverse_sql_err as reverse_err;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

fn reverse(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options).unwrap();
    assert!(!stmts.is_empty(), "Expected at least one statement");
    let pg = stmts[0].to_string();
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &pg)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{pg}"));
    pg
}

const SCHEMA: &str = "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);";
const TWO_TABLES: &str = "
    CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
    CREATE TABLE posts (id INT PRIMARY KEY, user_id INT, title TEXT);
";

const JSON_SCHEMA: &str = "CREATE TABLE docs (id INT PRIMARY KEY, payload JSONB);";

#[test]
fn reverse_update_json_type_one_arg_is_refused() {
    // json_type(x) is refused; the WHERE clause cannot be translated.
    let err =
        reverse_err(JSON_SCHEMA, "UPDATE docs SET id = id WHERE json_type(payload) = 'object';");
    assert!(err.contains("number"), "refusal must name 'number': {err}");
}

#[test]
fn reverse_insert_or_ignore() {
    let pg =
        reverse(SCHEMA, "INSERT OR IGNORE INTO users (id, name, age) VALUES (1, 'Alice', 30);");
    assert!(pg.contains("ON CONFLICT"), "Expected ON CONFLICT: {pg}");
    assert!(pg.contains("DO NOTHING"), "Expected DO NOTHING: {pg}");
}

#[test]
fn reverse_insert_or_replace() {
    let pg =
        reverse(SCHEMA, "INSERT OR REPLACE INTO users (id, name, age) VALUES (1, 'Alice', 30);");
    assert!(pg.contains("ON CONFLICT"), "Expected ON CONFLICT: {pg}");
    assert!(pg.contains("DO UPDATE SET"), "Expected DO UPDATE SET: {pg}");
}

#[test]
fn reverse_insert_or_rollback() {
    // INSERT OR ROLLBACK has no direct PG equivalent, should pass through
    // without ON CONFLICT
    let pg =
        reverse(SCHEMA, "INSERT OR ROLLBACK INTO users (id, name, age) VALUES (1, 'Alice', 30);");
    assert!(pg.contains("INSERT"), "Expected INSERT: {pg}");
}

#[test]
fn reverse_insert_or_replace_missing_pk_error() {
    let err = reverse_err(SCHEMA, "INSERT OR REPLACE INTO users (name, age) VALUES ('Alice', 30);");
    assert!(
        err.contains("primary key") || err.contains("Primary"),
        "Expected missing PK error: {err}"
    );
}

#[test]
fn reverse_insert_from_select() {
    let pg =
        reverse(TWO_TABLES, "INSERT INTO users (id, name, age) SELECT id, title, 0 FROM posts;");
    assert!(pg.contains("INSERT INTO"), "Expected INSERT INTO: {pg}");
    assert!(pg.contains("SELECT"), "Expected SELECT: {pg}");
}

#[test]
fn reverse_insert_on_conflict_target_predicate_keeps_its_predicate() {
    // The WHERE after the conflict target columns names a partial index as
    // the arbiter and travels with the target.
    let pg = reverse(
        SCHEMA,
        "INSERT INTO users (id, name, age) VALUES (1, 'Alice', 30) ON CONFLICT (id) WHERE age > 18 DO UPDATE SET name = excluded.name;",
    );
    assert!(pg.contains("ON CONFLICT"), "Expected ON CONFLICT: {pg}");
    assert!(pg.contains("WHERE"), "Expected the target's WHERE: {pg}");
    assert!(pg.contains("DO UPDATE SET"), "Expected DO UPDATE SET: {pg}");
}

#[test]
fn reverse_delete_with_derived_subquery() {
    let pg = reverse(
        TWO_TABLES,
        "DELETE FROM users WHERE id IN (SELECT sub.user_id FROM (SELECT user_id FROM posts WHERE title = 'test') AS sub);",
    );
    assert!(pg.contains("DELETE"), "Expected DELETE: {pg}");
    assert!(pg.contains("IN"), "Expected IN: {pg}");
}

#[test]
fn reverse_update_with_subquery_in_where() {
    let pg = reverse(
        TWO_TABLES,
        "UPDATE users SET name = 'active' WHERE id IN (SELECT user_id FROM posts);",
    );
    assert!(pg.contains("UPDATE"), "Expected UPDATE: {pg}");
    assert!(pg.contains("IN (SELECT"), "Expected IN subquery: {pg}");
}

#[test]
fn reverse_update_with_join() {
    let pg = reverse(
        TWO_TABLES,
        "UPDATE users SET name = posts.title FROM posts WHERE users.id = posts.user_id;",
    );
    assert!(pg.contains("UPDATE"), "Expected UPDATE: {pg}");
}

#[test]
fn reverse_insert_from_select_with_join() {
    let pg = reverse(
        TWO_TABLES,
        "INSERT INTO users (id, name, age) SELECT p.id, p.title, 0 FROM posts p;",
    );
    assert!(pg.contains("INSERT"), "Expected INSERT: {pg}");
    assert!(pg.contains("SELECT"), "Expected SELECT: {pg}");
}

#[test]
fn reverse_delete_with_returning() {
    let pg = reverse(SCHEMA, "DELETE FROM users WHERE id = 1 RETURNING *;");
    assert!(pg.contains("DELETE"), "Expected DELETE: {pg}");
    assert!(pg.contains("RETURNING"), "Expected RETURNING: {pg}");
}

#[test]
fn reverse_delete_with_returning_column() {
    let pg = reverse(SCHEMA, "DELETE FROM users WHERE id = 1 RETURNING id, name;");
    assert!(pg.contains("RETURNING"), "Expected RETURNING: {pg}");
}

#[test]
fn reverse_delete_with_returning_alias() {
    let pg = reverse(SCHEMA, "DELETE FROM users WHERE id = 1 RETURNING id AS deleted_id;");
    assert!(pg.contains("RETURNING"), "Expected RETURNING: {pg}");
    assert!(pg.contains("deleted_id"), "Expected alias: {pg}");
}

/// PostgreSQL DELETE has no ORDER BY or LIMIT clause, so the reverse
/// direction refuses instead of emitting SQL the server rejects.
#[test]
fn reverse_delete_order_by_and_limit_is_refused() {
    let err = reverse_err(
        SCHEMA,
        "DELETE FROM users WHERE id > 0 ORDER BY datetime('now') LIMIT datetime('now');",
    );
    assert!(err.contains("DELETE"), "refusal must name the statement: {err}");
    assert!(
        err.contains("LIMIT") || err.contains("ORDER BY"),
        "refusal must name the clause PostgreSQL lacks: {err}"
    );
}

#[test]
fn reverse_delete_with_join_in_where() {
    let pg = reverse(
        TWO_TABLES,
        "DELETE FROM users WHERE EXISTS (SELECT 1 FROM posts WHERE posts.user_id = users.id);",
    );
    assert!(pg.contains("DELETE"), "Expected DELETE: {pg}");
    assert!(pg.contains("EXISTS"), "Expected EXISTS: {pg}");
}

#[test]
fn reverse_insert_multiple_rows() {
    let pg = reverse(
        SCHEMA,
        "INSERT INTO users (id, name, age) VALUES (1, 'Alice', 30), (2, 'Bob', 25);",
    );
    assert!(pg.contains("INSERT"), "Expected INSERT: {pg}");
    assert!(pg.contains("Alice"), "Expected Alice: {pg}");
    assert!(pg.contains("Bob"), "Expected Bob: {pg}");
}

#[test]
fn reverse_update_from_with_join() {
    let pg = reverse(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
         CREATE TABLE posts (id INT PRIMARY KEY, user_id INT, title TEXT);
         CREATE TABLE tags (id INT PRIMARY KEY, post_id INT, tag TEXT);",
        "UPDATE users SET name = posts.title FROM posts JOIN tags ON posts.id = tags.post_id WHERE users.id = posts.user_id;",
    );
    assert!(pg.contains("UPDATE"), "Expected UPDATE: {pg}");
    assert!(pg.contains("FROM"), "Expected FROM: {pg}");
}

#[test]
fn reverse_update_returning_expression() {
    let pg = reverse(
        SCHEMA,
        "UPDATE users SET age = age + 1 WHERE id = 1 RETURNING id, name, age AS new_age;",
    );
    assert!(pg.contains("RETURNING"), "Expected RETURNING: {pg}");
    assert!(pg.contains("new_age"), "Expected alias: {pg}");
}

#[test]
fn reverse_insert_or_replace_pk_only_table_falls_back_to_do_nothing() {
    // A table with only a primary key column has no non-PK columns, so there is
    // nothing to UPDATE.  The upsert must degrade to DO NOTHING rather than
    // emitting an empty (invalid) DO UPDATE SET clause.
    let schema = "CREATE TABLE tags (id INT PRIMARY KEY);";
    let pg = reverse(schema, "INSERT OR REPLACE INTO tags (id) VALUES (1);");
    assert!(pg.contains("ON CONFLICT"), "Expected ON CONFLICT: {pg}");
    assert!(pg.contains("DO NOTHING"), "PK-only upsert must fall back to DO NOTHING: {pg}");
    assert!(!pg.contains("DO UPDATE SET"), "Empty DO UPDATE SET must not be emitted: {pg}");
}

// ─── Finding 2: ON CONFLICT DO UPDATE bare column refs are ambiguous in PG ───
//

#[test]
fn reverse_on_conflict_do_update_bare_ref_qualified_with_table() {
    let schema = "CREATE TABLE tv (id INT PRIMARY KEY, v TEXT);";
    let pg = reverse(
        schema,
        "INSERT INTO tv (id, v) VALUES (1, 'a') ON CONFLICT (id) DO UPDATE SET v = v || '!'",
    );
    assert!(pg.contains("tv.v"), "expected tv.v in DO UPDATE: {pg}");
}

#[test]
fn reverse_on_conflict_do_update_excluded_ref_unchanged() {
    // `excluded.v` is already qualified and must pass through unchanged.
    let schema = "CREATE TABLE tv3 (id INT PRIMARY KEY, v TEXT);";
    let pg = reverse(
        schema,
        "INSERT INTO tv3 (id, v) VALUES (1, 'a') ON CONFLICT (id) DO UPDATE SET v = excluded.v",
    );
    assert!(pg.contains("excluded.v"), "excluded.v must be preserved: {pg}");
}

// ─── Finding 3: INSERT DEFAULT VALUES → refused when NOT NULL col has no
// default
//
// Measured on PostgreSQL 17.3:
//   CREATE TABLE td (id INT PRIMARY KEY NOT NULL, v TEXT);
//   INSERT INTO td DEFAULT VALUES;
//   → ERROR: null value in column "id" of relation "td" violates not-null
// constraint

#[test]
fn reverse_default_row_requires_defaults_for_required_columns() {
    for (schema, statement, refused) in [
        (
            "CREATE TABLE td (id INT PRIMARY KEY NOT NULL, v TEXT);",
            "INSERT INTO td DEFAULT VALUES",
            true,
        ),
        (
            "CREATE TABLE tddef (id INT PRIMARY KEY DEFAULT 1, v TEXT);",
            "INSERT INTO tddef DEFAULT VALUES",
            false,
        ),
    ] {
        if refused {
            let error = reverse_err(schema, statement);
            assert!(
                error.to_lowercase().contains("default values") || error.contains("DEFAULT VALUES"),
                "{statement} {error}"
            );
            assert!(error.contains("id") || error.contains("NOT NULL"), "{statement} {error}");
        } else {
            let output = reverse(schema, statement);
            assert!(output.contains("DEFAULT VALUES"), "{statement} {output}");
        }
    }
}
