//! Parity for `SECURITY DEFINER` helpers returning the elements of a set a
//! request setting holds: `uuid` elements joined by `,`, `uuid` elements
//! packed as a JSON array, and text elements joined by `~~` beside the rows
//! of a table. Policies read each helper in a membership test and where a
//! table goes, and both engines keep the same documents for a setting left
//! unset, sent empty, and holding elements in either case.

extern crate alloc;

use alloc::sync::Arc;
// `register_impl` takes an unwind-safe closure, which a poisoning mutex is.
use std::sync::Mutex;

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};
use rosetta_uuid::Uuid;
use sql_traits::structs::SetPacking;

use super::harness::apply_with_seed;
use crate::helpers::{
    catalogs::on_server,
    deployment::{delimited, deployment, set},
    postgres as postgres_harness,
};

const OWNER: &str = "CREATE ROLE set_owner NOLOGIN BYPASSRLS;";

/// [`OWNER`] for PostgreSQL, where roles outlive the database a case makes.
const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE set_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object THEN NULL; END $$;";

const SCHEMA: &str = "
CREATE TABLE docs (id TEXT PRIMARY KEY, link_id UUID, public BOOLEAN NOT NULL);

CREATE SCHEMA authz;

CREATE FUNCTION authz.listed_links() RETURNS SETOF UUID
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT unnest(string_to_array(current_setting('app.listed_links', true), ',')::uuid[])
$$;

CREATE FUNCTION authz.sent_links() RETURNS SETOF UUID
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT jsonb_array_elements_text(NULLIF(current_setting('app.sent_links', true), '')::jsonb)::uuid
$$;

CREATE FUNCTION authz.open_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT d.id FROM public.docs d WHERE d.public
  UNION SELECT unnest(string_to_array(current_setting('app.named_docs', true), '~~'))
$$;

ALTER FUNCTION authz.listed_links() OWNER TO set_owner;
ALTER FUNCTION authz.sent_links() OWNER TO set_owner;
ALTER FUNCTION authz.open_docs() OWNER TO set_owner;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA authz FROM PUBLIC;
GRANT USAGE ON SCHEMA authz TO set_owner;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO set_owner;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO set_owner;

ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
";

/// The reader role's rights on PostgreSQL, which the cluster creates.
const PG_READER_GRANTS: &str = "
GRANT SELECT ON docs TO app;
GRANT USAGE ON SCHEMA authz TO app;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO app;
";

/// Each policy over `docs`.
const CASES: [(&str, &str); 5] = [
    ("elements joined by a comma", "link_id IN (SELECT authz.listed_links())"),
    (
        "elements joined by a comma where a table goes",
        "link_id IN (SELECT * FROM authz.listed_links())",
    ),
    ("elements of a JSON array", "link_id IN (SELECT authz.sent_links())"),
    (
        "elements of a JSON array where a table goes",
        "link_id IN (SELECT sent FROM authz.sent_links() AS sent)",
    ),
    ("elements beside a table's rows", "id IN (SELECT authz.open_docs())"),
];

const L1: &str = "00000000-0000-4000-8000-0000000000b1";
const L2: &str = "00000000-0000-4000-8000-0000000000b2";
const L3: &str = "00000000-0000-4000-8000-0000000000b3";

/// What a request carries, `None` for a setting it leaves unset.
#[derive(Debug, Clone, Copy)]
struct Request {
    listed: Option<&'static str>,
    sent: Option<&'static str>,
    named: Option<&'static str>,
}

/// The requests in the order both engines serve them. A PostgreSQL session
/// holds a custom setting unset only until it is first set, so the request
/// leaving every setting unset comes first.
const REQUESTS: [Request; 5] = [
    Request { listed: None, sent: None, named: None },
    Request { listed: Some(""), sent: Some(""), named: Some("") },
    Request {
        listed: Some("00000000-0000-4000-8000-0000000000b1"),
        sent: Some("[\"00000000-0000-4000-8000-0000000000b1\"]"),
        named: Some("d2"),
    },
    Request {
        listed: Some("00000000-0000-4000-8000-0000000000b1,00000000-0000-4000-8000-0000000000B2"),
        sent: Some(
            "[\"00000000-0000-4000-8000-0000000000B2\", \"00000000-0000-4000-8000-0000000000b3\"]",
        ),
        named: Some("d2~~d4"),
    },
    Request {
        listed: Some("00000000-0000-4000-8000-0000000000b9"),
        sent: Some("[]"),
        named: Some("d9~~"),
    },
];

