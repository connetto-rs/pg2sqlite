//! Test for grant-based table filtering in SQLite generation.
//!
//! Tables without grants stay empty and refuse every read, SELECT-only tables
//! get a read-only view with exemptible backing guards, and writable tables
//! get full RLS triggers.
//!
//! ```text
//!                      ┌─────────────────────────────────────────────────────────────┐
//!                      │                    PostgreSQL Schema                        │
//!                      │                                                             │
//!                      │  ┌─────────────┐  ┌─────────────┐  ┌─────────────┐          │
//!                      │  │ audit_logs  │  │   users     │  │   posts     │          │
//!                      │  │             │  │             │  │             │          │
//!                      │  │ (no grants) │  │ (SELECT     │  │ (SELECT +   │          │
//!                      │  │             │  │  only)      │  │  INSERT +   │          │
//!                      │  │             │  │             │  │  UPDATE +   │          │
//!                      │  │             │  │             │  │  DELETE)    │          │
//!                      │  └──────┬──────┘  └──────┬──────┘  └──────┬──────┘          │
//!                      └─────────┼────────────────┼────────────────┼─────────────────┘
//!                                │                │                │
//!                                ▼                ▼                ▼
//!                      ┌─────────────────────────────────────────────────────────────┐
//!                      │                 pg2sqlite Translation                       │
//!                      │                 (serving app_user)                          │
//!                      └─────────────────────────────────────────────────────────────┘
//!                                │                │                │
//!                                ▼                ▼                ▼
//!                           ┌────────┐      ┌──────────┐     ┌──────────┐
//!                           │ EMPTY  │      │ READ-ONLY│     │ FULL RLS │
//!                           └────────┘      └──────────┘     └──────────┘
//!                                │                │                │
//!                                ▼                ▼                ▼
//!                      ┌─────────────────────────────────────────────────────────────┐
//!                      │                     SQLite Output                           │
//!                      │                                                             │
//!                      │   (reads refused)   ┌─────────────┐  ┌─────────────┐        │
//!                      │                     │ users (TBL) │  │posts_rls(TBL│        │
//!                      │                     │             │  │             │        │
//!                      │                     │  Backing    │  │  Backing    │        │
//!                      │                     │  table for  │  │  table for  │        │
//!                      │                     │  sync only  │  │  RLS data   │        │
//!                      │                     └──────┬──────┘  └──────┬──────┘        │
//!                      │                            │                │               │
//!                      │                     ┌──────▼──────┐  ┌──────▼──────┐        │
//!                      │                     │users (VIEW) │  │posts (VIEW) │        │
//!                      │                     │             │  │             │        │
//!                      │                     │ SELECT only │  │ SELECT with │        │
//!                      │                     │ (exempt     │  │ RLS filter  │        │
//!                      │                     │  writes)    │  │             │        │
//!                      │                     └─────────────┘  └──────┬──────┘        │
//!                      │                                             │               │
//!                      │                                      ┌──────▼──────┐        │
//!                      │                                      │  INSTEAD OF │        │
//!                      │                                      │  TRIGGERS   │        │
//!                      │                                      │             │        │
//!                      │                                      │ • INSERT    │        │
//!                      │                                      │ • UPDATE    │        │
//!                      │                                      │ • DELETE    │        │
//!                      │                                      │             │        │
//!                      │                                      │ (enforce    │        │
//!                      │                                      │  RLS policy)│        │
//!                      │                                      └─────────────┘        │
//!                      └─────────────────────────────────────────────────────────────┘
//! ```

use std::cell::Cell;

use diesel::prelude::*;
use helpers::establish_connection;
use pg2sqlite::{
    prelude::{Pg2SqliteOptions, UuidRepresentation},
    warnings::TranslationWarning,
};
use rosetta_uuid::Uuid;

use crate::{
    helpers,
    helpers::{
        acting::{ActingAs, authorize, denied},
        catalogs::BothCatalogs,
        deployment::deployment,
    },
};

