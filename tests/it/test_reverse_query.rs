//! Tests for reverse query translation in
//! `src/impls/reverse_translator_impls/query.rs`.
//!
//! Covers: ORDER BY, SetOperation (UNION/INTERSECT), Values, HAVING, GROUP BY,
//! Derived table factor, NestedJoin, ExprWithAlias, JoinConstraint::Using,
//! and various join types.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

fn reverse(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = Pg2Sqlite::default().sql(pg_ddl).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default();
    let stmts = translator.reverse_sql(sqlite_sql, &schema, &options).unwrap();
    assert_ne!(stmts.len(), 0, "expected at least one reversed statement");
    let pg = stmts[0].to_string();
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &pg)
        .unwrap_or_else(|e| panic!("reverse output must parse as PostgreSQL: {e}\n{pg}"));
    pg
}

/// Assert that reversing `input` over `pg_ddl` yields PostgreSQL containing
/// one of `alternatives`, naming the case `name` on failure.
fn assert_reverse_contains(name: &str, pg_ddl: &str, input: &str, alternatives: &[&str]) {
    std::panic::catch_unwind(|| {
        let output = reverse(pg_ddl, input);
        assert!(alternatives.iter().any(|expected| output.contains(expected)), "{name} {output}");
    })
    .unwrap_or_else(|_| panic!("{name}"));
}

const SCHEMA: &str = "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);";
const TWO_TABLES: &str = "
    CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
    CREATE TABLE posts (id INT PRIMARY KEY, user_id INT, title TEXT);
";

#[test]
fn reverse_order_by_desc() {
    let pg = reverse(SCHEMA, "SELECT * FROM users ORDER BY age DESC;");
    assert!(pg.contains("ORDER BY"), "Expected ORDER BY: {pg}");
    assert!(pg.contains("DESC"), "Expected DESC: {pg}");
}

#[test]
fn reverse_set_operators_preserve_duplicate_handling() {
    for (name, input, alternatives) in &[
        ("reverse_union", "SELECT id FROM users UNION SELECT id FROM users;", &["UNION"][..]),
        (
            "reverse_union_all",
            "SELECT id FROM users UNION ALL SELECT id FROM users;",
            &["UNION ALL"][..],
        ),
        (
            "reverse_intersect",
            "SELECT id FROM users INTERSECT SELECT id FROM users;",
            &["INTERSECT"][..],
        ),
        ("reverse_except", "SELECT id FROM users EXCEPT SELECT id FROM users;", &["EXCEPT"][..]),
    ] {
        assert_reverse_contains(name, SCHEMA, input, alternatives);
    }
}

#[test]
fn reverse_having() {
    let pg = reverse(SCHEMA, "SELECT age, COUNT(*) FROM users GROUP BY age HAVING COUNT(*) > 1;");
    assert!(pg.contains("HAVING"), "Expected HAVING: {pg}");
}

#[test]
fn reverse_group_by() {
    let pg = reverse(SCHEMA, "SELECT age, COUNT(*) FROM users GROUP BY age;");
    assert!(pg.contains("GROUP BY"), "Expected GROUP BY: {pg}");
}

#[test]
fn reverse_join_operators_are_preserved() {
    for (name, input, alternatives) in &[
        (
            "reverse_inner_join",
            "SELECT u.name, p.title FROM users u INNER JOIN posts p ON u.id = p.user_id;",
            &["JOIN"][..],
        ),
        (
            "reverse_left_join",
            "SELECT u.name, p.title FROM users u LEFT JOIN posts p ON u.id = p.user_id;",
            &["LEFT"][..],
        ),
        ("reverse_cross_join", "SELECT * FROM users CROSS JOIN posts;", &["CROSS JOIN"][..]),
        (
            "reverse_right_join",
            "SELECT u.name, p.title FROM users u RIGHT JOIN posts p ON u.id = p.user_id;",
            &["RIGHT"][..],
        ),
        (
            "reverse_full_outer_join",
            "SELECT u.name, p.title FROM users u FULL OUTER JOIN posts p ON u.id = p.user_id;",
            &["FULL OUTER", "FULL JOIN"][..],
        ),
        ("reverse_natural_join", "SELECT * FROM users NATURAL JOIN posts;", &["NATURAL"][..]),
    ] {
        assert_reverse_contains(name, TWO_TABLES, input, alternatives);
    }
}

