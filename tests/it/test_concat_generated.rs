//! Tests for CONCAT function translation and generated columns.

use diesel::prelude::*;

use crate::helpers;

diesel::table! {
    /// Table for testing CONCAT function.
    users (id) {
        /// Primary key.
        id -> Integer,
        /// First name.
        first_name -> Text,
        /// Last name.
        last_name -> Text,
    }
}

diesel::table! {
    /// Table for testing generated columns.
    products (id) {
        /// Primary key.
        id -> Integer,
        /// Product price.
        price -> Integer,
        /// Product quantity.
        quantity -> Integer,
        /// Total value (generated column).
        total -> Integer,
    }
}

/// A user record for testing CONCAT.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct User {
    /// Primary key.
    id: i32,
    /// First name.
    first_name: String,
    /// Last name.
    last_name: String,
}

/// A product record (for insertion only, excluding generated column).
#[derive(Insertable)]
#[diesel(table_name = products)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct NewProduct {
    /// Primary key.
    id: i32,
    /// Product price.
    price: i32,
    /// Product quantity.
    quantity: i32,
}

/// Semantic test: CONCAT translation works correctly in SQLite.
#[test]
fn test_concat_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE users (
            id SERIAL PRIMARY KEY,
            first_name TEXT NOT NULL,
            last_name TEXT NOT NULL
        );
        SELECT CONCAT(first_name, ' ', last_name) as full_name FROM users;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(users::table)
        .values(&User { id: 1, first_name: "John".to_string(), last_name: "Doe".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(users::table)
        .values(&User { id: 2, first_name: "Jane".to_string(), last_name: "Smith".to_string() })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct FullName {
        #[diesel(sql_type = diesel::sql_types::Text)]
        full_name: String,
    }

    let results = diesel::sql_query(&select_stmt).load::<FullName>(&mut connection)?;

    assert_eq!(results.len(), 2);
    assert_eq!(results[0].full_name, "John Doe");
    assert_eq!(results[1].full_name, "Jane Smith");

    Ok(())
}

/// Semantic test: generated columns work correctly in SQLite.
#[test]
fn test_generated_column_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE products (
            id SERIAL PRIMARY KEY,
            price INTEGER NOT NULL,
            quantity INTEGER NOT NULL,
            total INTEGER GENERATED ALWAYS AS (price * quantity) STORED
        );
    ";

    let mut connection = helpers::apply_default(sql)?;

    // Insert test data using Diesel ORM (don't specify total - it's generated)
    diesel::insert_into(products::table)
        .values(&NewProduct { id: 1, price: 10, quantity: 5 })
        .execute(&mut connection)?;
    diesel::insert_into(products::table)
        .values(&NewProduct { id: 2, price: 25, quantity: 4 })
        .execute(&mut connection)?;

    // Query the generated column
    #[derive(QueryableByName, Debug)]
    struct Product {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        total: i32,
    }

    let results = diesel::sql_query("SELECT total FROM products ORDER BY id")
        .load::<Product>(&mut connection)?;

    assert_eq!(results.len(), 2);
    assert_eq!(results[0].total, 50); // 10 * 5
    assert_eq!(results[1].total, 100); // 25 * 4

    Ok(())
}
