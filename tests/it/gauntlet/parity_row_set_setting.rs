//! Parity for a request setting holding a set of rows, a JSON array of
//! objects each naming a share link by its namespace and its `id`, both
//! `uuid` stored as their 16 bytes. A `SECURITY DEFINER` helper keeps the
//! links whose pair of columns is a row of the set, read through an accessor
//! returning the rows, unpacked in the arm in another column order, and a
//! policy compares its own pair with the accessor's rows and with the set
//! directly. An unset or empty setting, an object missing a field or holding
//! `null` in it, a key of another case and a pair split across two links
//! keep no row, and a document that is no array or holds an element that is
//! no object raises PostgreSQL's error.

extern crate alloc;

use alloc::sync::Arc;
// `register_impl` takes an unwind-safe closure, which a poisoning mutex is.
use std::sync::Mutex;

use diesel::{data_types::PgTimestamp, pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};
use rosetta_uuid::Uuid;
use sql_traits::structs::{Deployment, RowField, SessionSetting, SettingValue};
use sqlparser::ast::DataType;

use super::harness::apply_with_seed;
use crate::helpers::postgres as postgres_harness;

const OWNER: &str = "CREATE ROLE row_set_owner NOLOGIN BYPASSRLS;";

/// [`OWNER`] for PostgreSQL, where roles outlive the database a case makes.
const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE row_set_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object THEN NULL; END $$;";

const SCHEMA: &str = "
CREATE TABLE docs (id TEXT PRIMARY KEY);
CREATE TABLE share_links (
  namespace_id UUID NOT NULL,
  id UUID NOT NULL,
  doc_id TEXT NOT NULL REFERENCES docs (id),
  revoked_at TIMESTAMPTZ,
  expires_at TIMESTAMPTZ,
  PRIMARY KEY (namespace_id, id)
);

CREATE SCHEMA authz;

CREATE FUNCTION authz.link_ids() RETURNS TABLE (namespace_id UUID, id UUID)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT link.namespace_id, link.id
  FROM jsonb_to_recordset(NULLIF(current_setting('app.link_ids', true), '')::jsonb)
    AS link (namespace_id uuid, id uuid)
$$;

CREATE FUNCTION authz.linked_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT link.doc_id FROM public.share_links link
  WHERE (link.namespace_id, link.id) IN (SELECT * FROM authz.link_ids())
    AND link.revoked_at IS NULL AND (link.expires_at IS NULL OR link.expires_at > now())
$$;

CREATE FUNCTION authz.reversed_linked_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT link.doc_id FROM public.share_links link
  WHERE (link.id, link.namespace_id) IN (
    SELECT presented.id, presented.namespace_id
    FROM jsonb_to_recordset(NULLIF(current_setting('app.link_ids', true), '')::jsonb)
      presented (namespace_id uuid, id uuid)
  )
$$;

ALTER FUNCTION authz.link_ids() OWNER TO row_set_owner;
ALTER FUNCTION authz.linked_docs() OWNER TO row_set_owner;
ALTER FUNCTION authz.reversed_linked_docs() OWNER TO row_set_owner;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA authz FROM PUBLIC;
GRANT USAGE ON SCHEMA authz TO row_set_owner;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO row_set_owner;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO row_set_owner;

ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
";

/// The reader role's rights on PostgreSQL, which the cluster creates.
const PG_READER_GRANTS: &str = "
GRANT SELECT ON docs, share_links TO app;
GRANT USAGE ON SCHEMA authz TO app;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO app;
";

/// Each policy over `docs`.
const CASES: [(&str, &str); 4] = [
    ("an accessor's rows", "id IN (SELECT authz.linked_docs())"),
    ("rows unpacked in another column order", "id IN (SELECT authz.reversed_linked_docs())"),
    (
        "a policy reading the accessor's rows",
        "id IN (SELECT link.doc_id FROM share_links link WHERE (link.namespace_id, link.id) IN \
         (SELECT * FROM authz.link_ids()))",
    ),
    (
        "a policy unpacking the rows",
        "id IN (SELECT link.doc_id FROM share_links link WHERE (link.namespace_id, link.id) IN \
         (SELECT * FROM jsonb_to_recordset(NULLIF(current_setting('app.link_ids', true), '')::jsonb) \
         AS presented (namespace_id uuid, id uuid)))",
    ),
];

