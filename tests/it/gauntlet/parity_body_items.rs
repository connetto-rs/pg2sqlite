//! Parity for `SECURITY DEFINER` helpers reading their set from the items of
//! their body's `WITH`, the shape of connetto-schema's `authz.resources_with`.
//! One item is read by several others, one is excluded from another, one is
//! compared with two columns of a table, and the last reads one that reads
//! another, so a replica copying an item per reader or reading items out of
//! order keeps rows PostgreSQL does not.

extern crate alloc;

use alloc::sync::Arc;
// `register_impl` takes an unwind-safe closure, which a poisoning mutex is.
use std::sync::Mutex;

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping};
use sql_traits::structs::{Deployment, SessionSetting, SettingValue};
use sqlparser::ast::DataType;

use super::harness::apply_with_seed;
use crate::helpers::postgres as postgres_harness;

const OWNER: &str = "CREATE ROLE body_items_owner NOLOGIN BYPASSRLS;";

const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE body_items_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object THEN NULL; END $$;";

const SCHEMA: &str = "
CREATE TABLE resources (
  id TEXT PRIMARY KEY, org_id TEXT NOT NULL REFERENCES resources (id), kind TEXT NOT NULL,
  user_id TEXT, parent_id TEXT REFERENCES resources (id)
);
CREATE TABLE grants (
  resource_id TEXT NOT NULL REFERENCES resources (id), user_id TEXT NOT NULL,
  PRIMARY KEY (resource_id, user_id)
);

CREATE FUNCTION public.visible() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  WITH orgs AS MATERIALIZED (
    SELECT resource.org_id FROM public.resources resource
    WHERE resource.kind = 'organization' AND resource.user_id = current_setting('app.user_id', true)
  )
  SELECT resource.id FROM orgs JOIN public.resources resource ON resource.org_id = orgs.org_id
$$;

CREATE FUNCTION public.reachable() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  WITH granted AS MATERIALIZED (
    SELECT grant_row.resource_id FROM public.grants grant_row
    WHERE grant_row.user_id = current_setting('app.user_id', true)
  ), orgs AS MATERIALIZED (
    SELECT resource.org_id FROM public.resources resource
    WHERE resource.kind = 'organization' AND resource.id IN (SELECT * FROM granted)
  ), containers AS MATERIALIZED (
    SELECT resource.id FROM public.resources resource
    WHERE resource.id IN (SELECT * FROM granted) AND resource.kind = 'folder'
      AND NOT (resource.org_id IN (SELECT * FROM orgs))
  ), residual AS (
    SELECT * FROM containers
    UNION
    SELECT child.id FROM public.resources child WHERE child.parent_id IN (SELECT * FROM containers)
  )
  SELECT resource.id FROM orgs JOIN public.resources resource ON resource.org_id = orgs.org_id
  UNION
  SELECT resource.id FROM residual JOIN public.resources resource ON resource.id = residual.id
  UNION
  SELECT resource.id FROM public.resources resource WHERE resource.parent_id IN (SELECT * FROM orgs)
$$;

ALTER FUNCTION public.visible() OWNER TO body_items_owner;
ALTER FUNCTION public.reachable() OWNER TO body_items_owner;
GRANT SELECT ON resources, grants TO body_items_owner;

ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
";

/// The reader role's rights on PostgreSQL, which the cluster creates.
const PG_READER_GRANTS: &str = "
GRANT SELECT ON resources TO app;
GRANT EXECUTE ON FUNCTION public.visible(), public.reachable() TO app;
";

const CASES: [(&str, &str); 2] = [
    ("one item joined", "id IN (SELECT public.visible())"),
    ("items read by items", "id IN (SELECT public.reachable())"),
];

/// The callers each case reads as, `''` standing for none.
const CALLERS: [&str; 5] = ["u1", "u2", "u3", "", "zed"];

