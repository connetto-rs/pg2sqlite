//! Synchronous write denial for read-only non-RLS tables under a session role.
//!
//! A table that is selectable but not writable and carries no RLS policy is
//! emitted as a plain table plus `BEFORE INSERT`/`UPDATE`/`DELETE` deny
//! triggers that `RAISE(ABORT)`, so interactive writes fail at the statement.
//! A configured RLS exemption bypasses only these generated guards, leaving
//! unrelated SQLite triggers active. Without an exemption, authoritative
//! changesets can disable every trigger through
//! `SQLITE_DBCONFIG_ENABLE_TRIGGER`.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::acting::ActingAs};

diesel::table! {
    /// The read-only reference table.
    orders (id) {
        /// Primary key.
        id -> Integer,
        /// Item label.
        item -> Text,
    }
}

#[derive(Insertable)]
#[diesel(table_name = orders)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct NewOrder {
    id: i32,
    item: String,
}

/// Schema with a read-only non-RLS table (`orders`), a writable non-RLS table
/// (`widgets`), and a non-selectable table (`audit_logs`).
const SCHEMA: &str = "\
CREATE ROLE app_user;
CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL);
GRANT SELECT ON orders TO app_user;
CREATE TABLE widgets (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
GRANT SELECT, INSERT, UPDATE, DELETE ON widgets TO app_user;
CREATE TABLE audit_logs (id INTEGER PRIMARY KEY, msg TEXT NOT NULL);
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(crate::helpers::deployment::deployment(["app_user"], []))
        .acting_as("app_user")
}

fn translate(schema: &str) -> Vec<String> {
    helpers::translate_pg(schema, &options()).expect("translate")
}

fn apply(schema: &str) -> SqliteConnection {
    helpers::apply_statements(&translate(schema))
}

#[test]
fn reserved_trigger_name_collision_is_rejected() {
    let schema = "\
CREATE ROLE app_user;
CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL);
GRANT SELECT ON orders TO app_user;
CREATE TABLE \"orders__readonly_insert\" (x INTEGER);
";
    let result = helpers::translate_pg(schema, &options());
    let err = result.expect_err("collision with reserved trigger name must error");
    let message = err.to_string();
    assert!(
        message.contains("orders__readonly_insert"),
        "error should name the colliding trigger, got: {message}"
    );
}

#[test]
fn custom_suffix_renames_triggers_and_dodges_collision() {
    let schema = "\
CREATE ROLE app_user;
CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL);
GRANT SELECT ON orders TO app_user;
CREATE TABLE \"orders__readonly_insert\" (x INTEGER);
";
    let opts = options().with_readonly_deny_trigger_suffix("__ro");
    let stmts =
        helpers::translate_pg(schema, &opts).expect("custom marker avoids the default collision");
    let joined = stmts.join("\n");
    for name in ["orders__ro_insert", "orders__ro_update", "orders__ro_delete"] {
        assert!(joined.contains(name), "expected trigger {name}, got:\n{joined}");
    }
    assert!(
        !joined.contains("orders__readonly_insert BEFORE"),
        "default marker must not be used, got:\n{joined}"
    );
    // Execute translated DDL to prove it is accepted by SQLite.
    // Translated DDL cannot be expressed via diesel's typed DSL.
    let mut conn = SqliteConnection::establish(":memory:").expect("connect");
    for stmt in &stmts {
        diesel::sql_query(stmt.as_str())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("translated DDL must execute: {e}\n{stmt}"));
    }
}

#[test]
fn deny_triggers_are_inert_when_disabled_and_block_when_enabled() {
    let mut conn = apply(SCHEMA);

    // With triggers disabled, the apply-path INSERT succeeds.
    conn.set_triggers_enabled(false).expect("disable triggers");
    diesel::insert_into(orders::table)
        .values(NewOrder { id: 1, item: "seed".to_owned() })
        .execute(&mut conn)
        .expect("insert succeeds while triggers disabled");

    // Re-enable triggers: interactive writes are denied again.
    conn.set_triggers_enabled(true).expect("enable triggers");

    let count: i64 = orders::table.count().get_result(&mut conn).expect("count after seed");
    assert_eq!(count, 1, "seeded row is visible via SELECT");

    assert!(
        diesel::insert_into(orders::table)
            .values(NewOrder { id: 2, item: "x".to_owned() })
            .execute(&mut conn)
            .is_err(),
        "INSERT must be denied when triggers are enabled"
    );
    assert!(
        diesel::update(orders::table.find(1)).set(orders::item.eq("x")).execute(&mut conn).is_err(),
        "UPDATE must be denied when triggers are enabled"
    );
    assert!(
        diesel::delete(orders::table.find(1)).execute(&mut conn).is_err(),
        "DELETE must be denied when triggers are enabled"
    );

    let after: i64 = orders::table.count().get_result(&mut conn).expect("count after denials");
    assert_eq!(after, 1, "denied writes must not change the table");
}
