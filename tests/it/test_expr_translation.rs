//! Tests for expression translation from PostgreSQL to SQLite.
//!
//! These tests verify that various SQL expressions are properly translated,
//! including IN lists, BETWEEN, CASE, subqueries, and EXTRACT.

#![allow(dead_code)]

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

diesel::table! {
    /// Test table for items with categories (used in IN list tests).
    items (id) {
        /// Item ID.
        id -> Integer,
        /// Item category.
        category -> Text,
    }
}

diesel::table! {
    /// Test table for users (used in subquery tests).
    users (id) {
        /// User ID.
        id -> Integer,
        /// User name.
        name -> Text,
    }
}

diesel::table! {
    /// Test table for orders (used in multiple tests with varying schemas).
    /// Different tests create this table with different combinations of columns.
    orders (id) {
        /// Order ID.
        id -> Integer,
        /// User ID who made the order (nullable - not present in all tests).
        user_id -> Nullable<Integer>,
        /// Order amount (nullable - not present in all tests).
        amount -> Nullable<Integer>,
        /// Order status (nullable - not present in all tests).
        status -> Nullable<Text>,
        /// Order date (nullable - not present in all tests).
        order_date -> Nullable<Text>,
    }
}

diesel::table! {
    /// Test table for products (used in BETWEEN tests).
    products (id) {
        /// Product ID.
        id -> Integer,
        /// Product price.
        price -> Integer,
    }
}

diesel::table! {
    /// Test table for scores (used in CASE tests).
    scores (id) {
        /// Score ID.
        id -> Integer,
        /// Score value.
        score -> Integer,
    }
}

/// An item with a category.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = items)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Item {
    /// Item ID.
    id: i32,
    /// Item category.
    category: String,
}

/// A user.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct User {
    /// User ID.
    id: i32,
    /// User name.
    name: String,
}

/// An order.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = orders)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Order {
    /// Order ID.
    id: i32,
    /// User ID.
    user_id: Option<i32>,
    /// Order amount.
    amount: Option<i32>,
    /// Order status.
    status: Option<String>,
    /// Date of the order.
    #[diesel(column_name = "order_date")]
    date: Option<String>,
}

/// A product.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = products)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Product {
    /// Product ID.
    id: i32,
    /// Product price.
    price: i32,
}

/// A score.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = scores)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Score {
    /// Score ID.
    id: i32,
    /// Score value.
    score: i32,
}

