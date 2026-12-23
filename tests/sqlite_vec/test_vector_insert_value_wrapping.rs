//! Vector writes convert text inputs to native storage.

use diesel::connection::SimpleConnection;
use translate_helpers::translate_default as translate;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, translate as translate_helpers},
};
fn find_insert(out: &str) -> String {
    out.lines()
        .filter(|l| l.trim_start().to_ascii_uppercase().starts_with("INSERT INTO ITEMS"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_update(out: &str) -> String {
    out.lines()
        .filter(|l| l.trim_start().to_ascii_uppercase().starts_with("UPDATE ITEMS"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn insert_multi_row_values_wraps_each_vector_literal() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (id INTEGER PRIMARY KEY, embedding vector(3));
        INSERT INTO items (id, embedding) VALUES
            (1, '[0.1, 0.2, 0.3]'),
            (2, '[0.4, 0.5, 0.6]'),
            (3, '[0.7, 0.8, 0.9]');
    ";
    let out = translate(sql);
    let insert = find_insert(&out);
    assert!(insert.contains("vec_f32('[0.1, 0.2, 0.3]')"), "row 1 must wrap; got: {insert}");
    assert!(insert.contains("vec_f32('[0.4, 0.5, 0.6]')"), "row 2 must wrap; got: {insert}");
    assert!(insert.contains("vec_f32('[0.7, 0.8, 0.9]')"), "row 3 must wrap; got: {insert}");
    apply_vector_sql(sql);
}

/// `DEFAULT` is replaced by the column's default before the wrapper runs, and
/// `embedding` declares none and is nullable, so the row carries an unwrapped
/// `NULL`. Inverted from `insert_default_at_vector_position_left_alone`, which
/// pinned `DEFAULT` surviving into the output, where SQLite rejects it with
/// `near "DEFAULT": syntax error`.
#[test]
fn insert_default_at_vector_position_becomes_an_unwrapped_null() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (id INTEGER PRIMARY KEY, embedding vector(3));
        INSERT INTO items (id, embedding) VALUES (1, DEFAULT);
    ";
    let out = translate(sql);
    let insert = find_insert(&out);
    assert!(!insert.contains("vec_f32("), "a substituted NULL must not be wrapped, got: {insert}");
    assert!(
        !insert.to_uppercase().contains("DEFAULT"),
        "DEFAULT cannot reach SQLite, got: {insert}"
    );
    assert!(insert.contains("NULL"), "the column default is NULL, got: {insert}");
    apply_vector_sql(sql);
}

#[test]
fn insert_explicit_vector_cast_not_double_wrapped() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (id INTEGER PRIMARY KEY, embedding vector(3));
        INSERT INTO items (id, embedding) VALUES (1, '[0.1, 0.2, 0.3]'::vector);
    ";
    let out = translate(sql);
    let insert = find_insert(&out);
    let count = insert.matches("vec_f32(").count();
    assert_eq!(
        count, 1,
        "::vector cast already produces one vec_f32; the INSERT wrap must not add a second; got: {insert}"
    );
    apply_vector_sql(sql);
}

#[test]
fn insert_non_vector_text_column_not_wrapped() {
    let sql = "
        CREATE TABLE items (id INTEGER PRIMARY KEY, message TEXT);
        INSERT INTO items (id, message) VALUES (1, '[not-a-vector]');
    ";
    let out = translate(sql);
    let insert = find_insert(&out);
    assert!(
        !insert.contains("vec_f32"),
        "non-vector TEXT column must not be wrapped; got: {insert}"
    );
    assert!(insert.contains("'[not-a-vector]'"), "literal must survive; got: {insert}");
    apply_vector_sql(sql);
}

#[test]
fn insert_from_select_not_modified() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (id INTEGER PRIMARY KEY, embedding vector(3));
        CREATE TABLE other (id INTEGER PRIMARY KEY, embedding vector(3));
        INSERT INTO items (id, embedding) SELECT id, embedding FROM other;
    ";
    let out = translate(sql);
    let insert = find_insert(&out);
    assert!(!insert.contains("vec_f32"), "INSERT...SELECT must not be modified; got: {insert}");
    apply_vector_sql(sql);
}

/// The tuple spelling of the same assignment skipped the wrap even on the
/// plain UPDATE path, since the wrap resolved one column name and a tuple has
/// several.
#[test]
fn tuple_update_on_vector_column_wraps_text_literal_with_vec_f32() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (id INTEGER PRIMARY KEY, n INTEGER, embedding vector(2));
        UPDATE items SET (n, embedding) = (7, '[5,6]') WHERE id = 1;
    ";
    let out = translate(sql);
    let update = find_update(&out);
    assert!(
        update.contains("vec_f32('[5,6]')"),
        "expected vec_f32 wrap inside the tuple assignment; got: {update}"
    );
    apply_vector_sql(sql);
}

/// Translates `pg` and executes every emitted statement against an in-memory
/// SQLite connection with the sqlite-vec extension loaded.
fn apply_vector_sql(pg: &str) {
    use pg2sqlite::prelude::Pg2SqliteOptions;
    let stmts = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut conn = helpers::vec_connection();
    for s in &stmts {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("translated statement must execute: {e}\n{s}"));
    }
}

fn apply_vector_sql_parserdb(pg: &str) {
    use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
    let stmts = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut conn = helpers::vec_connection();
    for s in &stmts {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("translated statement must execute: {e}\n{s}"));
    }
}

#[test]
fn query_produced_vectors_convert_set_arms_and_scalar_subqueries() {
    for (name, statement, expected_count) in [
        (
            "set arms",
            "INSERT INTO items (id, embedding)
            SELECT 1, '[0.1, 0.2, 0.3]' UNION ALL SELECT 2, '[0.4, 0.5, 0.6]';",
            Some(2),
        ),
        (
            "scalar subquery",
            "UPDATE items SET embedding = (SELECT '[0.1, 0.2, 0.3]') WHERE id = 1;",
            None,
        ),
    ] {
        let sql = format!(
            "CREATE EXTENSION vector;
            CREATE TABLE items (id INTEGER PRIMARY KEY, embedding vector(3)); {statement}"
        );
        std::panic::catch_unwind(|| {
            let output = translate_helpers::translate_default_parserdb(&sql);
            if let Some(expected_count) = expected_count {
                let insert = find_insert(&output);
                assert_eq!(insert.matches("vec_f32(").count(), expected_count, "{name} {insert}");
            } else {
                let update = find_update(&output);
                assert!(update.contains("vec_f32("), "{name} {update}");
            }
            apply_vector_sql_parserdb(&sql);
        })
        .expect(name);
    }
}
