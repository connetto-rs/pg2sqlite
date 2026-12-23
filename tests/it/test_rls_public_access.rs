//! Test for RLS policies with public/unrestricted access patterns.
//!
//! Scenario: Some tables have public access (USING (true)), while others
//! restrict access based on ownership or featured status.

use diesel::prelude::*;
use helpers::set_session_user_id;
use rosetta_uuid::Uuid;

use crate::helpers;

mod schema {
    diesel::table! {
        /// Categories view - publicly accessible to all.
        categories (id) {
            id -> Binary,
            name -> Text,
        }
    }

    diesel::table! {
        /// Items view with RLS filtering based on owner or featured status.
        items (id) {
            id -> Binary,
            category_id -> Nullable<Binary>,
            name -> Text,
            owner_id -> Binary,
            is_featured -> Bool,
        }
    }
}

use schema::{categories, items};

#[derive(Queryable, Insertable, Selectable, Debug, Clone)]
#[diesel(table_name = categories)]
struct Category {
    id: Vec<u8>,
    name: String,
}

#[derive(Queryable, Insertable, Selectable, Debug, Clone)]
#[diesel(table_name = items)]
struct Item {
    id: Vec<u8>,
    category_id: Option<Vec<u8>>,
    name: String,
    owner_id: Vec<u8>,
    is_featured: bool,
}

/// The `rls_public_access.sql` fixture under the `authenticated` role, fully
/// granted.
const SQL: &str = concat!(
    "CREATE ROLE authenticated;\n",
    include_str!("../fixtures/rls_public_access.sql"),
    "\nGRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;",
);

fn translate_and_setup() -> diesel::SqliteConnection {
    helpers::apply_translated_ddl(SQL, &helpers::rls::options("authenticated", false))
}

#[test]
fn test_public_table_visible_to_all() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = translate_and_setup();

    // User Alice inserts a category
    let alice = Uuid::new_v4();
    set_session_user_id(&alice);
    diesel::insert_into(categories::table)
        .values(Category {
            id: Uuid::new_v4().as_bytes().to_vec(),
            name: "Electronics".to_string(),
        })
        .execute(&mut connection)?;

    // User Bob should also see it (public access)
    let bob = Uuid::new_v4();
    set_session_user_id(&bob);
    let visible_categories =
        categories::table.select(Category::as_select()).load(&mut connection)?;
    assert_eq!(visible_categories.len(), 1, "Bob should see the category");
    assert_eq!(visible_categories[0].name, "Electronics");

    Ok(())
}

#[test]
fn test_mixed_visibility_query() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = translate_and_setup();

    let alice = Uuid::new_v4();
    let bob = Uuid::new_v4();

    // Alice creates 2 items: one featured, one not
    set_session_user_id(&alice);
    diesel::insert_into(items::table)
        .values(&[
            Item {
                id: Uuid::new_v4().as_bytes().to_vec(),
                category_id: None,
                name: "Alice Featured".to_string(),
                owner_id: alice.as_bytes().to_vec(),
                is_featured: true,
            },
            Item {
                id: Uuid::new_v4().as_bytes().to_vec(),
                category_id: None,
                name: "Alice Private".to_string(),
                owner_id: alice.as_bytes().to_vec(),
                is_featured: false,
            },
        ])
        .execute(&mut connection)?;

    // Bob creates 2 items: one featured, one not
    set_session_user_id(&bob);
    diesel::insert_into(items::table)
        .values(&[
            Item {
                id: Uuid::new_v4().as_bytes().to_vec(),
                category_id: None,
                name: "Bob Featured".to_string(),
                owner_id: bob.as_bytes().to_vec(),
                is_featured: true,
            },
            Item {
                id: Uuid::new_v4().as_bytes().to_vec(),
                category_id: None,
                name: "Bob Private".to_string(),
                owner_id: bob.as_bytes().to_vec(),
                is_featured: false,
            },
        ])
        .execute(&mut connection)?;

    // Alice should see: Alice Featured, Alice Private, Bob Featured (3 items)
    set_session_user_id(&alice);
    let alice_visible = items::table.select(Item::as_select()).load(&mut connection)?;
    assert_eq!(alice_visible.len(), 3, "Alice should see 3 items");
    let alice_names: Vec<_> = alice_visible.iter().map(|i| i.name.as_str()).collect();
    assert!(alice_names.contains(&"Alice Featured"));
    assert!(alice_names.contains(&"Alice Private"));
    assert!(alice_names.contains(&"Bob Featured"));
    assert!(!alice_names.contains(&"Bob Private"));

    // Bob should see: Alice Featured, Bob Featured, Bob Private (3 items)
    set_session_user_id(&bob);
    let bob_visible = items::table.select(Item::as_select()).load(&mut connection)?;
    assert_eq!(bob_visible.len(), 3, "Bob should see 3 items");
    let bob_names: Vec<_> = bob_visible.iter().map(|i| i.name.as_str()).collect();
    assert!(bob_names.contains(&"Alice Featured"));
    assert!(bob_names.contains(&"Bob Featured"));
    assert!(bob_names.contains(&"Bob Private"));
    assert!(!bob_names.contains(&"Alice Private"));

    Ok(())
}