diesel::define_sql_function! {
    /// Reports whether generated write guards are exempt.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

thread_local! {
    static WRITE_IS_EXEMPT: Cell<bool> = const { Cell::new(false) };
}

diesel::table! {
    /// Backing table for users with RLS (read-only for app_user).
    users_rls (id) {
        /// User ID (UUIDv7 as BLOB).
        id -> Binary,
        /// Username.
        username -> Text,
        /// Email address.
        email -> Text,
    }
}

diesel::table! {
    /// View for users (read-only access).
    users (id) {
        /// User ID (UUIDv7 as BLOB).
        id -> Binary,
        /// Username.
        username -> Text,
        /// Email address.
        email -> Text,
    }
}

diesel::table! {
    /// The logs `app_user` holds no privilege on.
    audit_logs (id) {
        /// Log ID (UUID as BLOB).
        id -> Binary,
    }
}

diesel::table! {
    /// A table created before the default privileges.
    before (id) {
        /// Primary key.
        id -> Integer,
    }
}

diesel::table! {
    /// A table the default privileges reach.
    t (id) {
        /// Primary key.
        id -> Integer,
    }
}

diesel::allow_tables_to_appear_in_same_query!(users_rls, users);

/// A user in the system (for backing table).
#[derive(Debug, Clone, Queryable, Selectable, Insertable, PartialEq, Eq)]
#[diesel(table_name = users_rls)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct User {
    /// User ID (UUIDv7 as BLOB).
    id: Vec<u8>,
    /// Username.
    username: String,
    /// Email address.
    email: String,
}

impl User {
    /// Creates a new user with the given details.
    fn new(id: Uuid, username: impl Into<String>, email: impl Into<String>) -> Self {
        Self { id: id.as_bytes().to_vec(), username: username.into(), email: email.into() }
    }
}

/// A user for insertion into the users view (read-only, should fail).
#[derive(Debug, Clone, Insertable, PartialEq, Eq)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct UserView {
    /// User ID (UUIDv7 as BLOB).
    id: Vec<u8>,
    /// Username.
    username: String,
    /// Email address.
    email: String,
}

/// SQL fixture with three tables demonstrating different grant patterns:
/// - `audit_logs`: No grants to app_user (server-only)
/// - `users`: SELECT only for app_user (read-only reference)
/// - `posts`: Full CRUD for app_user (user-writable with RLS)
const SQL_FIXTURE: &str = include_str!("../fixtures/grant_filtering.sql");

/// Creates translation options for grant-based filtering tests.
fn translation_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("uuidv7")
        .with_rls_audit_table_name("rls_audit".to_string())
        .with_user_defined_functions(["current_app_user"])
        .with_deployment(deployment(["app_user"], []))
        .acting_as("app_user")
        .with_rls_exemption_function("write_is_exempt")
}

/// Helper to set up the database with all translated statements.
fn setup_database() -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let translated = helpers::translate_pg(SQL_FIXTURE, &translation_options())?;

    let mut conn = establish_connection();
    write_is_exempt_utils::register_nondeterministic_impl(&mut conn, || {
        WRITE_IS_EXEMPT.with(Cell::get)
    })?;

    for stmt in &translated {
        diesel::sql_query(stmt).execute(&mut conn)?;
    }

    Ok(conn)
}

fn insert_synced_user(
    conn: &mut SqliteConnection,
    user: &User,
) -> Result<usize, diesel::result::Error> {
    WRITE_IS_EXEMPT.with(|exempt| exempt.set(true));
    let result = diesel::insert_into(users_rls::table).values(user).execute(conn);
    WRITE_IS_EXEMPT.with(|exempt| exempt.set(false));
    result
}

/// A `testuser` row for the read-only tests to act on.
fn seed_test_user(conn: &mut SqliteConnection) -> Result<User, Box<dyn std::error::Error>> {
    let user = User::new(Uuid::new_v4(), "testuser", "test@example.com");
    insert_synced_user(conn, &user)?;
    Ok(user)
}

