//! A write the acting role lacks a privilege for, refused whatever rows it
//! would match.
//!
//! PostgreSQL checks every privilege a statement needs before reading a row:
//! the command on the table or view it names, the columns it assigns or
//! inserts, and down an owner-rights view the owner's privileges on the
//! relation the view writes. The replica's row triggers never fire for a
//! statement matching no row, so a translated statement is refused at
//! translation, and with an RLS exemption function, as a statement run as
//! written is, by the SQLite authorizer the translation records. The answers
//! are PostgreSQL 18's for the same script.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use diesel::{
    connection::SimpleConnection,
    prelude::*,
    sqlite::{AuthorizerContext, AuthorizerDecision},
};
use pg2sqlite::prelude::{Error, Pg2Sqlite, Pg2SqliteOptions, postgres_error};
use pg2sqlite_runtime::statement_refusals::{Authorizer, TABLE};
use sql_traits::structs::ParserDB;
use sqlstate::pg;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs, deployment::deployment};

diesel::define_sql_function! {
    /// Whether the statement applies the server's rows past the guards.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

const SCHEMA: &str = "
CREATE ROLE app;
CREATE ROLE view_owner;
CREATE ROLE outer_owner;
CREATE TABLE items (id INT PRIMARY KEY, parent_id INT, shown BOOLEAN NOT NULL DEFAULT true);
GRANT SELECT, UPDATE (parent_id) ON items TO app, view_owner;
CREATE VIEW item_view WITH (security_barrier = true) AS SELECT id, parent_id FROM items WHERE shown;
ALTER VIEW item_view OWNER TO view_owner;
GRANT SELECT, UPDATE (parent_id), DELETE ON item_view TO app;
CREATE VIEW listed WITH (security_barrier = true) AS SELECT id FROM items WHERE shown;
ALTER VIEW listed OWNER TO view_owner;
GRANT SELECT ON listed TO app;
CREATE VIEW invoker_view WITH (security_invoker = true) AS SELECT id, parent_id FROM items;
GRANT SELECT, INSERT, UPDATE, DELETE ON invoker_view TO app;
CREATE VIEW outer_view AS SELECT id, parent_id FROM item_view;
ALTER VIEW outer_view OWNER TO outer_owner;
GRANT SELECT, UPDATE ON item_view TO outer_owner;
GRANT SELECT, UPDATE, DELETE ON outer_view TO app;
";

fn schema() -> ParserDB {
    Pg2Sqlite::default().sql(SCHEMA).unwrap().build_schema().unwrap()
}

fn as_app() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment(["app"], []))
        .acting_as("app")
}

/// `sql` translated against [`SCHEMA`] as `options` translate it.
fn translate(sql: &str, options: &Pg2SqliteOptions) -> Result<(), Error> {
    Pg2Sqlite::default().sql(sql).unwrap().translate_to_sql_with_schema(&schema(), options)?;
    Ok(())
}

/// Asserts that `statement`, translated as `app`, is refused with
/// `permission denied for <relation>`.
fn assert_denied(statement: &str, relation: &str) {
    let error = translate(statement, &as_app())
        .expect_err(&format!("`{statement}` translated where PostgreSQL refuses it"));
    let refused = error.postgres_error().unwrap_or_else(|| panic!("`{statement}`: {error}"));
    assert_eq!(
        (refused.sqlstate(), refused.message()),
        (pg::INSUFFICIENT_PRIVILEGE, format!("permission denied for {relation}").as_str()),
        "`{statement}`"
    );
}

fn assert_translates(statement: &str) {
    translate(statement, &as_app()).unwrap_or_else(|error| panic!("`{statement}`: {error}"));
}

