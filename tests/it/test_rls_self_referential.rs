//! Test for RLS policies on self-referential user tables.
//!
//! Scenario: A users table where each user can only see and edit their
//! own record. This is a common pattern for user profile tables.

use diesel::prelude::*;
use helpers::set_session_user_id;
use rosetta_uuid::Uuid;

use crate::helpers;

mod schema {
    diesel::table! {
        /// App users view with RLS filtering based on current user.
        app_users (id) {
            id -> Binary,
            email -> Text,
            display_name -> Nullable<Text>,
            settings -> Nullable<Text>,
        }
    }
}

use schema::app_users;

#[derive(Queryable, Insertable, Selectable, Debug, Clone)]
#[diesel(table_name = app_users)]
struct AppUser {
    id: Vec<u8>,
    email: String,
    display_name: Option<String>,
    settings: Option<String>,
}

/// The `rls_self_referential.sql` fixture under the `authenticated` role,
/// fully granted.
const SQL: &str = concat!(
    "CREATE ROLE authenticated;\n",
    include_str!("../fixtures/rls_self_referential.sql"),
    "\nGRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;",
);

fn translate_and_setup() -> diesel::SqliteConnection {
    helpers::apply_translated_ddl(SQL, &helpers::rls::options("authenticated", false))
}

/// Delete behaviour when no explicit `FOR DELETE` policy exists.
///
/// PostgreSQL decides which rows a `DELETE` may target from a policy's `USING`
/// clause. With no applicable policy no row qualifies, so the statement removes
/// nothing and succeeds, which measurement against PostgreSQL 16 confirms
/// (`DELETE 0`). Being able to `SELECT` the row is irrelevant: read visibility
/// comes from the SELECT policy and does not make the row deletable.
///
/// This previously asserted a raise, which was stricter than PostgreSQL. That
/// behaviour is still reachable through `with_strict_rls_write_deny`.
#[test]
fn test_delete_without_explicit_policy() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = translate_and_setup();

    let alice_id = Uuid::new_v4();

    // Seed a row Alice owns by going through the INSERT policy.
    set_session_user_id(&alice_id);
    diesel::insert_into(app_users::table)
        .values(AppUser {
            id: alice_id.as_bytes().to_vec(),
            email: "alice@example.com".to_string(),
            display_name: Some("Alice".to_string()),
            settings: None,
        })
        .execute(&mut connection)?;

    let affected =
        diesel::delete(app_users::table.filter(app_users::id.eq(alice_id.as_bytes().to_vec())))
            .execute(&mut connection)?;

    assert_eq!(
        affected, 0,
        "the DELETE must report no rows affected, as PostgreSQL does with no FOR DELETE policy"
    );
    let count = app_users::table.count().get_result::<i64>(&mut connection)?;
    assert_eq!(count, 1, "the row must survive, since no policy makes it deletable");

    Ok(())
}
