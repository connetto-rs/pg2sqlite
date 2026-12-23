//! Tests for CREATE VIEW translation.

#![allow(dead_code)]

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

mod schema {
    diesel::table! {
        /// Users table for testing views.
        users (id) {
            /// User ID.
            id -> Integer,
            /// Username.
            username -> Text,
            /// Email address.
            email -> Text,
            /// Active status (1 = active, 0 = inactive).
            is_active -> Integer,
        }
    }

    diesel::table! {
        /// Orders table for testing views.
        orders (id) {
            /// Order ID.
            id -> Integer,
            /// User ID (foreign key to users).
            user_id -> Integer,
            /// Order total amount.
            total -> Float,
            /// Order status.
            status -> Text,
        }
    }
}

use schema::{orders, users};

/// A new user for insertion.
#[derive(Insertable)]
#[diesel(table_name = users)]
struct NewUser {
    /// Username.
    username: String,
    /// Email address.
    email: String,
    /// Active status (1 = active, 0 = inactive).
    is_active: i32,
}

/// A new order for insertion.
#[derive(Insertable)]
#[diesel(table_name = orders)]
struct NewOrder {
    /// User ID (foreign key to users).
    user_id: i32,
    /// Order total amount.
    total: f32,
    /// Order status.
    status: String,
}

/// Result from the user_order_summary view.
#[derive(QueryableByName, Debug)]
struct UserOrderSummary {
    /// User ID.
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    /// Username.
    #[diesel(sql_type = diesel::sql_types::Text)]
    username: String,
    /// Total number of orders.
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    order_count: i64,
    /// Total amount spent (nullable if no orders).
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Float>)]
    total_spent: Option<f32>,
}

fn translate_and_setup() -> Result<diesel::SqliteConnection, Box<dyn std::error::Error>> {
    crate::support::fixtures::apply_fixture(
        include_str!("../fixtures/views.sql"),
        &Pg2SqliteOptions::default(),
    )
}

#[test]
fn test_view_with_aggregation() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = translate_and_setup()?;

    // Insert users
    diesel::insert_into(users::table)
        .values(&[
            NewUser {
                username: "alice".to_string(),
                email: "alice@example.com".to_string(),
                is_active: 1,
            },
            NewUser {
                username: "bob".to_string(),
                email: "bob@example.com".to_string(),
                is_active: 1,
            },
        ])
        .execute(&mut connection)?;

    // Insert orders for alice only
    diesel::insert_into(orders::table)
        .values(&[
            NewOrder { user_id: 1, total: 100.0, status: "completed".to_string() },
            NewOrder { user_id: 1, total: 50.0, status: "completed".to_string() },
        ])
        .execute(&mut connection)?;

    // Query the view
    let summaries = diesel::sql_query(
        "SELECT id, username, order_count, total_spent FROM user_order_summary ORDER BY id",
    )
    .load::<UserOrderSummary>(&mut connection)?;

    assert_eq!(summaries.len(), 2);

    // Alice has 2 orders totaling 150
    assert_eq!(summaries[0].username, "alice");
    assert_eq!(summaries[0].order_count, 2);
    assert!((summaries[0].total_spent.unwrap() - 150.0).abs() < 0.01);

    // Bob has 0 orders
    assert_eq!(summaries[1].username, "bob");
    assert_eq!(summaries[1].order_count, 0);
    assert!(summaries[1].total_spent.is_none());

    Ok(())
}