const N1: &str = "00000000-0000-4000-8000-0000000000a1";
const N2: &str = "00000000-0000-4000-8000-0000000000a2";
const L1: &str = "00000000-0000-4000-8000-0000000000b1";
const L2: &str = "00000000-0000-4000-8000-0000000000b2";
const L3: &str = "00000000-0000-4000-8000-0000000000b3";

/// What each request sends as `app.link_ids`, after a session that never set
/// it, which no request reproduces once the setting was set.
const REQUESTS: [&str; 18] = [
    "",
    "[]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": \"00000000-0000-4000-8000-0000000000b1\"}]",
    "[{\"id\": \"00000000-0000-4000-8000-0000000000b1\", \"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"kind\": 7}]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000A2\", \"id\": \"00000000-0000-4000-8000-0000000000B2\"}, {\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": \"00000000-0000-4000-8000-0000000000b3\"}]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": \"00000000-0000-4000-8000-0000000000b2\"}, {\"namespace_id\": \"00000000-0000-4000-8000-0000000000a2\", \"id\": \"00000000-0000-4000-8000-0000000000b1\"}]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a2\", \"id\": \"00000000-0000-4000-8000-0000000000b3\"}]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\"}]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": null}]",
    "[{\"NAMESPACE_ID\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": \"00000000-0000-4000-8000-0000000000b1\"}]",
    "[{}]",
    "{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": \"00000000-0000-4000-8000-0000000000b1\"}",
    "1",
    "[1]",
    "[null]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a1\", \"id\": \"00000000-0000-4000-8000-0000000000b1\"}, []]",
    "[{\"namespace_id\": \"00000000-0000-4000-8000-0000000000a2\", \"id\": \"00000000-0000-4000-8000-0000000000b2\"}]",
    "",
];

/// An instant well before the test runs, or well after.
#[derive(Debug, Clone, Copy)]
enum Stamp {
    Past,
    Future,
}

/// 2000-01-01 and 2100-01-01 at midnight UTC.
const PG_PAST: PgTimestamp = PgTimestamp(0);
const PG_FUTURE: PgTimestamp = PgTimestamp(36_525 * 86_400 * 1_000_000);
const STORED_PAST: &str = "2000-01-01 00:00:00.000000+00:00";
const STORED_FUTURE: &str = "2100-01-01 00:00:00.000000+00:00";

const DOCS: [&str; 6] = ["d1", "d2", "d3", "d4", "d5", "d6"];

