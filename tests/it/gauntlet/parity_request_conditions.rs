//! Parity for `SECURITY DEFINER` helpers whose grant arm keeps its rows only
//! for a request whose settings meet a condition naming no column, a list of
//! `<table>:<verb>` grants the request carries, written in the arm or in a
//! scalar helper the arm calls with its own parameter. A caller kind the
//! condition holds for whatever the request sends keeps every row it reads,
//! and the other kind only those its list grants, as PostgreSQL keeps them.

extern crate alloc;

use alloc::sync::Arc;
// `register_impl` takes an unwind-safe closure, which a poisoning mutex is.
use std::sync::Mutex;

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping};
use sql_traits::structs::{Deployment, SessionSetting, SetPacking, SettingValue};
use sqlparser::ast::DataType;

use super::harness::apply_with_seed;
use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

const OWNER: &str = "CREATE ROLE request_conditions_owner NOLOGIN BYPASSRLS;";

/// [`OWNER`] for PostgreSQL, where roles outlive the database a case makes.
const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE request_conditions_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object THEN NULL; END $$;";

const SCHEMA: &str = "
CREATE TABLE docs (id TEXT PRIMARY KEY, published BOOLEAN NOT NULL);

CREATE SCHEMA authz;

CREATE FUNCTION authz.list_allows(caller_kind TEXT, table_name TEXT, verb TEXT) RETURNS BOOLEAN
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT caller_kind NOT IN ('bot', 'delegated')
    OR coalesce(
      (table_name || ':' || verb) = ANY(string_to_array(current_setting('app.bot_list', true), ',')),
      FALSE)
$$;

CREATE FUNCTION authz.listed_docs(caller_kind TEXT) RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT d.id FROM public.docs d
  WHERE d.published AND (SELECT authz.list_allows(caller_kind, 'docs', 'read'))
$$;

CREATE FUNCTION authz.granted_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT d.id FROM public.docs d
  WHERE 'docs:read' = ANY(string_to_array(current_setting('app.bot_list', true), ','))
    AND d.published
$$;

ALTER FUNCTION authz.list_allows(TEXT, TEXT, TEXT) OWNER TO request_conditions_owner;
ALTER FUNCTION authz.listed_docs(TEXT) OWNER TO request_conditions_owner;
ALTER FUNCTION authz.granted_docs() OWNER TO request_conditions_owner;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA authz FROM PUBLIC;
GRANT USAGE ON SCHEMA authz TO request_conditions_owner;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO request_conditions_owner;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO request_conditions_owner;

ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
";

/// The reader role's rights on PostgreSQL, which the cluster creates.
const PG_READER_GRANTS: &str = "
GRANT SELECT ON docs TO app;
GRANT USAGE ON SCHEMA authz TO app;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO app;
";

/// Each helper's policy over `docs`.
const CASES: [(&str, &str); 3] = [
    ("a bot reading through a scalar helper", "id IN (SELECT authz.listed_docs('bot'))"),
    ("a member reading through a scalar helper", "id IN (SELECT authz.listed_docs('member'))"),
    ("a condition written in the arm", "id IN (SELECT authz.granted_docs())"),
];

const REQUESTS: [&str; 8] = [
    "",
    "docs:read",
    "notes:read,docs:read",
    "docs:read,notes:read",
    "docs:write",
    "docs:readx",
    "docs",
    "notes:read",
];

const DOCS: [(&str, bool); 3] = [("d1", true), ("d2", true), ("d3", false)];

mod schema {
    /// Declares `docs` under `$docs`.
    macro_rules! tables {
        ($docs:ident) => {
            diesel::table! { $docs (id) { id -> Text, published -> Bool, } }
        };
    }

    pub mod source {
        tables!(docs);
    }

    pub mod replica {
        tables!(docs_rls);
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
    /// The replica's stand-in for `current_setting('app.bot_list', true)`.
    fn app_bot_list() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

/// Seeds the rows through the path that bypasses the policy, the table owner
/// on PostgreSQL and the backing table on SQLite.
macro_rules! seed {
    ($connection:expr, $schema:ident, $docs:ident) => {{
        use schema::$schema::$docs as docs;
        for (id, published) in DOCS {
            diesel::insert_into(docs::table)
                .values((docs::id.eq(id), docs::published.eq(published)))
                .execute($connection)
                .expect("seed docs");
        }
    }};
}

/// The docs a connection's reader sees, in order.
fn visible<C>(connection: &mut C) -> Vec<String>
where
    C: diesel::Connection,
    String: diesel::deserialize::FromSqlRow<diesel::sql_types::Text, C::Backend>,
    for<'q> diesel::dsl::Order<
        diesel::dsl::Select<schema::source::docs::table, schema::source::docs::id>,
        schema::source::docs::id,
    >: diesel::query_dsl::LoadQuery<'q, C, String>,
{
    use schema::source::docs;
    docs::table.select(docs::id).order(docs::id).load(connection).expect("read docs")
}

fn options() -> Pg2SqliteOptions {
    let bot_list = SessionSetting::value(
        "app.bot_list",
        SettingValue::Set { element: DataType::Text, packing: SetPacking::Delimited(",".into()) },
    )
    .expect("a custom setting name")
    .may_be_unset();
    let deployment =
        Deployment::new("authenticator", ["app"], [bot_list]).expect("a valid deployment");
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.bot_list", "app_bot_list"))
        .with_deployment(deployment)
}

fn policy(predicate: &str) -> String {
    format!("CREATE POLICY docs_read ON docs FOR SELECT USING ({predicate});")
}

fn postgres(predicate: &str) -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database();
    for script in [PG_OWNER, SCHEMA, PG_READER_GRANTS, &policy(predicate)] {
        postgres_harness::apply(connection.connection(), script)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the document: {error}"));
    }
    seed!(connection.connection(), source, docs);
    diesel::select(set_config("role", "app", false))
        .execute(connection.connection())
        .expect("set role app");
    connection
}

/// The replica, whose `app.bot_list` reads what `request` holds, `None` for
/// a session that never set it.
fn sqlite(predicate: &str, request: &Arc<Mutex<Option<&'static str>>>) -> SqliteConnection {
    let translated = BothCatalogs::default()
        .sql(&format!("{OWNER}{SCHEMA}{}", policy(predicate)))
        .expect("parse")
        .translate(&options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {predicate}: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    let request = Arc::clone(request);
    app_bot_list_utils::register_impl(&mut connection, move || {
        request.lock().expect("the request lock").map(str::to_owned)
    })
    .expect("register app_bot_list");
    apply_with_seed(&mut connection, &translated.into_vec(), |connection| {
        seed!(connection, replica, docs_rls);
    });
    connection
}

#[test]
fn a_request_condition_keeps_the_rows_postgresql_keeps() {
    for (case, predicate) in CASES {
        let mut source = postgres(predicate);
        let current = Arc::new(Mutex::new(None));
        let mut replica = sqlite(predicate, &current);
        let mut answers = vec![visible(source.connection())];
        assert_eq!(visible(&mut replica), answers[0], "{case} before any request");
        for request in REQUESTS {
            diesel::select(set_config("app.bot_list", request, false))
                .execute(source.connection())
                .unwrap_or_else(|error| panic!("set app.bot_list: {error}"));
            *current.lock().expect("the request lock") = Some(request);
            let expected = visible(source.connection());
            assert_eq!(visible(&mut replica), expected, "{case} under {request:?}");
            answers.push(expected);
        }
        assert!(
            answers.iter().any(|answer| !answer.is_empty()),
            "{case} keeps no row under any request, which measures nothing"
        );
    }
}