#[test]
fn writes_check_command_and_column_privileges_before_rows() {
    for (statement, refused_relation) in &[
        ("DELETE FROM items WHERE false", Some("table items")),
        ("UPDATE items SET id = 3 WHERE false", Some("table items")),
        ("INSERT INTO items (id) SELECT 3 WHERE false", Some("table items")),
        ("INSERT INTO items DEFAULT VALUES", Some("table items")),
        ("UPDATE items SET parent_id = 2 WHERE false", None),
        ("DELETE FROM listed WHERE id = 1", Some("view listed")),
        ("DELETE FROM listed WHERE id = 3", Some("view listed")),
        ("DELETE FROM listed WHERE false", Some("view listed")),
        ("UPDATE item_view SET id = 3 WHERE false", Some("view item_view")),
        ("INSERT INTO item_view (id) SELECT 3 WHERE false", Some("view item_view")),
        ("UPDATE item_view SET parent_id = 2 WHERE id = 3", None),
        ("DELETE FROM item_view WHERE id = 3", Some("table items")),
        ("DELETE FROM outer_view WHERE false", Some("view item_view")),
        ("UPDATE outer_view SET parent_id = 2 WHERE false", None),
        ("DELETE FROM invoker_view WHERE false", Some("table items")),
        ("INSERT INTO invoker_view (id) VALUES (3)", Some("table items")),
        ("UPDATE invoker_view SET parent_id = 2 WHERE false", None),
    ] {
        match refused_relation {
            Some(relation) => assert_denied(statement, relation),
            None => assert_translates(statement),
        }
    }
}

fn exempting() -> Pg2SqliteOptions {
    as_app().with_rls_exemption_function("write_is_exempt")
}

/// The replica `options` translate `sql` into on a connection `prepare` set
/// up, with one shown item loaded under the exemption, with the switch
/// turning it on and off, off once loaded, and the authorizer the
/// translation recorded installed.
fn replica_of(
    sql: &str,
    options: &Pg2SqliteOptions,
    prepare: &str,
) -> (SqliteConnection, Arc<AtomicBool>, Authorizer) {
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    connection.batch_execute(prepare).unwrap();
    let exempt = Arc::new(AtomicBool::new(true));
    let state = Arc::clone(&exempt);
    write_is_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        state.load(Ordering::Relaxed)
    })
    .unwrap();
    let script = BothCatalogs::default().sql(sql).unwrap().translate_to_sql(options).unwrap();
    connection.batch_execute(&script.into_vec().join(";\n")).unwrap();
    diesel::insert_into(items::table).values(items::id.eq(1)).execute(&mut connection).unwrap();
    exempt.store(false, Ordering::Relaxed);
    let authorizer = Authorizer::load(&mut connection, "app").unwrap();
    authorizer.install(&mut connection);
    (connection, exempt, authorizer)
}

/// The replica of [`SCHEMA`] as [`replica_of`] loads it.
fn authorized_replica() -> (SqliteConnection, Arc<AtomicBool>, Authorizer) {
    replica_of(SCHEMA, &exempting(), "")
}

/// Asserts that `statement`, run on `connection` as written, is refused with
/// `permission denied for <relation>` before any row.
fn assert_refused(
    connection: &mut SqliteConnection,
    authorizer: &Authorizer,
    statement: &str,
    relation: &str,
) {
    let error = connection
        .batch_execute(statement)
        .expect_err(&format!("`{statement}` ran where PostgreSQL refuses it"));
    let message = authorizer.refusal(&error).unwrap_or_else(|| panic!("`{statement}`: {error}"));
    let refused = postgres_error(&message).unwrap_or_else(|| panic!("`{statement}`: {message}"));
    assert_eq!(
        (refused.sqlstate(), refused.message()),
        (pg::INSUFFICIENT_PRIVILEGE, format!("permission denied for {relation}").as_str()),
        "`{statement}`"
    );
}