/// A link's namespace, `id`, document, revocation and expiry.
type Link = (&'static str, &'static str, &'static str, Option<Stamp>, Option<Stamp>);

const LINKS: [Link; 5] = [
    (N1, L1, "d1", None, None),
    (N2, L2, "d2", None, None),
    (N1, L2, "d3", Some(Stamp::Past), None),
    (N2, L1, "d4", None, Some(Stamp::Past)),
    (N1, L3, "d5", None, Some(Stamp::Future)),
];

mod schema {
    /// Declares the tables, `docs` under `$docs` and every instant column
    /// holding `$instant`.
    macro_rules! tables {
        ($docs:ident, $instant:ident) => {
            diesel::table! { $docs (id) { id -> Text, } }
            diesel::table! {
                use diesel::sql_types::*;
                use rosetta_uuid::diesel_impls::Uuid;
                share_links (namespace_id, id) {
                    namespace_id -> Uuid,
                    id -> Uuid,
                    doc_id -> Text,
                    revoked_at -> Nullable<$instant>,
                    expires_at -> Nullable<$instant>,
                }
            }
        };
    }

    pub mod source {
        tables!(docs, Timestamptz);
    }

    pub mod replica {
        tables!(docs_rls, Text);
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
    /// The replica's stand-in for `current_setting('app.link_ids', true)`.
    fn app_link_ids() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

/// Seeds the rows through the path that bypasses the policy, the table owner
/// on PostgreSQL and the backing table on SQLite.
macro_rules! seed {
    ($connection:expr, $schema:ident, $docs:ident, $past:expr, $future:expr) => {{
        use schema::$schema::{share_links, $docs as docs};
        let stamp = |stamp: Option<Stamp>| {
            stamp.map(|stamp| {
                match stamp {
                    Stamp::Past => $past,
                    Stamp::Future => $future,
                }
            })
        };
        let uuid = |text: &str| text.parse::<Uuid>().expect("a uuid");
        for id in DOCS {
            diesel::insert_into(docs::table)
                .values(docs::id.eq(id))
                .execute($connection)
                .expect("seed docs");
        }
        for (namespace, id, doc, revoked, expires) in LINKS {
            diesel::insert_into(share_links::table)
                .values((
                    share_links::namespace_id.eq(uuid(namespace)),
                    share_links::id.eq(uuid(id)),
                    share_links::doc_id.eq(doc),
                    share_links::revoked_at.eq(stamp(revoked)),
                    share_links::expires_at.eq(stamp(expires)),
                ))
                .execute($connection)
                .expect("seed share links");
        }
    }};
}

/// The docs a connection's reader sees, in order, or the error the read
/// raises.
fn visible<C>(connection: &mut C) -> QueryResult<Vec<String>>
where
    C: diesel::Connection,
    String: diesel::deserialize::FromSqlRow<diesel::sql_types::Text, C::Backend>,
    for<'q> diesel::dsl::Order<
        diesel::dsl::Select<schema::source::docs::table, schema::source::docs::id>,
        schema::source::docs::id,
    >: diesel::query_dsl::LoadQuery<'q, C, String>,
{
    use schema::source::docs;
    docs::table.select(docs::id).order(docs::id).load(connection)
}

fn options() -> Pg2SqliteOptions {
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

fn policy(predicate: &str) -> String {
    format!("CREATE POLICY docs_read ON docs FOR SELECT USING ({predicate});")
}

fn postgres(predicate: &str) -> PgConnection {
    let mut connection = postgres_harness::fresh_database();
    for script in [PG_OWNER, SCHEMA, PG_READER_GRANTS, &policy(predicate)] {
        postgres_harness::apply(&mut connection, script)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the document: {error}"));
    }
    seed!(&mut connection, source, docs, PG_PAST, PG_FUTURE);
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE app").execute(&mut connection).expect("set role app");
    connection
}

/// The replica, whose setting reads what `links` holds, `None` for a session
/// that never set it.
fn sqlite(predicate: &str, links: &Arc<Mutex<Option<&'static str>>>) -> SqliteConnection {
    let translated = Pg2Sqlite::default()
        .sql(&format!("{OWNER}{SCHEMA}{}", policy(predicate)))
        .expect("parse")
        .translate(&options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {predicate}: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    let links = Arc::clone(links);
    app_link_ids_utils::register_impl(&mut connection, move || {
        links.lock().expect("the request lock").map(str::to_owned)
    })
    .expect("register app_link_ids");
    apply_with_seed(&mut connection, &translated.into_vec(), |connection| {
        seed!(connection, replica, docs_rls, STORED_PAST, STORED_FUTURE);
    });
    connection
}

/// Whether the replica's answer is PostgreSQL's, the same rows or an error
/// carrying PostgreSQL's message.
fn agrees(replica: &QueryResult<Vec<String>>, source: &QueryResult<Vec<String>>) -> bool {
    match (replica, source) {
        (Ok(replica), Ok(source)) => replica == source,
        (Err(replica), Err(source)) => replica.to_string().contains(&source.to_string()),
        _ => false,
    }
}

#[test]
fn a_set_of_rows_keeps_the_rows_postgresql_keeps() {
    for (case, predicate) in CASES {
        let mut source = postgres(predicate);
        let current = Arc::new(Mutex::new(None));
        let mut replica = sqlite(predicate, &current);
        let expected = visible(&mut source);
        assert!(agrees(&visible(&mut replica), &expected), "{case} before any request");
        let (mut kept_any, mut raised_any) = (false, false);
        for links in REQUESTS {
            diesel::select(set_config("app.link_ids", links, false))
                .execute(&mut source)
                .unwrap_or_else(|error| panic!("set app.link_ids: {error}"));
            *current.lock().expect("the request lock") = Some(links);
            let expected = visible(&mut source);
            kept_any |= expected.as_ref().is_ok_and(|rows| !rows.is_empty());
            raised_any |= expected.is_err();
            let answered = visible(&mut replica);
            assert!(
                agrees(&answered, &expected),
                "{case} under {links}: SQLite {answered:?}, PostgreSQL {expected:?}"
            );
        }
        assert!(kept_any && raised_any, "{case} never keeps a row or never raises");
    }
}
