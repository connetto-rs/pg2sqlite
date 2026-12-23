//! Test for RLS (Row-Level Security) translation from PostgreSQL to SQLite.
//!
//! Scenario: A documents table with RLS policies that filter rows based on
//! the current user ID. The translation should produce:
//! 1. A renamed table (documents_rls) containing the actual data
//! 2. A view (documents) that filters rows based on the session user function
//! 3. INSTEAD OF triggers for INSERT, UPDATE, DELETE operations

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};
use rosetta_uuid::Uuid;

use crate::{
    helpers,
    helpers::{
        catalogs::BothCatalogs,
        deployment::{caller, deployment},
    },
};

/// Diesel table definition for the documents view.
/// The RLS translation makes this transparent - all operations go through
/// triggers.
mod schema {
    diesel::table! {
        /// Documents table/view with RLS filtering based on current_app_user().
        documents (id) {
            /// Primary key UUID.
            id -> Binary,
            /// Owner's UUID.
            owner_id -> Binary,
            /// Document title.
            title -> Text,
            /// Document content.
            content -> Text,
        }
    }
}

use schema::documents;

use crate::helpers::set_session_user_id;

#[derive(Queryable, Insertable, Selectable, Debug)]
#[diesel(table_name = documents)]
struct Document {
    /// Primary key UUID.
    id: Vec<u8>,
    /// Owner's UUID.
    owner_id: Vec<u8>,
    /// Document title.
    title: String,
    /// Document content.
    content: String,
}

/// Test that a policy with FOR ALL command works the same as individual
/// policies. FOR ALL applies to SELECT, INSERT, UPDATE, and DELETE operations.
#[test]
#[allow(clippy::too_many_lines)]
fn test_rls_all_policy_works_like_individual_policies() -> Result<(), Box<dyn std::error::Error>> {
    let options = helpers::rls::options("authenticated", false);
    let sql = concat!(
        "CREATE ROLE authenticated;\n",
        include_str!("../fixtures/rls_all_policy.sql"),
        "\nGRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;",
    );

    // Snapshot the translated SQL for consistency checking
    let translated_sql = helpers::translate_pg(sql, &options)?.join("\n");
    insta::assert_snapshot!("rls_all_policy_translation", translated_sql);

    let mut connection = helpers::apply_translated_ddl(sql, &options);

    let user_alice = Uuid::new_v4();
    let user_bob = Uuid::new_v4();

    // Test SELECT: Each user can only see their own documents
    set_session_user_id(&user_alice);
    let alice_doc_id = Uuid::new_v4();
    diesel::insert_into(documents::table)
        .values(Document {
            id: alice_doc_id.as_bytes().to_vec(),
            owner_id: user_alice.as_bytes().to_vec(),
            title: "Alice Doc".to_string(),
            content: "Alice content".to_string(),
        })
        .execute(&mut connection)?;

    set_session_user_id(&user_bob);
    let bob_doc_id = Uuid::new_v4();
    diesel::insert_into(documents::table)
        .values(Document {
            id: bob_doc_id.as_bytes().to_vec(),
            owner_id: user_bob.as_bytes().to_vec(),
            title: "Bob Doc".to_string(),
            content: "Bob content".to_string(),
        })
        .execute(&mut connection)?;

    // Alice sees only her doc
    set_session_user_id(&user_alice);
    let alice_count = documents::table.count().get_result::<i64>(&mut connection)?;
    assert_eq!(alice_count, 1, "Alice should see only her own document");

    // Bob sees only his doc
    set_session_user_id(&user_bob);
    let bob_count = documents::table.count().get_result::<i64>(&mut connection)?;
    assert_eq!(bob_count, 1, "Bob should see only his own document");

    // Test INSERT: Cannot insert with wrong owner_id
    set_session_user_id(&user_alice);
    let fake_doc_id = Uuid::new_v4();
    let result = diesel::insert_into(documents::table)
        .values(Document {
            id: fake_doc_id.as_bytes().to_vec(),
            owner_id: user_bob.as_bytes().to_vec(), // Wrong owner!
            title: "Fake Doc".to_string(),
            content: "Should fail".to_string(),
        })
        .execute(&mut connection);
    assert!(result.is_err(), "Alice should NOT be able to insert a document with Bob's owner_id");

    // Test UPDATE: Cannot update other user's document
    diesel::update(documents::table.filter(documents::id.eq(bob_doc_id.as_bytes().to_vec())))
        .set(documents::title.eq("Hacked!"))
        .execute(&mut connection)?;

    set_session_user_id(&user_bob);
    let bob_doc = documents::table
        .filter(documents::id.eq(bob_doc_id.as_bytes().to_vec()))
        .select(Document::as_select())
        .first(&mut connection)?;
    assert_eq!(bob_doc.title, "Bob Doc", "Alice should NOT be able to update Bob's document");

    // Test DELETE: Cannot delete other user's document
    set_session_user_id(&user_alice);
    diesel::delete(documents::table.filter(documents::id.eq(bob_doc_id.as_bytes().to_vec())))
        .execute(&mut connection)?;

    set_session_user_id(&user_bob);
    let bob_still_exists = documents::table
        .filter(documents::id.eq(bob_doc_id.as_bytes().to_vec()))
        .count()
        .get_result::<i64>(&mut connection)?;
    assert_eq!(bob_still_exists, 1, "Alice should NOT be able to delete Bob's document");

    // But users CAN update and delete their own documents
    set_session_user_id(&user_alice);
    diesel::update(documents::table.filter(documents::id.eq(alice_doc_id.as_bytes().to_vec())))
        .set(documents::title.eq("Updated Alice Doc"))
        .execute(&mut connection)?;

    let alice_doc = documents::table
        .filter(documents::id.eq(alice_doc_id.as_bytes().to_vec()))
        .select(Document::as_select())
        .first(&mut connection)?;
    assert_eq!(
        alice_doc.title, "Updated Alice Doc",
        "Alice should be able to update her own document"
    );

    diesel::delete(documents::table.filter(documents::id.eq(alice_doc_id.as_bytes().to_vec())))
        .execute(&mut connection)?;

    let alice_deleted = documents::table
        .filter(documents::id.eq(alice_doc_id.as_bytes().to_vec()))
        .count()
        .get_result::<i64>(&mut connection)?;
    assert_eq!(alice_deleted, 0, "Alice should be able to delete her own document");

    Ok(())
}

#[test]
fn test_missing_session_variable_mapping_error() -> Result<(), Box<dyn std::error::Error>> {
    let sql = include_str!("../fixtures/rls_basic.sql");

    // Configure WITHOUT the required session variable mapping
    let options = Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("uuidv7")
        .with_deployment(deployment([], [caller("app.user_id", "uuid")]))
        .with_rls_audit_table_name("rls_audit".to_string());
    // Note: NOT calling .with_session_variable()

    // Translation should fail with SessionVariableMappingNotFound error
    let result = BothCatalogs::default()
        .sql(sql)?
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);

    assert!(
        result.is_err(),
        "Translation should fail when session variable mapping is not configured"
    );

    let error = result.unwrap_err();
    let error_message = error.to_string();
    assert!(
        error_message.contains("session variable mapping")
            || error_message.contains("current_setting"),
        "Error should mention missing session variable mapping, got: {error_message}"
    );

    Ok(())
}
