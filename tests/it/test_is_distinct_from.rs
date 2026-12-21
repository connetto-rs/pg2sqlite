//! TDD tests for IS DISTINCT FROM / IS NOT DISTINCT FROM translation (Section
//! 2), plus IS UNKNOWN / IS NOT UNKNOWN semantic tests.

#![allow(missing_docs)]

use diesel::RunQueryDsl;

use crate::helpers;

mod expr_overlay_schema {
    diesel::table! {
        pair_values (id) {
            id -> Integer,
            a -> Nullable<Integer>,
            b -> Nullable<Integer>,
        }
    }

    diesel::table! {
        numeric_values (id) {
            id -> Integer,
            value -> Nullable<Integer>,
        }
    }
}

use expr_overlay_schema::{numeric_values, pair_values};

#[derive(Debug, Clone, diesel::Insertable)]
#[diesel(table_name = pair_values)]
struct PairValue {
    id: i32,
    a: Option<i32>,
    b: Option<i32>,
}

#[derive(Debug, Clone, diesel::Insertable)]
#[diesel(table_name = numeric_values)]
struct NumericValue {
    id: i32,
    value: Option<i32>,
}

#[derive(Debug, diesel::QueryableByName)]
struct IdRow {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
}

#[test]
fn test_is_distinct_from_semantic_integer() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE pair_values (
            id INTEGER PRIMARY KEY,
            a INTEGER,
            b INTEGER
        );
        SELECT id FROM pair_values WHERE a IS DISTINCT FROM b ORDER BY id;
    ";

    let (translated, query) = helpers::translate::translate_default_statements_and_first_query(sql);
    assert!(
        query.to_uppercase().contains("IS DISTINCT FROM"),
        "the operator is handed to SQLite unchanged, got: {query}"
    );

    let mut conn = helpers::apply_ddl(&translated);

    diesel::insert_into(pair_values::table)
        .values(&[
            PairValue { id: 1, a: Some(1), b: Some(1) },
            PairValue { id: 2, a: Some(1), b: Some(2) },
            PairValue { id: 3, a: None, b: None },
            PairValue { id: 4, a: None, b: Some(1) },
            PairValue { id: 5, a: Some(1), b: None },
        ])
        .execute(&mut conn)?;

    let rows: Vec<IdRow> = diesel::sql_query(query).load(&mut conn)?;
    let ids: Vec<i32> = rows.into_iter().map(|row| row.id).collect();
    assert_eq!(ids, vec![2, 4, 5]);

    Ok(())
}

#[test]
fn test_is_not_distinct_from_semantic_integer() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE pair_values (
            id INTEGER PRIMARY KEY,
            a INTEGER,
            b INTEGER
        );
        SELECT id FROM pair_values WHERE a IS NOT DISTINCT FROM b ORDER BY id;
    ";

    let (translated, query) = helpers::translate::translate_default_statements_and_first_query(sql);
    assert!(
        query.to_uppercase().contains("IS NOT DISTINCT FROM"),
        "the operator is handed to SQLite unchanged, got: {query}"
    );

    let mut conn = helpers::apply_ddl(&translated);

    diesel::insert_into(pair_values::table)
        .values(&[
            PairValue { id: 1, a: Some(1), b: Some(1) },
            PairValue { id: 2, a: Some(1), b: Some(2) },
            PairValue { id: 3, a: None, b: None },
            PairValue { id: 4, a: None, b: Some(1) },
            PairValue { id: 5, a: Some(1), b: None },
        ])
        .execute(&mut conn)?;

    let rows: Vec<IdRow> = diesel::sql_query(query).load(&mut conn)?;
    let ids: Vec<i32> = rows.into_iter().map(|row| row.id).collect();
    assert_eq!(ids, vec![1, 3]);

    Ok(())
}

#[test]
fn test_is_unknown_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE numeric_values (
            id INTEGER PRIMARY KEY,
            value INTEGER
        );
        SELECT id FROM numeric_values WHERE (value > 0) IS UNKNOWN ORDER BY id;
    ";

    let (translated, query) = helpers::translate::translate_default_statements_and_first_query(sql);
    assert!(!query.to_uppercase().contains("UNKNOWN"), "UNKNOWN should be rewritten, got: {query}");
    assert!(query.to_uppercase().contains("IS NULL"), "Expected IS NULL rewrite, got: {query}");

    let mut conn = helpers::apply_ddl(&translated);

    diesel::insert_into(numeric_values::table)
        .values(&[
            NumericValue { id: 1, value: Some(10) },
            NumericValue { id: 2, value: Some(-1) },
            NumericValue { id: 3, value: None },
        ])
        .execute(&mut conn)?;

    let rows: Vec<IdRow> = diesel::sql_query(query).load(&mut conn)?;
    let ids: Vec<i32> = rows.into_iter().map(|row| row.id).collect();
    assert_eq!(ids, vec![3]);

    Ok(())
}

#[test]
fn test_is_not_unknown_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE numeric_values (
            id INTEGER PRIMARY KEY,
            value INTEGER
        );
        SELECT id FROM numeric_values WHERE (value > 0) IS NOT UNKNOWN ORDER BY id;
    ";

    let (translated, query) = helpers::translate::translate_default_statements_and_first_query(sql);
    assert!(!query.to_uppercase().contains("UNKNOWN"), "UNKNOWN should be rewritten, got: {query}");
    assert!(
        query.to_uppercase().contains("IS NOT NULL"),
        "Expected IS NOT NULL rewrite, got: {query}"
    );

    let mut conn = helpers::apply_ddl(&translated);

    diesel::insert_into(numeric_values::table)
        .values(&[
            NumericValue { id: 1, value: Some(10) },
            NumericValue { id: 2, value: Some(-1) },
            NumericValue { id: 3, value: None },
        ])
        .execute(&mut conn)?;

    let rows: Vec<IdRow> = diesel::sql_query(query).load(&mut conn)?;
    let ids: Vec<i32> = rows.into_iter().map(|row| row.id).collect();
    assert_eq!(ids, vec![1, 2]);

    Ok(())
}
