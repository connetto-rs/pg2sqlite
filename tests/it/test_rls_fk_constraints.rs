// Test foreign key constraint behavior with RLS translation
//! This module tests that foreign key references are correctly updated when
//! tables with Row Level Security (RLS) are translated. When an RLS table is
//! split into a view and a backing table, all foreign keys must point to the
//! backing table (e.g., `users_rls`) instead of the view (e.g., `users`).

#![allow(clippy::format_collect)]

use std::cell::Cell;

use diesel::{prelude::*, sql_query};
use helpers::{Count, establish_connection, set_session_user_id};
use pg2sqlite::{
    options::Pg2SqliteOptions, prelude::UuidRepresentation, traits::SessionVariableMapping,
};
use rosetta_uuid::Uuid;

use crate::{
    helpers,
    helpers::deployment::{caller, deployment},
};

diesel::define_sql_function! {
    /// Reports whether generated write guards are exempt.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

thread_local! {
    static WRITE_IS_EXEMPT: Cell<bool> = const { Cell::new(false) };
}
fn translation_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("uuidv7")
        .with_deployment(deployment([], [caller("app.user_id", "uuid")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
        .with_rls_audit_table_name("rls_audit".to_string())
}

#[test]
fn test_fk_both_tables_rls() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = establish_connection();
    let fixture_sql = include_str!("../fixtures/rls_fk_both.sql");
    let options = translation_options().with_rls_exemption_function("write_is_exempt");
    write_is_exempt_utils::register_nondeterministic_impl(&mut conn, || {
        WRITE_IS_EXEMPT.with(Cell::get)
    })?;

    // Translate and execute
    let translated = helpers::translate_pg(fixture_sql, &options)?;

    // Verify posts_rls references users_rls
    let posts_create = translated
        .iter()
        .find(|s| s.contains("CREATE TABLE posts_rls"))
        .expect("Should have CREATE TABLE posts_rls");

    assert!(
        posts_create.contains("REFERENCES users_rls"),
        "FK should point to users_rls, got: {posts_create}"
    );

    for stmt in &translated {
        sql_query(stmt).execute(&mut conn)?;
    }

    // Insert a user. The backing-table BEFORE INSERT guard trigger now
    // enforces the WITH CHECK predicate `id = current_app_user()`, so the
    // session user must match the row's id.
    let user_id = Uuid::new_v4();
    let user_id_bytes = user_id.as_bytes();
    let user_id_hex = user_id_bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>();
    set_session_user_id(&user_id);
    sql_query(format!(
        "INSERT INTO users_rls (id, username, email) VALUES (x'{}', 'alice', 'alice@example.com')",
        user_id_hex
    ))
    .execute(&mut conn)?;

    // Insert a post. posts has `WITH CHECK (author_id = current_app_user())`
    // so the session user must be the post's author. Reusing the same
    // user_id keeps both inserts consistent.
    let post_id = Uuid::new_v4();
    let post_id_bytes = post_id.as_bytes();
    let post_id_hex = post_id_bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>();
    sql_query(format!(
        "INSERT INTO posts_rls (id, author_id, title) VALUES (x'{}', x'{}', 'Alice Post')",
        post_id_hex, user_id_hex
    ))
    .execute(&mut conn)?;
    WRITE_IS_EXEMPT.with(|exempt| exempt.set(true));

    // Try to delete the user - should fail because post still references it
    let result = sql_query(format!("DELETE FROM users_rls WHERE id = x'{}'", user_id_hex))
        .execute(&mut conn);

    assert!(result.is_err(), "Delete should fail due to FK constraint");

    // Delete the post first
    sql_query(format!("DELETE FROM posts_rls WHERE id = x'{}'", post_id_hex)).execute(&mut conn)?;

    // Now deleting the user should succeed
    sql_query(format!("DELETE FROM users_rls WHERE id = x'{}'", user_id_hex)).execute(&mut conn)?;

    // Verify user is deleted
    let count: Count =
        sql_query("SELECT COUNT(*) as count FROM users_rls").get_result(&mut conn)?;
    assert_eq!(count.count, 0, "User should be deleted");

    Ok(())
}