/// `(id, org_id, kind, user_id, parent_id)`.
type Resource =
    (&'static str, &'static str, &'static str, Option<&'static str>, Option<&'static str>);

const RESOURCES: [Resource; 12] = [
    ("o1", "o1", "organization", Some("u1"), None),
    ("d1", "o1", "document", None, None),
    ("f6", "o1", "folder", None, None),
    ("o2", "o2", "organization", Some("u2"), None),
    ("d2", "o2", "document", None, None),
    ("d8", "o2", "document", None, Some("o1")),
    ("o3", "o3", "organization", None, None),
    ("f3", "o3", "folder", None, None),
    ("f4", "o3", "folder", None, Some("f3")),
    ("d4", "o3", "document", None, Some("f4")),
    ("d5", "o3", "document", None, None),
    ("f7", "o3", "folder", None, Some("d5")),
];
const GRANTS: [(&str, &str); 5] =
    [("o1", "u1"), ("f6", "u1"), ("f3", "u2"), ("f6", "u2"), ("d5", "u3")];

mod schema {
    /// Declares the tables, `resources` under `$resources`.
    macro_rules! tables {
        ($resources:ident) => {
            diesel::table! {
                $resources (id) {
                    id -> Text,
                    org_id -> Text,
                    kind -> Text,
                    user_id -> Nullable<Text>,
                    parent_id -> Nullable<Text>,
                }
            }
            diesel::table! { grants (resource_id, user_id) { resource_id -> Text, user_id -> Text, } }
        };
    }

    pub mod source {
        tables!(resources);
    }

    pub mod replica {
        tables!(resources_rls);
    }
}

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

/// Seeds the rows through the path that bypasses the policy, the table owner
/// on PostgreSQL and the backing table on SQLite.
macro_rules! seed {
    ($connection:expr, $schema:ident, $resources:ident) => {{
        use schema::$schema::{grants, $resources as resources};
        for (id, org_id, kind, user_id, parent_id) in RESOURCES {
            diesel::insert_into(resources::table)
                .values((
                    resources::id.eq(id),
                    resources::org_id.eq(org_id),
                    resources::kind.eq(kind),
                    resources::user_id.eq(user_id),
                    resources::parent_id.eq(parent_id),
                ))
                .execute($connection)
                .expect("seed resources");
        }
        for (resource_id, user_id) in GRANTS {
            diesel::insert_into(grants::table)
                .values((grants::resource_id.eq(resource_id), grants::user_id.eq(user_id)))
                .execute($connection)
                .expect("seed grants");
        }
    }};
}

/// The resources a connection's reader sees, in order.
fn visible<C>(connection: &mut C) -> Vec<String>
where
    C: diesel::Connection,
    String: diesel::deserialize::FromSqlRow<diesel::sql_types::Text, C::Backend>,
    for<'q> diesel::dsl::Order<
        diesel::dsl::Select<schema::source::resources::table, schema::source::resources::id>,
        schema::source::resources::id,
    >: diesel::query_dsl::LoadQuery<'q, C, String>,
{
    use schema::source::resources;
    resources::table
        .select(resources::id)
        .order(resources::id)
        .load::<String>(connection)
        .expect("read resources")
}

fn options() -> Pg2SqliteOptions {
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

fn policy(predicate: &str) -> String {
    format!("CREATE POLICY resources_read ON resources FOR SELECT USING ({predicate});")
}

fn postgres(predicate: &str) -> PgConnection {
    let mut connection = postgres_harness::fresh_database();
    for script in [PG_OWNER, SCHEMA, PG_READER_GRANTS, &policy(predicate)] {
        postgres_harness::apply(&mut connection, script)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the document: {error}"));
    }
    seed!(&mut connection, source, resources);
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE app").execute(&mut connection).expect("set role app");
    connection
}

/// The replica, whose `app.user_id` reads `caller`.
fn sqlite(predicate: &str, caller: &Arc<Mutex<&'static str>>) -> SqliteConnection {
    let translated = Pg2Sqlite::default()
        .sql(&format!("{OWNER}{SCHEMA}{}", policy(predicate)))
        .expect("parse")
        .translate(&options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {predicate}: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    let read = Arc::clone(caller);
    app_user_id_utils::register_impl(&mut connection, move || {
        Some((*read.lock().expect("the caller lock")).to_owned())
    })
    .expect("register app_user_id");
    apply_with_seed(&mut connection, &translated.into_vec(), |connection| {
        seed!(connection, replica, resources_rls);
    });
    connection
}

#[test]
fn a_set_read_from_body_items_keeps_the_rows_postgresql_keeps() {
    for (case, predicate) in CASES {
        let mut source = postgres(predicate);
        let current = Arc::new(Mutex::new(postgres_harness::DEFAULT_SESSION_USER));
        let mut replica = sqlite(predicate, &current);
        assert_eq!(visible(&mut replica), visible(&mut source), "{case} before any caller");
        let mut kept_any = false;
        for caller in CALLERS {
            diesel::select(set_config("app.user_id", caller, false))
                .execute(&mut source)
                .expect("set app.user_id");
            *current.lock().expect("the caller lock") = caller;
            let expected = visible(&mut source);
            kept_any |= !expected.is_empty();
            assert_eq!(visible(&mut replica), expected, "{case} as {caller:?}");
        }
        assert!(kept_any, "{case} keeps no row for any caller, which measures nothing");
    }
}
