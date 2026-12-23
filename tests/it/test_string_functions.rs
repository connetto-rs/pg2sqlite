//! Tests for PostgreSQL string function translations.

use diesel::prelude::*;

use crate::helpers;

diesel::table! {
    /// Table for testing string functions.
    texts (id) {
        /// Primary key.
        id -> Integer,
        /// Text content.
        content -> Text,
    }
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = texts)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Text {
    /// Primary key.
    id: i32,
    /// Text content.
    content: String,
}

/// Semantic test: strpos translation works correctly in SQLite.
#[test]
fn test_strpos_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE texts (
            id SERIAL PRIMARY KEY,
            content TEXT NOT NULL
        );
        SELECT content, strpos(content, 'world') as pos FROM texts;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data using Diesel ORM
    diesel::insert_into(texts::table)
        .values(&Text { id: 1, content: "hello world".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(texts::table)
        .values(&Text { id: 2, content: "no match here".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(texts::table)
        .values(&Text { id: 3, content: "world at start".to_string() })
        .execute(&mut connection)?;

    #[derive(QueryableByName, Debug)]
    struct TextPos {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        pos: i32,
    }

    let results = diesel::sql_query(&select_stmt).load::<TextPos>(&mut connection)?;

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].pos, 7); // "hello world" - 'world' starts at position 7
    assert_eq!(results[1].pos, 0); // "no match here" - not found, returns 0
    assert_eq!(results[2].pos, 1); // "world at start" - 'world' starts at position 1

    Ok(())
}

#[test]
fn left_function_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "SELECT left('hello world', 5) AS result";

    let mut conn = diesel::SqliteConnection::establish(":memory:")?;

    #[derive(QueryableByName, Debug)]
    struct TextResult {
        #[diesel(sql_type = diesel::sql_types::Text)]
        result: String,
    }

    // Skip the leading dialect PRAGMA to reach the SELECT statement.
    let select_sql = helpers::translate::translate_default_first_query(sql);
    // Translator output is a dynamic expression; typed DSL cannot reproduce it.
    let results = diesel::sql_query(&select_sql).load::<TextResult>(&mut conn)?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].result, "hello", "left('hello world', 5) should be 'hello'");

    Ok(())
}

#[test]
fn right_function_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "SELECT right('hello world', 5) AS result";

    let mut conn = diesel::SqliteConnection::establish(":memory:")?;

    #[derive(QueryableByName, Debug)]
    struct TextResult {
        #[diesel(sql_type = diesel::sql_types::Text)]
        result: String,
    }

    // Skip the leading dialect PRAGMA to reach the SELECT statement.
    let select_sql = helpers::translate::translate_default_first_query(sql);
    // Translator output is a dynamic expression; typed DSL cannot reproduce it.
    let results = diesel::sql_query(&select_sql).load::<TextResult>(&mut conn)?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].result, "world", "right('hello world', 5) should be 'world'");

    Ok(())
}