#[test]
fn reverse_join_using() {
    let pg = reverse(
        "CREATE TABLE t1 (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE t2 (id INT PRIMARY KEY, value TEXT);",
        "SELECT * FROM t1 JOIN t2 USING (id);",
    );
    assert!(pg.contains("USING"), "Expected USING: {pg}");
}

#[test]
fn reverse_limit_offset() {
    let pg = reverse(SCHEMA, "SELECT * FROM users LIMIT 10 OFFSET 5;");
    assert!(pg.contains("LIMIT"), "Expected LIMIT: {pg}");
    assert!(pg.contains("OFFSET"), "Expected OFFSET: {pg}");
}

#[test]
fn reverse_distinct() {
    let pg = reverse(SCHEMA, "SELECT DISTINCT name FROM users;");
    assert!(pg.contains("DISTINCT"), "Expected DISTINCT: {pg}");
}

#[test]
fn reverse_insert_values() {
    let pg = reverse(
        SCHEMA,
        "INSERT INTO users (id, name, age) VALUES (1, 'Alice', 30), (2, 'Bob', 25);",
    );
    assert!(pg.contains("VALUES"), "Expected VALUES: {pg}");
    assert!(pg.contains("Alice"), "Expected Alice: {pg}");
    assert!(pg.contains("Bob"), "Expected Bob: {pg}");
}

#[test]
fn reverse_subquery_in_select() {
    let pg = reverse(
        TWO_TABLES,
        "SELECT name, (SELECT COUNT(*) FROM posts WHERE posts.user_id = users.id) AS post_count FROM users;",
    );
    assert!(pg.contains("SELECT"), "Expected SELECT: {pg}");
    assert!(pg.contains("COUNT"), "Expected COUNT: {pg}");
}

#[test]
fn reverse_multiple_aliases() {
    let pg = reverse(SCHEMA, "SELECT name AS user_name, age AS user_age FROM users;");
    assert!(pg.contains("user_name"), "Expected alias user_name: {pg}");
    assert!(pg.contains("user_age"), "Expected alias user_age: {pg}");
}

#[test]
fn reverse_subquery_from_with_filter() {
    let pg = reverse(
        SCHEMA,
        "SELECT * FROM (SELECT id, name FROM users WHERE age > 18) AS adults WHERE adults.name LIKE 'A%';",
    );
    assert!(pg.contains("adults"), "Expected alias: {pg}");
    assert!(pg.contains("LIKE"), "Expected LIKE: {pg}");
}

#[test]
fn reverse_named_window_spec_and_reference() {
    let pg = reverse(
        TWO_TABLES,
        "SELECT SUM(u.id) OVER w2
         FROM users u
         WINDOW w1 AS (PARTITION BY u.id ORDER BY u.id),
                w2 AS (w1);",
    );
    assert!(pg.contains("WINDOW"), "Expected WINDOW clause: {pg}");
    assert!(pg.contains("w1") && pg.contains("w2"), "Expected named windows: {pg}");
}

// ─── Finding 4: LIMIT -1 dropped in reverse direction ────────────────────────
//
// Measured on PostgreSQL 17.3:
//   SELECT * FROM t LIMIT -1;          → ERROR: LIMIT must not be negative
//   SELECT * FROM t LIMIT -1 OFFSET 0; → ERROR: LIMIT must not be negative
// SQLite treats LIMIT -1 as "no limit" (returns all rows).

#[test]
fn reverse_limit_minus_one_with_offset_drops_limit_keeps_offset() {
    let pg = reverse(SCHEMA, "SELECT * FROM users LIMIT -1 OFFSET 5");
    assert!(!pg.to_uppercase().contains("LIMIT"), "LIMIT must be dropped: {pg}");
    assert!(pg.contains("OFFSET") || pg.contains("offset"), "OFFSET must be preserved: {pg}");
}