#[test]
fn a_write_run_as_written_is_refused_whatever_rows_it_matches() {
    let (mut connection, _, authorizer) = authorized_replica();
    for (statement, relation) in [
        ("DELETE FROM listed WHERE false", "view listed"),
        ("DELETE FROM listed WHERE id = 1", "view listed"),
        ("DELETE FROM item_view WHERE id = 3", "table items"),
        ("UPDATE item_view SET id = 3 WHERE false", "view item_view"),
        ("UPDATE items SET id = 3 WHERE false", "table items"),
        ("DELETE FROM items WHERE false", "table items"),
        ("INSERT INTO items (id) SELECT 3 WHERE false", "table items"),
        ("DELETE FROM outer_view WHERE false", "view item_view"),
    ] {
        assert_refused(&mut connection, &authorizer, statement, relation);
    }
}

diesel::table! {
    items (id) {
        id -> Integer,
        parent_id -> Nullable<Integer>,
    }
}

/// A deployment applies the server's rows with the authorizer removed and
/// the exemption on, and the authorizer judges the next statement again.
#[test]
fn the_deployments_own_writes_run_with_the_authorizer_removed() {
    let (mut connection, exempt, authorizer) = authorized_replica();
    connection.remove_authorizer();
    exempt.store(true, Ordering::Relaxed);
    diesel::insert_into(items::table)
        .values((items::id.eq(2), items::parent_id.eq(1)))
        .execute(&mut connection)
        .unwrap();
    diesel::delete(items::table.filter(items::id.eq(2))).execute(&mut connection).unwrap();
    exempt.store(false, Ordering::Relaxed);
    authorizer.install(&mut connection);
    assert_refused(&mut connection, &authorizer, "DELETE FROM items WHERE false", "table items");
}

/// A connection's own authorizer judging each statement through
/// `Authorizer::decide` refuses what `install` refuses, with PostgreSQL's
/// message, and a statement it denies itself carries no refusal.
#[test]
fn a_connections_own_authorizer_judges_through_decide() {
    let (mut connection, _, authorizer) = authorized_replica();
    let authorizer = Arc::new(authorizer);
    let judge = Arc::clone(&authorizer);
    connection.on_authorize(move |context| {
        match context {
            AuthorizerContext::Pragma(_) => AuthorizerDecision::Deny,
            _ => judge.decide(&context),
        }
    });
    assert_refused(&mut connection, &authorizer, "DELETE FROM listed WHERE false", "view listed");
    connection.batch_execute("UPDATE item_view SET parent_id = 2 WHERE id = 1").unwrap();
    let error = connection.batch_execute("PRAGMA user_version").unwrap_err();
    assert_eq!(authorizer.refusal(&error), None);
}

/// A session's own `TEMP` table shadowing a relation is the session's to
/// write, as PostgreSQL's `pg_temp` table is.
#[test]
fn a_temp_table_shadowing_a_relation_is_written() {
    let (mut connection, _, _) = authorized_replica();
    connection
        .batch_execute(
            "CREATE TEMP TABLE items (id INTEGER, parent_id INTEGER); \
             INSERT INTO items (id) VALUES (3); UPDATE items SET id = 4; DELETE FROM items",
        )
        .unwrap();
}

/// A schema change the script rolls back leaves the record of the changes
/// it keeps.
#[test]
fn the_record_outlives_a_rolled_back_change() {
    let (mut connection, _, authorizer) = replica_of(
        &format!("{SCHEMA} BEGIN; GRANT DELETE ON listed TO app; ROLLBACK;"),
        &exempting(),
        "",
    );
    assert_refused(&mut connection, &authorizer, "DELETE FROM listed WHERE false", "view listed");
}

/// The record's table is the translation's own, so a source table of its
/// name is refused rather than emptied.
#[test]
fn a_source_table_named_as_the_record_is_refused() {
    let error = BothCatalogs::default()
        .sql(&format!("{SCHEMA} CREATE TABLE {TABLE} (id INT); GRANT SELECT ON {TABLE} TO app;"))
        .unwrap()
        .translate_to_sql(&as_app())
        .expect_err("a source table taking the record's name translated");
    let Error::EmittedNameCollision { name, .. } = error else {
        panic!("expected a name collision, got {error}");
    };
    assert_eq!(name, TABLE);
}