/// `(id, link, public)`.
type Doc = (&'static str, Option<&'static str>, bool);

const DOCS: [Doc; 5] = [
    ("d1", Some(L1), false),
    ("d2", Some(L2), false),
    ("d3", None, true),
    ("d4", Some(L3), false),
    ("d5", None, false),
];

mod schema {
    /// Declares `docs` under `$docs`.
    macro_rules! docs {
        ($docs:ident) => {
            diesel::table! {
                use diesel::sql_types::*;
                use rosetta_uuid::diesel_impls::Uuid;
                $docs (id) {
                    id -> Text,
                    link_id -> Nullable<Uuid>,
                    public -> Bool,
                }
            }
        };
    }

    pub mod source {
        docs!(docs);
    }

    pub mod replica {
        docs!(docs_rls);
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
    /// The replica's stand-in for `current_setting('app.listed_links', true)`.
    fn app_listed_links() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.sent_links', true)`.
    fn app_sent_links() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.named_docs', true)`.
    fn app_named_docs() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

/// Seeds the rows through the path that bypasses the policy, the table owner
/// on PostgreSQL and the backing table on SQLite.
macro_rules! seed {
    ($connection:expr, $schema:ident, $docs:ident) => {{
        use schema::$schema::$docs as docs;
        let uuid = |text: &str| text.parse::<Uuid>().expect("a uuid");
        for (id, link, public) in DOCS {
            diesel::insert_into(docs::table)
                .values((
                    docs::id.eq(id),
                    docs::link_id.eq(link.map(uuid)),
                    docs::public.eq(public),
                ))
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
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.listed_links", "app_listed_links"))
        .with_session_variable(SessionVariableMapping::new("app.sent_links", "app_sent_links"))
        .with_session_variable(SessionVariableMapping::new("app.named_docs", "app_named_docs"))
        .with_deployment(deployment(
            ["app"],
            [
                set("app.listed_links", "uuid", SetPacking::Delimited(",".into())),
                set("app.sent_links", "uuid", SetPacking::JsonArray),
                delimited("app.named_docs", "~~"),
            ],
        ))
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
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE app").execute(connection.connection()).expect("set role app");
    connection
}

/// The replica, whose settings read what `request` holds.
fn sqlite(predicate: &str, request: &Arc<Mutex<Request>>) -> SqliteConnection {
    let batch =
        Pg2Sqlite::default().sql(&format!("{OWNER}{SCHEMA}{}", policy(predicate))).expect("parse");
    let translated = on_server(&batch, |server| server.translate(&options()))
        .unwrap_or_else(|error| panic!("pg2sqlite refused {predicate}: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    let read = |pick: fn(&Request) -> Option<&'static str>| {
        let request = Arc::clone(request);
        move || pick(&request.lock().expect("the request lock")).map(str::to_owned)
    };
    app_listed_links_utils::register_impl(&mut connection, read(|request| request.listed))
        .expect("register app_listed_links");
    app_sent_links_utils::register_impl(&mut connection, read(|request| request.sent))
        .expect("register app_sent_links");
    app_named_docs_utils::register_impl(&mut connection, read(|request| request.named))
        .expect("register app_named_docs");
    apply_with_seed(&mut connection, &translated.into_vec(), |connection| {
        seed!(connection, replica, docs_rls);
    });
    connection
}

fn send(connection: &mut PgConnection, request: Request) {
    for (name, value) in [
        ("app.listed_links", request.listed),
        ("app.sent_links", request.sent),
        ("app.named_docs", request.named),
    ] {
        let Some(value) = value else { continue };
        diesel::select(set_config(name, value, false))
            .execute(connection)
            .unwrap_or_else(|error| panic!("set {name}: {error}"));
    }
}

#[test]
fn a_helper_returning_a_settings_elements_keeps_the_rows_postgresql_keeps() {
    for (case, predicate) in CASES {
        let mut source = postgres(predicate);
        let current = Arc::new(Mutex::new(REQUESTS[0]));
        let mut replica = sqlite(predicate, &current);
        let (mut kept_any, mut dropped_any) = (false, false);
        for request in REQUESTS {
            send(source.connection(), request);
            *current.lock().expect("the request lock") = request;
            let expected = visible(source.connection());
            kept_any |= !expected.is_empty();
            dropped_any |= expected.len() < DOCS.len();
            assert_eq!(visible(&mut replica), expected, "{case} under {request:?}");
        }
        assert!(kept_any && dropped_any, "{case} keeps every row or none, which measures nothing");
    }
}