#[test]
fn test_in_list_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            category TEXT NOT NULL
        );
        SELECT id FROM items WHERE category IN ('electronics', 'books');
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_utc_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(items::table)
        .values(&Item { id: 1, category: "electronics".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(items::table)
        .values(&Item { id: 2, category: "books".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(items::table)
        .values(&Item { id: 3, category: "clothing".to_string() })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct IdResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
    }

    let results = diesel::sql_query(&select_stmt).load::<IdResult>(&mut connection)?;

    assert_eq!(results.len(), 2, "Should match 2 items");
    let ids: Vec<i32> = results.iter().map(|r| r.id).collect();
    assert!(ids.contains(&1));
    assert!(ids.contains(&2));
    assert!(!ids.contains(&3));

    Ok(())
}

#[test]
fn test_in_subquery_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE users (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL
        );
        CREATE TABLE orders (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL
        );
        SELECT name FROM users WHERE id IN (SELECT user_id FROM orders);
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_utc_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(users::table)
        .values(&User { id: 1, name: "Alice".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(users::table)
        .values(&User { id: 2, name: "Bob".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(users::table)
        .values(&User { id: 3, name: "Carol".to_string() })
        .execute(&mut connection)?;
    // Only Alice and Bob have orders (using DSL to insert only specific
    // columns)
    use crate::test_expr_translation::orders::dsl::*;
    diesel::insert_into(orders).values((id.eq(1), user_id.eq(Some(1)))).execute(&mut connection)?;
    diesel::insert_into(orders).values((id.eq(2), user_id.eq(Some(2)))).execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct NameResult {
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
    }

    let results = diesel::sql_query(&select_stmt).load::<NameResult>(&mut connection)?;

    assert_eq!(results.len(), 2, "Should match 2 users with orders");
    let names: Vec<&str> = results.iter().map(|r| r.name.as_str()).collect();
    assert!(names.contains(&"Alice"));
    assert!(names.contains(&"Bob"));
    assert!(!names.contains(&"Carol"));

    Ok(())
}

#[test]
fn test_between_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE products (
            id INTEGER PRIMARY KEY,
            price INTEGER NOT NULL
        );
        SELECT id FROM products WHERE price BETWEEN 10 AND 50;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_utc_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(products::table)
        .values(&Product { id: 1, price: 5 })
        .execute(&mut connection)?; // too low
    diesel::insert_into(products::table)
        .values(&Product { id: 2, price: 10 })
        .execute(&mut connection)?; // boundary
    diesel::insert_into(products::table)
        .values(&Product { id: 3, price: 30 })
        .execute(&mut connection)?; // in range
    diesel::insert_into(products::table)
        .values(&Product { id: 4, price: 50 })
        .execute(&mut connection)?; // boundary
    diesel::insert_into(products::table)
        .values(&Product { id: 5, price: 100 })
        .execute(&mut connection)?; // too high

    #[derive(QueryableByName, Debug)]
    struct IdResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
    }

    let results = diesel::sql_query(&select_stmt).load::<IdResult>(&mut connection)?;

    assert_eq!(results.len(), 3, "Should match 3 products in range [10, 50]");
    let ids: Vec<i32> = results.iter().map(|r| r.id).collect();
    assert!(ids.contains(&2));
    assert!(ids.contains(&3));
    assert!(ids.contains(&4));

    Ok(())
}

#[test]
fn test_case_searched_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE scores (
            id INTEGER PRIMARY KEY,
            score INTEGER NOT NULL
        );
        SELECT id, CASE
            WHEN score >= 90 THEN 'A'
            WHEN score >= 80 THEN 'B'
            WHEN score >= 70 THEN 'C'
            ELSE 'F'
        END as grade
        FROM scores;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_utc_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(scores::table)
        .values(&Score { id: 1, score: 95 })
        .execute(&mut connection)?;
    diesel::insert_into(scores::table)
        .values(&Score { id: 2, score: 85 })
        .execute(&mut connection)?;
    diesel::insert_into(scores::table)
        .values(&Score { id: 3, score: 75 })
        .execute(&mut connection)?;
    diesel::insert_into(scores::table)
        .values(&Score { id: 4, score: 50 })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct GradeResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
        #[diesel(sql_type = diesel::sql_types::Text)]
        grade: String,
    }

    let results = diesel::sql_query(&select_stmt).load::<GradeResult>(&mut connection)?;

    assert_eq!(results.len(), 4);
    let grade_map: std::collections::HashMap<i32, &str> =
        results.iter().map(|r| (r.id, r.grade.as_str())).collect();
    assert_eq!(grade_map.get(&1), Some(&"A"));
    assert_eq!(grade_map.get(&2), Some(&"B"));
    assert_eq!(grade_map.get(&3), Some(&"C"));
    assert_eq!(grade_map.get(&4), Some(&"F"));

    Ok(())
}

#[test]
fn test_scalar_subquery_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE orders (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL,
            amount INTEGER NOT NULL
        );
        CREATE TABLE users (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL
        );
        SELECT name, (SELECT SUM(amount) FROM orders WHERE user_id = users.id) as total
        FROM users;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_utc_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(users::table)
        .values(&User { id: 1, name: "Alice".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(users::table)
        .values(&User { id: 2, name: "Bob".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(orders::table)
        .values(&Order { id: 1, user_id: Some(1), amount: Some(100), status: None, date: None })
        .execute(&mut connection)?;
    diesel::insert_into(orders::table)
        .values(&Order { id: 2, user_id: Some(1), amount: Some(50), status: None, date: None })
        .execute(&mut connection)?;
    diesel::insert_into(orders::table)
        .values(&Order { id: 3, user_id: Some(2), amount: Some(200), status: None, date: None })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct UserTotal {
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
        total: Option<i32>,
    }

    let results = diesel::sql_query(&select_stmt).load::<UserTotal>(&mut connection)?;

    assert_eq!(results.len(), 2);
    let alice = results.iter().find(|r| r.name == "Alice").expect("Should have Alice");
    assert_eq!(alice.total, Some(150));
    let bob = results.iter().find(|r| r.name == "Bob").expect("Should have Bob");
    assert_eq!(bob.total, Some(200));

    Ok(())
}

/// EXTRACT refusal must list WEEK, ISODOW, ISOYEAR as supported fields.
/// They are implemented but the old error text omitted them. R2-LOW. QUARTER
/// is a field PostgreSQL accepts that this translation refuses, so its
/// refusal carries the supported field list.
#[test]
fn extract_unsupported_field_message_lists_week_isodow_isoyear() {
    let err = BothCatalogs::default()
        .sql("SELECT EXTRACT(QUARTER FROM TIMESTAMP '2024-01-01 12:00:00')")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("EXTRACT(QUARTER) must fail")
        .to_string();
    assert!(err.contains("week"), "EXTRACT refusal must list week, got: {err}");
    assert!(err.contains("isodow"), "EXTRACT refusal must list isodow, got: {err}");
    assert!(err.contains("isoyear"), "EXTRACT refusal must list isoyear, got: {err}");
}

/// to_char with MS code must name "MS" in the refusal, not just "M". R2-LOW.
#[test]
fn to_char_ms_code_names_ms_in_refusal() {
    let err = BothCatalogs::default()
        .sql("SELECT to_char(NOW(), 'HH24:MI:SS.MS')")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("to_char with MS must fail")
        .to_string();
    assert!(err.contains("MS"), "refusal must name 'MS', got: {err}");
    assert!(!err.contains("contains 'M'"), "must name MS not just M, got: {err}");
}
