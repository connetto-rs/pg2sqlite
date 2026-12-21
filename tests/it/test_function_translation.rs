//! Tests for PostgreSQL to SQLite function translations.

#![allow(dead_code)]

use diesel::{RunQueryDsl, prelude::*};

use crate::helpers;

// Schema definitions for test tables

diesel::table! {
    /// Tags table for testing string_agg function translation.
    tags (id) {
        /// Tag ID.
        id -> Integer,
        /// Associated item ID.
        item_id -> Integer,
        /// Tag text.
        tag -> Text,
    }
}

diesel::table! {
    /// Items table for testing COALESCE function.
    items (id) {
        /// Item ID.
        id -> Integer,
        /// Item name (nullable).
        name -> Nullable<Text>,
        /// Item description (nullable).
        description -> Nullable<Text>,
    }
}

/// A tag record.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = tags)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Tag {
    /// Tag ID.
    id: i32,
    /// Associated item ID.
    item_id: i32,
    /// Tag text.
    #[diesel(column_name = "tag")]
    text: String,
}

/// An item record.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = items)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Item {
    /// Item ID.
    id: i32,
    /// Item name (nullable).
    name: Option<String>,
    /// Item description (nullable).
    description: Option<String>,
}

#[test]
fn test_coalesce_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE items (
            id SERIAL PRIMARY KEY,
            name TEXT,
            description TEXT
        );
        SELECT COALESCE(name, description, 'default') as result FROM items;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data
    diesel::insert_into(items::table)
        .values(&Item {
            id: 1,
            name: Some("Item1".to_string()),
            description: Some("Desc1".to_string()),
        })
        .execute(&mut connection)?;
    diesel::insert_into(items::table)
        .values(&Item { id: 2, name: None, description: Some("Desc2".to_string()) })
        .execute(&mut connection)?;
    diesel::insert_into(items::table)
        .values(&Item { id: 3, name: None, description: None })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct Result {
        #[diesel(sql_type = diesel::sql_types::Text)]
        result: String,
    }

    let results = diesel::sql_query(&select_stmt).load::<Result>(&mut connection)?;

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].result, "Item1"); // name is not null
    assert_eq!(results[1].result, "Desc2"); // name is null, description is not
    assert_eq!(results[2].result, "default"); // both null, use default

    Ok(())
}

#[test]
fn test_string_agg_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE tags (
            id SERIAL PRIMARY KEY,
            item_id INTEGER NOT NULL,
            tag TEXT NOT NULL
        );
        SELECT item_id, string_agg(tag, ', ') as tags FROM tags GROUP BY item_id;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data
    diesel::insert_into(tags::table)
        .values(&Tag { id: 1, item_id: 1, text: "rust".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(tags::table)
        .values(&Tag { id: 2, item_id: 1, text: "programming".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(tags::table)
        .values(&Tag { id: 3, item_id: 2, text: "python".to_string() })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct TagResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        item_id: i32,
        #[diesel(sql_type = diesel::sql_types::Text)]
        tags: String,
    }

    let results = diesel::sql_query(&select_stmt).load::<TagResult>(&mut connection)?;

    assert_eq!(results.len(), 2);

    // Find item_id=1 result
    let item1 = results.iter().find(|r| r.item_id == 1).expect("Should have item 1");
    assert!(
        item1.tags.contains("rust") && item1.tags.contains("programming"),
        "Item 1 should have both tags, got: {}",
        item1.tags
    );

    Ok(())
}
