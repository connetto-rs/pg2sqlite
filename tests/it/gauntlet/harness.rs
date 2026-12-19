//! The shared PostgreSQL harness works, so the gauntlets built on it start
//! from a known-good base.

extern crate alloc;

use alloc::sync::Arc;
// `register_impl` takes an unwind-safe closure, which a poisoning mutex is.
use std::sync::Mutex;

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};
use postgres_harness::{FIXTURES, apply, fixture_source, fresh_database, read_every_table};
use sql_traits::structs::{Deployment, RowField, SessionSetting, SettingValue};
use sqlparser::ast::{DataType, Statement};

use crate::helpers::postgres as postgres_harness;

/// The caller a replica's `app_user_id` reads, `''` standing for none.
pub type Caller = Arc<Mutex<&'static str>>;

#[declare_sql_function]
extern "SQL" {
    /// PostgreSQL's `set_config`, which sets `name` to `value` for the session.
    fn set_config(
        name: diesel::sql_types::Text,
        value: diesel::sql_types::Text,
        is_local: diesel::sql_types::Bool,
    ) -> diesel::sql_types::Text;
    /// The replica's stand-in for `current_setting('app.user_id', true)`.
    fn app_user_id() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

/// The options of a replica whose `app.link_ids` setting, read through
/// `app_link_ids`, holds a set of share links, each a namespace and an `id`,
/// both `uuid` stored as their 16 bytes.
pub fn link_set_options() -> Pg2SqliteOptions {
    let field = |name: &str| RowField { name: name.into(), data_type: DataType::Uuid };
    let links = SessionSetting::value(
        "app.link_ids",
        SettingValue::RowSet { fields: vec![field("namespace_id"), field("id")] },
    )
    .expect("a custom setting name")
    .may_be_unset();
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.link_ids", "app_link_ids"))
        .with_deployment(
            Deployment::new("authenticator", ["app"], [links]).expect("a valid deployment"),
        )
}

/// Executes every statement of `statements` on `connection`, panicking with
/// the statement when SQLite refuses it.
///
/// The statements are the translator's own output, which the typed query
/// builder cannot express.
pub fn execute_ddl(connection: &mut SqliteConnection, statements: &[Statement]) {
    for statement in statements {
        diesel::sql_query(statement.to_string())
            .execute(connection)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
}

/// Applies the non-trigger statements of `statements` on `connection`, runs
/// `seed`, then applies the triggers. The seed sits between them, the
/// counterpart of the bypassing load that lands after the schema on
/// PostgreSQL and before the triggers guard it.
pub fn apply_with_seed(
    connection: &mut SqliteConnection,
    statements: &[Statement],
    seed: impl FnOnce(&mut SqliteConnection),
) {
    let (triggers, base): (Vec<_>, Vec<_>) =
        statements.iter().map(ToString::to_string).partition(|s| s.starts_with("CREATE TRIGGER"));
    // Translated DDL is runtime text no typed DSL carries.
    for statement in &base {
        diesel::sql_query(statement)
            .execute(connection)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    seed(connection);
    for statement in &triggers {
        diesel::sql_query(statement)
            .execute(connection)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
}

/// Options for a deployment whose `app` reader acts for the caller
/// `app.user_id` names, which the replica reads through `app_user_id`.
pub fn caller_options() -> Pg2SqliteOptions {
    let caller = SessionSetting::value("app.user_id", SettingValue::Caller(DataType::Text))
        .expect("a custom setting name")
        .may_be_unset();
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.user_id", "app_user_id"))
        .with_deployment(
            Deployment::new("authenticator", ["app"], [caller]).expect("a valid deployment"),
        )
}

/// The replica of `document` under [`caller_options`], seeded by `seed`,
/// whose `app.user_id` reads `caller`.
pub fn caller_replica(
    document: &str,
    caller: &Caller,
    seed: impl FnOnce(&mut SqliteConnection),
) -> SqliteConnection {
    let translated = Pg2Sqlite::default()
        .sql(document)
        .expect("parse")
        .translate(&caller_options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused the document: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    let read = Arc::clone(caller);
    app_user_id_utils::register_impl(&mut connection, move || {
        Some((*read.lock().expect("the caller lock")).to_owned())
    })
    .expect("register app_user_id");
    apply_with_seed(&mut connection, &translated.into_vec(), seed);
    connection
}

/// Asserts that under each of `cases`, a `(name, predicate)`, the replica
/// keeps the rows PostgreSQL keeps before any caller and as each of
/// `callers`, and that some caller keeps a row.
pub fn assert_caller_parity(
    cases: &[(&str, &str)],
    callers: &[&'static str],
    source: impl Fn(&str) -> PgConnection,
    replica: impl Fn(&str, &Caller) -> SqliteConnection,
    read_source: impl Fn(&mut PgConnection) -> Vec<String>,
    read_replica: impl Fn(&mut SqliteConnection) -> Vec<String>,
) {
    for (case, predicate) in cases {
        let mut source = source(predicate);
        let current = Arc::new(Mutex::new(postgres_harness::DEFAULT_SESSION_USER));
        let mut replica = replica(predicate, &current);
        assert_eq!(
            read_replica(&mut replica),
            read_source(&mut source),
            "{case} before any caller"
        );
        let mut kept_any = false;
        for caller in callers {
            diesel::select(set_config("app.user_id", caller, false))
                .execute(&mut source)
                .expect("set app.user_id");
            *current.lock().expect("the caller lock") = caller;
            let expected = read_source(&mut source);
            kept_any |= !expected.is_empty();
            assert_eq!(read_replica(&mut replica), expected, "{case} as {caller:?}");
        }
        assert!(kept_any, "{case} keeps no row for any caller, which measures nothing");
    }
}

/// One fixture that needs a session variable, one that needs a role the
/// prelude creates, and one that composes on another. Between them they cover
/// everything the harness has to supply.
#[test]
fn the_harness_supplies_what_the_fixtures_assume() {
    for name in ["rls_basic.sql", "rls_all_policy.sql", "rls_grants.sql"] {
        let fixture = FIXTURES
            .iter()
            .find(|candidate| candidate.name == name)
            .unwrap_or_else(|| panic!("{name} is not in the inventory"));

        let mut connection = fresh_database();
        apply(&mut connection, &fixture_source(fixture))
            .unwrap_or_else(|error| panic!("{name} did not apply: {error}"));
        read_every_table(&mut connection, "app")
            .unwrap_or_else(|error| panic!("{name} applied but could not be read: {error}"));
    }
}
