//! Test for multi-tenant isolation RLS pattern.
//!
//! Scenario: Users belong to one or more tenants via tenant_users table.
//! They can only access projects within tenants they belong to.
//! Delete operations require admin role within the tenant.

use diesel::prelude::*;
use helpers::set_session_user_id;
use rosetta_uuid::Uuid;

use crate::helpers;

mod schema {
    diesel::table! {
        /// Tenants table (no RLS - accessible to all).
        tenants (id) {
            id -> Binary,
            name -> Text,
        }
    }

    diesel::table! {
        /// Tenant users mapping (no RLS - accessible to all).
        tenant_users (id) {
            id -> Binary,
            tenant_id -> Binary,
            user_id -> Binary,
            role -> Text,
        }
    }

    diesel::table! {
        /// Projects view with RLS filtering based on tenant membership.
        projects (id) {
            id -> Binary,
            tenant_id -> Binary,
            name -> Text,
            created_by -> Binary,
        }
    }
}

use schema::{projects, tenant_users, tenants};

#[derive(Queryable, Insertable, Selectable, Debug)]
#[diesel(table_name = tenants)]
struct Tenant {
    id: Vec<u8>,
    name: String,
}

#[derive(Queryable, Insertable, Selectable, Debug)]
#[diesel(table_name = tenant_users)]
struct TenantUser {
    id: Vec<u8>,
    tenant_id: Vec<u8>,
    user_id: Vec<u8>,
    role: String,
}

#[derive(Queryable, Insertable, Selectable, Debug)]
#[diesel(table_name = projects)]
struct Project {
    id: Vec<u8>,
    tenant_id: Vec<u8>,
    name: String,
    created_by: Vec<u8>,
}

/// The `rls_tenant_isolation.sql` fixture under the `authenticated` role,
/// fully granted.
const SQL: &str = concat!(
    "CREATE ROLE authenticated;\n",
    include_str!("../fixtures/rls_tenant_isolation.sql"),
    "\nGRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;",
);

fn translate_and_setup() -> diesel::SqliteConnection {
    helpers::apply_translated_ddl(SQL, &helpers::rls::options("authenticated", false))
}

#[test]
fn test_user_sees_own_tenant_only() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = translate_and_setup();

    let tenant_a = Uuid::new_v4();
    let tenant_b = Uuid::new_v4();
    let user_alice = Uuid::new_v4();
    let user_bob = Uuid::new_v4();

    // Create tenants (no RLS, so use direct table name)
    diesel::insert_into(tenants::table)
        .values(Tenant { id: tenant_a.as_bytes().to_vec(), name: "Tenant A".to_string() })
        .execute(&mut connection)?;
    diesel::insert_into(tenants::table)
        .values(Tenant { id: tenant_b.as_bytes().to_vec(), name: "Tenant B".to_string() })
        .execute(&mut connection)?;

    // Alice belongs to Tenant A
    diesel::insert_into(tenant_users::table)
        .values(TenantUser {
            id: Uuid::new_v4().as_bytes().to_vec(),
            tenant_id: tenant_a.as_bytes().to_vec(),
            user_id: user_alice.as_bytes().to_vec(),
            role: "member".to_string(),
        })
        .execute(&mut connection)?;

    // Bob belongs to Tenant B
    diesel::insert_into(tenant_users::table)
        .values(TenantUser {
            id: Uuid::new_v4().as_bytes().to_vec(),
            tenant_id: tenant_b.as_bytes().to_vec(),
            user_id: user_bob.as_bytes().to_vec(),
            role: "member".to_string(),
        })
        .execute(&mut connection)?;

    // Create a project in Tenant A (Alice's project)
    set_session_user_id(&user_alice);
    diesel::insert_into(projects::table)
        .values(Project {
            id: Uuid::new_v4().as_bytes().to_vec(),
            tenant_id: tenant_a.as_bytes().to_vec(),
            name: "Project Alpha".to_string(),
            created_by: user_alice.as_bytes().to_vec(),
        })
        .execute(&mut connection)?;

    // Create a project in Tenant B (Bob's project)
    set_session_user_id(&user_bob);
    diesel::insert_into(projects::table)
        .values(Project {
            id: Uuid::new_v4().as_bytes().to_vec(),
            tenant_id: tenant_b.as_bytes().to_vec(),
            name: "Project Beta".to_string(),
            created_by: user_bob.as_bytes().to_vec(),
        })
        .execute(&mut connection)?;

    // Alice should see only Project Alpha
    set_session_user_id(&user_alice);
    let alice_projects = projects::table.select(Project::as_select()).load(&mut connection)?;
    assert_eq!(alice_projects.len(), 1, "Alice should see 1 project");
    assert_eq!(alice_projects[0].name, "Project Alpha");

    // Bob should see only Project Beta
    set_session_user_id(&user_bob);
    let bob_projects = projects::table.select(Project::as_select()).load(&mut connection)?;
    assert_eq!(bob_projects.len(), 1, "Bob should see 1 project");
    assert_eq!(bob_projects[0].name, "Project Beta");

    Ok(())
}