#[test]
fn test_grant_based_filtering_execution() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = setup_database()?;

    // Verify which tables exist
    let tables: Vec<TableInfo> = diesel::sql_query(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .load(&mut conn)?;

    let table_names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();

    assert!(table_names.contains(&"audit_logs_rls"), "audit_logs should be a view, empty");

    // users should exist as read-only (backing table for sync)
    assert!(
        table_names.contains(&"users_rls") || table_names.contains(&"users"),
        "users table should exist for read-only sync"
    );

    // posts should exist with RLS infrastructure
    assert!(table_names.contains(&"posts_rls"), "posts_rls backing table should exist");

    // Verify views exist
    let views: Vec<TableInfo> =
        diesel::sql_query("SELECT name FROM sqlite_master WHERE type='view' ORDER BY name")
            .load(&mut conn)?;

    let view_names: Vec<&str> = views.iter().map(|v| v.name.as_str()).collect();

    // users view should exist (read-only)
    assert!(view_names.contains(&"users"), "users view should exist for read-only access");

    // posts view should exist (with RLS filtering)
    assert!(view_names.contains(&"posts"), "posts view should exist with RLS");

    let authorizer = authorize(&mut conn, "app_user");
    assert_eq!(
        denied(&authorizer, audit_logs::table.select(audit_logs::id).load::<Vec<u8>>(&mut conn)),
        "permission denied for table audit_logs"
    );
    assert_eq!(users::table.count().get_result::<i64>(&mut conn)?, 0);

    Ok(())
}

#[derive(QueryableByName, Debug)]
struct TableInfo {
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
}

#[test]
fn a_read_only_grant_permits_reads_and_denies_writes() {
    for (operation, expected) in
        &[("SELECT", Ok(1)), ("INSERT", Err(())), ("UPDATE", Err(())), ("DELETE", Err(()))]
    {
        let mut connection = setup_database().unwrap_or_else(|error| panic!("{operation} {error}"));
        let result = match *operation {
            "SELECT" => {
                seed_test_user(&mut connection)
                    .unwrap_or_else(|error| panic!("{operation} {error}"));
                users::table
                    .count()
                    .get_result::<i64>(&mut connection)
                    .map(|count| assert_eq!(count, expected.unwrap(), "{operation}"))
            }
            "INSERT" => {
                let user = UserView {
                    id: Uuid::new_v4().as_bytes().to_vec(),
                    username: "testuser".to_string(),
                    email: "test@example.com".to_string(),
                };
                diesel::insert_into(users::table).values(&user).execute(&mut connection).map(|_| ())
            }
            "UPDATE" => {
                let user = seed_test_user(&mut connection)
                    .unwrap_or_else(|error| panic!("{operation} {error}"));
                diesel::update(users::table.filter(users::id.eq(&user.id)))
                    .set(users::username.eq("newname"))
                    .execute(&mut connection)
                    .map(|_| ())
            }
            _ => {
                let user = seed_test_user(&mut connection)
                    .unwrap_or_else(|error| panic!("{operation} {error}"));
                diesel::delete(users::table.filter(users::id.eq(&user.id)))
                    .execute(&mut connection)
                    .map(|_| ())
            }
        };
        match expected {
            Ok(_) => result.unwrap_or_else(|error| panic!("{operation} {error}")),
            Err(()) => assert!(result.is_err(), "{operation} {result:?}"),
        }
    }
}

/// PostgreSQL gives a table created after `ALTER DEFAULT PRIVILEGES ... ON
/// TABLES` the privileges it names, so `app_user` reads `t` and still not
/// `before`, created earlier.
#[test]
fn default_table_privileges_reach_only_tables_created_afterwards() {
    let report = BothCatalogs::default()
        .sql(
            "CREATE ROLE app_user;\n\
             CREATE TABLE before (id INTEGER PRIMARY KEY);\n\
             ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app_user;\n\
             CREATE TABLE t (id INTEGER PRIMARY KEY);",
        )
        .expect("parse")
        .translate_with_report(
            &Pg2SqliteOptions::default()
                .with_deployment(deployment(["app_user"], []))
                .acting_as("app_user"),
        )
        .expect("translate");
    let mut connection = establish_connection();
    for statement in report.script.iter() {
        // The emitted script is the artifact under test.
        diesel::sql_query(statement.to_string())
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let authorizer = authorize(&mut connection, "app_user");
    assert_eq!(t::table.count().get_result::<i64>(&mut connection).expect("t is granted"), 0);
    assert_eq!(
        denied(&authorizer, before::table.select(before::id).load::<i32>(&mut connection)),
        "permission denied for table before"
    );
    assert!(report.warnings.iter().any(|warning| matches!(
        warning,
        TranslationWarning::LossyDrop { construct, .. } if construct == "ALTER DEFAULT PRIVILEGES"
    )));
}
