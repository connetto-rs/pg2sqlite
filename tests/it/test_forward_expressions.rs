//! Tests for forward expression translation covering FTS and other paths
//! in `src/impls/translator_impls/expr.rs`.

use pg2sqlite::prelude::Pg2SqliteOptions;
use translate_helpers::translate_default as translate;

use crate::{helpers, helpers::translate as translate_helpers};

#[test]
fn view_with_cast() {
    let sql = "
        CREATE TABLE events (id INT PRIMARY KEY, count_text TEXT);
        CREATE VIEW event_counts AS
        SELECT id, CAST(count_text AS INT) AS count_num FROM events;
    ";
    let output = translate(sql);
    assert!(output.contains("CAST"), "Expected CAST: {output}");
    apply_translated_pg(sql);
}

#[test]
fn view_with_exists_subquery() {
    let sql = "
        CREATE TABLE orders (id INT PRIMARY KEY, user_id INT);
        CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
        CREATE VIEW users_with_orders AS
        SELECT * FROM users WHERE EXISTS (SELECT 1 FROM orders WHERE orders.user_id = users.id);
    ";
    let output = translate(sql);
    assert!(output.contains("EXISTS"), "Expected EXISTS: {output}");
    apply_translated_pg(sql);
}

/// Translates `pg` with default options and executes every emitted statement
/// against an in-memory SQLite connection.
fn apply_translated_pg(pg: &str) {
    helpers::execute_all(
        pg,
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    );
}
