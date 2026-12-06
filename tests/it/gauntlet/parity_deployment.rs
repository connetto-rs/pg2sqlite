//! Parity test: a read policy over the roles and session settings a deployment
//! declares shows each acting role and each caller the same rows on both
//! engines.
//!
//! The roles cross as the names PostgreSQL answers, the acting role for
//! `current_user`, `current_role`, `user` and `current_setting('role')`, the
//! last also inside `SECURITY DEFINER` helpers and passed by one to the set
//! helper it calls or to a helper whose branches it decides, and the login
//! role for `session_user`. A test of whether a table holds a row matching a
//! setting reaches only the acting role whose branch reads it, and so does a
//! condition on a setting alone, written in a grant arm, in a walk's step or
//! in a parent arm. A step condition the acting role rules out follows no
//! edge. The settings cross through the functions the replica registers, read
//! as the deployment declares them: a scalar, a set of integers joined by a
//! comma, a set of texts joined by a comma, the same set of integers packed as
//! a JSON array, and the fields of a JSON document.

use std::cell::RefCell;

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, RegexFunctions, SessionVariableMapping};
use pg2sqlite_diesel::Register;
use sql_traits::structs::{Deployment, JsonField, SessionSetting, SetPacking, SettingValue};
use sqlparser::ast::DataType;

use super::harness::apply_with_seed;
use crate::helpers::{jsonb_functions, postgres as postgres_harness};

const SCHEMA: &str = "
CREATE TABLE docs (id TEXT PRIMARY KEY, owner TEXT NOT NULL, team INTEGER NOT NULL);
ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
GRANT SELECT ON docs TO alice, bob;
CREATE FUNCTION caller_kind() RETURNS TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT current_setting('role') $$;
ALTER FUNCTION caller_kind() OWNER TO bob;
CREATE FUNCTION nested_caller_kind() RETURNS TEXT
  LANGUAGE sql STABLE SECURITY DEFINER AS $$ SELECT caller_kind() $$;
ALTER FUNCTION nested_caller_kind() OWNER TO alice;
CREATE SCHEMA private;
GRANT USAGE ON SCHEMA private TO deployment_helper_owner;
GRANT SELECT ON docs TO deployment_helper_owner;
CREATE FUNCTION private.gated_docs(caller_kind TEXT) RETURNS TABLE (id TEXT)
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT doc.id FROM public.docs doc WHERE caller_kind = 'alice' $$;
CREATE FUNCTION private.owned_docs(caller_kind TEXT) RETURNS TABLE (id TEXT)
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT doc.id FROM public.docs doc WHERE doc.owner = caller_kind $$;
ALTER FUNCTION private.gated_docs(TEXT) OWNER TO deployment_helper_owner;
ALTER FUNCTION private.owned_docs(TEXT) OWNER TO deployment_helper_owner;
REVOKE EXECUTE ON FUNCTION private.gated_docs(TEXT), private.owned_docs(TEXT) FROM PUBLIC;
CREATE FUNCTION gated_docs() RETURNS TABLE (id TEXT)
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT * FROM private.gated_docs(current_setting('role')) $$;
CREATE FUNCTION owned_docs() RETURNS TABLE (id TEXT)
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT * FROM private.owned_docs(pg_catalog.current_setting('role', true)) $$;
ALTER FUNCTION gated_docs() OWNER TO deployment_helper_owner;
ALTER FUNCTION owned_docs() OWNER TO deployment_helper_owner;
CREATE TABLE consents (owner TEXT NOT NULL);
CREATE TABLE blocks (owner TEXT NOT NULL);
GRANT SELECT ON consents TO bob, deployment_helper_owner;
GRANT SELECT ON blocks TO alice, deployment_helper_owner;
CREATE FUNCTION consented() RETURNS BOOLEAN
  LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp
  AS $$ SELECT EXISTS (SELECT 1 FROM public.consents) $$;
CREATE FUNCTION unblocked() RETURNS BOOLEAN
  LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp
  AS $$ SELECT NOT EXISTS (SELECT 1 FROM public.blocks) $$;
REVOKE EXECUTE ON FUNCTION consented(), unblocked() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION consented() TO bob, deployment_helper_owner;
GRANT EXECUTE ON FUNCTION unblocked() TO deployment_helper_owner;
CREATE FUNCTION private.scope_allows(caller_kind TEXT) RETURNS BOOLEAN
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT CASE WHEN caller_kind = 'bob' THEN public.consented() ELSE public.unblocked() END $$;
ALTER FUNCTION private.scope_allows(TEXT) OWNER TO deployment_helper_owner;
REVOKE EXECUTE ON FUNCTION private.scope_allows(TEXT) FROM PUBLIC;
CREATE FUNCTION scope_allows() RETURNS BOOLEAN
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT private.scope_allows(public.caller_kind()) $$;
ALTER FUNCTION scope_allows() OWNER TO deployment_helper_owner;
REVOKE EXECUTE ON FUNCTION scope_allows() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION scope_allows() TO alice, bob;
CREATE FUNCTION picks(caller_kind TEXT, doc_owner TEXT) RETURNS BOOLEAN
  LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp AS $$
  SELECT CASE WHEN caller_kind = 'bob' THEN doc_owner = 'bob' ELSE doc_owner = 'alice' END
    AND CASE caller_kind WHEN 'bob' THEN doc_owner = 'bob' ELSE doc_owner = 'alice' END
    AND CASE WHEN caller_kind IN ('bob', 'carol') THEN doc_owner = 'bob'
      ELSE doc_owner = 'alice' END
    AND ((caller_kind = 'bob' AND doc_owner = 'bob')
      OR (caller_kind <> 'bob' AND doc_owner = 'alice'))
    AND CASE WHEN NOT (caller_kind <> 'bob' OR caller_kind = 'carol') THEN doc_owner = 'bob'
      ELSE doc_owner = 'alice' END
    AND CASE WHEN doc_owner = 'nobody' THEN FALSE WHEN caller_kind = 'bob' THEN doc_owner = 'bob'
      WHEN caller_kind = 'carol' THEN FALSE ELSE doc_owner = 'alice' END
$$;
CREATE TABLE app_blocks (app_id TEXT PRIMARY KEY);
GRANT SELECT ON app_blocks TO alice, bob, deployment_helper_owner;
CREATE FUNCTION app_unblocked() RETURNS BOOLEAN
  LANGUAGE sql STABLE SET search_path = pg_catalog, pg_temp AS $$
  SELECT NOT EXISTS (
    SELECT 1 FROM public.app_blocks block WHERE block.app_id = current_setting('app.app_id', true))
$$;
REVOKE EXECUTE ON FUNCTION app_unblocked() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION app_unblocked() TO deployment_helper_owner;
CREATE FUNCTION private.kind_allows(caller_kind TEXT) RETURNS BOOLEAN
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT CASE WHEN caller_kind = 'bob' THEN public.app_unblocked() ELSE TRUE END $$;
ALTER FUNCTION private.kind_allows(TEXT) OWNER TO deployment_helper_owner;
REVOKE EXECUTE ON FUNCTION private.kind_allows(TEXT) FROM PUBLIC;
CREATE FUNCTION unblocked_docs() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT doc.id FROM public.docs doc WHERE (SELECT private.kind_allows(current_setting('role'))) $$;
ALTER FUNCTION unblocked_docs() OWNER TO deployment_helper_owner;
REVOKE EXECUTE ON FUNCTION unblocked_docs() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION unblocked_docs() TO alice, bob;
CREATE TABLE doc_parents (
  id TEXT PRIMARY KEY REFERENCES docs (id),
  parent_id TEXT NOT NULL REFERENCES docs (id),
  source_id TEXT REFERENCES docs (id)
);
GRANT SELECT ON doc_parents TO alice, bob, deployment_helper_owner;
CREATE FUNCTION private.list_allows(caller_kind TEXT, table_name TEXT) RETURNS BOOLEAN
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT caller_kind NOT IN ('bob')
    OR coalesce(
      (table_name || ':read') = ANY(string_to_array(current_setting('app.bot_list', true), ',')),
      FALSE)
$$;
ALTER FUNCTION private.list_allows(TEXT, TEXT) OWNER TO deployment_helper_owner;
REVOKE EXECUTE ON FUNCTION private.list_allows(TEXT, TEXT) FROM PUBLIC;
CREATE FUNCTION alice_docs() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
  AS $$ SELECT doc.id FROM public.docs doc WHERE doc.owner = 'alice' $$;
ALTER FUNCTION alice_docs() OWNER TO deployment_helper_owner;
CREATE FUNCTION listed_descendants() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT doc.id FROM public.docs doc WHERE doc.owner = 'alice'
    UNION
    SELECT edge.id FROM public.doc_parents edge JOIN reached ON reached.id = edge.parent_id
    WHERE (SELECT private.list_allows(current_setting('role'), 'doc_parents'))
  )
  SELECT reached.id FROM reached
$$;
CREATE FUNCTION unblocked_descendants() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT doc.id FROM public.docs doc WHERE doc.owner = 'alice'
    UNION
    SELECT edge.id FROM public.doc_parents edge JOIN reached ON reached.id = edge.parent_id
    WHERE (SELECT private.kind_allows(current_setting('role')))
  )
  SELECT reached.id FROM reached
$$;
CREATE FUNCTION gated_descendants() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT doc.id FROM public.docs doc WHERE doc.owner = 'alice'
    UNION
    SELECT edge.id FROM public.doc_parents edge JOIN reached ON reached.id = edge.parent_id
    WHERE current_setting('role') = 'alice'
  )
  SELECT reached.id FROM reached
$$;
CREATE FUNCTION listed_children() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT edge.id FROM public.doc_parents edge
  WHERE edge.parent_id IN (SELECT public.alice_docs())
    AND (SELECT private.list_allows(current_setting('role'), 'doc_parents'))
  UNION
  SELECT edge.id FROM public.doc_parents edge
  WHERE edge.source_id IN (SELECT public.alice_docs())
    AND (SELECT private.list_allows(current_setting('role'), 'doc_parents'))
$$;
CREATE FUNCTION unblocked_children() RETURNS SETOF TEXT
  LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT edge.id FROM public.doc_parents edge
  WHERE edge.parent_id IN (SELECT public.alice_docs())
    AND (SELECT private.kind_allows(current_setting('role')))
$$;
ALTER FUNCTION listed_descendants() OWNER TO deployment_helper_owner;
ALTER FUNCTION unblocked_descendants() OWNER TO deployment_helper_owner;
ALTER FUNCTION gated_descendants() OWNER TO deployment_helper_owner;
ALTER FUNCTION listed_children() OWNER TO deployment_helper_owner;
ALTER FUNCTION unblocked_children() OWNER TO deployment_helper_owner;
";

const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE deployment_helper_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;";

/// The roles the harness creates for the cluster, declared for the
/// translation, which reads them from the schema.
const ROLES: &str = "CREATE ROLE postgres; CREATE ROLE alice; CREATE ROLE bob; \
                     CREATE ROLE deployment_helper_owner NOLOGIN BYPASSRLS;";

/// Document, owner and team.
const SEED: [(&str, &str, i32); 4] =
    [("d1", "alice", 1), ("d2", "bob", 2), ("d3", "postgres", 3), ("d4", "carol", 1)];

/// Document, parent and source.
const DOC_PARENTS: [(&str, &str, Option<&str>); 2] = [("d2", "d1", None), ("d4", "d2", Some("d1"))];

mod schema {
    diesel::table! {
        docs (id) {
            id -> Text,
            owner -> Text,
            team -> Integer,
        }
    }
    diesel::table! {
        /// The table behind the `docs` view on the SQLite side.
        docs_rls (id) {
            id -> Text,
            owner -> Text,
            team -> Integer,
        }
    }
    diesel::table! {
        app_blocks (app_id) {
            app_id -> Text,
        }
    }
    diesel::table! {
        doc_parents (id) {
            id -> Text,
            parent_id -> Text,
            source_id -> Nullable<Text>,
        }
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
    /// The replica's stand-in for `current_setting('app.app_id', true)`.
    fn app_app_id() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.bot_list', true)`.
    fn app_bot_list() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.teams', true)`.
    fn app_teams() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.owners', true)`.
    fn app_owners() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.team_ids', true)`.
    fn app_team_ids() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('request.jwt.claims',
    /// true)`.
    fn jwt_claims() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

thread_local! {
    static SETTING: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn current_value() -> Option<String> {
    SETTING.with(|value| value.borrow().clone())
}

/// The deployment: requests log in as `postgres`, act as `alice` or `bob`, and
/// carry the settings the policies read, each of which may be unset.
fn deployment() -> Deployment {
    let integers = |packing| SettingValue::Set { element: DataType::Integer(None), packing };
    Deployment::new(
        "postgres",
        ["alice", "bob"],
        [
            SessionSetting::value("app.app_id", SettingValue::Scalar(DataType::Text))
                .expect("a custom setting name")
                .may_be_unset(),
            SessionSetting::value(
                "app.bot_list",
                SettingValue::Set {
                    element: DataType::Text,
                    packing: SetPacking::Delimited(",".into()),
                },
            )
            .expect("a custom setting name")
            .may_be_unset(),
            SessionSetting::value("app.teams", integers(SetPacking::Delimited(",".into())))
                .expect("a custom setting name")
                .may_be_unset(),
            SessionSetting::value(
                "app.owners",
                SettingValue::Set {
                    element: DataType::Text,
                    packing: SetPacking::Delimited("~~".into()),
                },
            )
            .expect("a custom setting name")
            .may_be_unset(),
            SessionSetting::value("app.team_ids", integers(SetPacking::JsonArray))
                .expect("a custom setting name")
                .may_be_unset(),
            SessionSetting::json(
                "request.jwt.claims",
                [
                    JsonField::new(["sub"], SettingValue::Caller(DataType::Text))
                        .expect("a non-empty path"),
                    JsonField::new(["teams"], integers(SetPacking::JsonArray))
                        .expect("a non-empty path"),
                    JsonField::new(["admin"], SettingValue::Scalar(DataType::Boolean))
                        .expect("a non-empty path"),
                ],
            )
            .expect("a JSON setting")
            .may_be_unset(),
        ],
    )
    .expect("a valid deployment")
}

/// Seeds the rows through the path that bypasses the policy, the table owner
/// on PostgreSQL and the backing table on SQLite.
macro_rules! seed {
    ($connection:expr, $docs:ident) => {{
        use schema::$docs;
        for (id, owner, team) in SEED {
            diesel::insert_into($docs::table)
                .values(($docs::id.eq(id), $docs::owner.eq(owner), $docs::team.eq(team)))
                .execute($connection)
                .expect("seed doc");
        }
        diesel::insert_into(schema::app_blocks::table)
            .values(schema::app_blocks::app_id.eq("a1"))
            .execute($connection)
            .expect("seed app block");
        for (id, parent_id, source_id) in DOC_PARENTS {
            use schema::doc_parents;
            diesel::insert_into(doc_parents::table)
                .values((
                    doc_parents::id.eq(id),
                    doc_parents::parent_id.eq(parent_id),
                    doc_parents::source_id.eq(source_id),
                ))
                .execute($connection)
                .expect("seed doc parent");
        }
    }};
}

fn visible_docs<C>(connection: &mut C) -> Vec<String>
where
    C: diesel::Connection,
    String: diesel::deserialize::FromSqlRow<diesel::sql_types::Text, C::Backend>,
    for<'q> diesel::dsl::Order<
        diesel::dsl::Select<schema::docs::table, schema::docs::id>,
        diesel::dsl::Asc<schema::docs::id>,
    >: diesel::query_dsl::LoadQuery<'q, C, String>,
{
    use schema::docs;
    docs::table.select(docs::id).order(docs::id.asc()).load(connection).expect("read docs")
}

fn policy(predicate: &str) -> String {
    format!("CREATE POLICY docs_read ON docs FOR SELECT USING ({predicate});")
}

fn postgres(predicate: &str, acting: &str) -> PgConnection {
    let mut connection = postgres_harness::fresh_database();
    postgres_harness::apply(&mut connection, &format!("{PG_OWNER}{SCHEMA}{}", policy(predicate)))
        .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
    seed!(&mut connection, docs);
    // A role switch has no typed DSL form.
    diesel::sql_query(format!("SET ROLE {acting}"))
        .execute(&mut connection)
        .expect("set the acting role");
    connection
}

fn options(acting: &str) -> Pg2SqliteOptions {
    jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_regex_functions(RegexFunctions::new("pg_regex_match"))
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment())
        .with_acting_role(acting)
        .with_session_variable(SessionVariableMapping::new("app.teams", "app_teams"))
        .with_session_variable(SessionVariableMapping::new("app.owners", "app_owners"))
        .with_session_variable(SessionVariableMapping::new("app.team_ids", "app_team_ids"))
        .with_session_variable(SessionVariableMapping::new("app.app_id", "app_app_id"))
        .with_session_variable(SessionVariableMapping::new("app.bot_list", "app_bot_list"))
        .with_session_variable(SessionVariableMapping::new("request.jwt.claims", "jwt_claims"))
}

fn sqlite(predicate: &str, acting: &str) -> SqliteConnection {
    let translated = Pg2Sqlite::default()
        .sql(&format!("{ROLES}{SCHEMA}{}", policy(predicate)))
        .expect("parse")
        .translate(&options(acting))
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    app_app_id_utils::register_impl(&mut connection, current_value).expect("register app_app_id");
    app_bot_list_utils::register_impl(&mut connection, current_value)
        .expect("register app_bot_list");
    app_teams_utils::register_impl(&mut connection, current_value).expect("register app_teams");
    app_owners_utils::register_impl(&mut connection, current_value).expect("register app_owners");
    app_team_ids_utils::register_impl(&mut connection, current_value)
        .expect("register app_team_ids");
    jwt_claims_utils::register_impl(&mut connection, current_value).expect("register jwt_claims");
    jsonb_functions::register(&mut connection);
    RegexFunctions::new("pg_regex_match")
        .register(&mut connection)
        .expect("register the regex functions");
    apply_with_seed(&mut connection, &translated.into_vec(), |connection| {
        seed!(connection, docs_rls);
    });
    connection
}

/// Reads `docs` as `acting` on both engines, checking PostgreSQL against
/// `expected` so the fixture cannot drift into agreeing on nothing.
fn assert_role_parity(predicate: &str, acting: &str, expected: &[&str]) {
    let source_rows = visible_docs(&mut postgres(predicate, acting));
    assert_eq!(source_rows, expected, "PostgreSQL, {acting} reading under {predicate}");
    assert_eq!(
        visible_docs(&mut sqlite(predicate, acting)),
        source_rows,
        "SQLite against PostgreSQL, {acting} reading under {predicate}"
    );
}

/// Reads `docs` as `acting` once per value of `setting`, unset first, since
/// PostgreSQL has no way back to an unset placeholder once a session has set
/// it.
fn assert_setting_parity(
    acting: &str,
    predicate: &str,
    setting: &str,
    values: &[Option<&str>],
    expected: &[&[&str]],
) {
    let mut source = postgres(predicate, acting);
    let mut replica = sqlite(predicate, acting);
    for (value, expected) in values.iter().zip(expected) {
        if let Some(value) = value {
            diesel::select(set_config(setting, value, false))
                .execute(&mut source)
                .expect("set the setting");
        }
        SETTING.with(|current| *current.borrow_mut() = value.map(str::to_owned));
        let source_rows = visible_docs(&mut source);
        assert_eq!(
            &source_rows, expected,
            "PostgreSQL, {acting} with {setting} = {value:?} under {predicate}"
        );
        assert_eq!(
            visible_docs(&mut replica),
            source_rows,
            "SQLite against PostgreSQL, {acting} with {setting} = {value:?} under {predicate}"
        );
    }
}

/// The review's probe: `current_user` is the acting role's name.
#[test]
fn current_user_is_the_acting_role() {
    assert_role_parity("owner = current_user", "alice", &["d1"]);
    assert_role_parity("owner = current_user", "bob", &["d2"]);
    assert_role_parity("owner = user", "alice", &["d1"]);
}

#[test]
fn current_role_is_the_acting_role() {
    assert_role_parity("owner = current_role", "alice", &["d1"]);
    assert_role_parity("owner = current_role", "bob", &["d2"]);
}

#[test]
fn session_user_is_the_login_role() {
    assert_role_parity("owner = session_user", "alice", &["d3"]);
}

/// `current_setting('role')` is the role `SET ROLE` selected, the acting role,
/// also inside helpers running as their owners, where `current_user` names
/// the owner.
#[test]
fn the_selected_role_is_the_acting_role_inside_definer_helpers() {
    for predicate in [
        "owner = current_setting('role')",
        "owner = pg_catalog.current_setting('Role', true)",
        "owner = (SELECT caller_kind())",
        "owner = nested_caller_kind()",
    ] {
        assert_role_parity(predicate, "alice", &["d1"]);
        assert_role_parity(predicate, "bob", &["d2"]);
    }
}

/// An owner-rights wrapper passes `current_setting('role')` to a private set
/// helper, which then sees the acting role and leaves the caller no way to
/// pass another.
#[test]
fn the_selected_role_flows_through_a_set_returning_wrapper() {
    assert_role_parity("id IN (SELECT * FROM gated_docs())", "alice", &["d1", "d2", "d3", "d4"]);
    assert_role_parity("id IN (SELECT * FROM gated_docs())", "bob", &[]);
    assert_role_parity("id IN (SELECT * FROM owned_docs())", "alice", &["d1"]);
    assert_role_parity("id IN (SELECT * FROM owned_docs())", "bob", &["d2"]);
}

/// A condition the selected role decides in a helper's body picks the same
/// branch on both engines.
#[test]
fn a_helper_condition_the_selected_role_decides_shows_the_same_rows() {
    let predicate = "picks(current_setting('role'), owner)";
    assert_role_parity(predicate, "alice", &["d1"]);
    assert_role_parity(predicate, "bob", &["d2"]);
}

/// The private helper runs as its owner, which reads `blocks` in the branch
/// `alice` reaches and `consents`, out of `alice`'s replica, in the one `bob`
/// reaches.
#[test]
fn a_definer_branch_the_selected_role_rules_out_is_never_read() {
    assert_role_parity("(SELECT scope_allows())", "alice", &["d1", "d2", "d3", "d4"]);
    assert_role_parity("(SELECT scope_allows())", "bob", &[]);
}

/// `bob`'s branch tests whether `app_blocks` holds the request's app, which
/// `alice`'s rules out.
#[test]
fn a_table_test_one_acting_role_reaches_shows_the_same_rows() {
    let predicate = "id IN (SELECT unblocked_docs())";
    let values = [None, Some("a1"), Some("a2"), Some("")];
    let every = ["d1", "d2", "d3", "d4"].as_slice();
    assert_setting_parity("alice", predicate, "app.app_id", &values, &[every; 4]);
    assert_setting_parity("bob", predicate, "app.app_id", &values, &[every, &[], every, every]);
}

/// `bob`'s walk follows an edge only for a request listing `doc_parents`, and
/// `alice`'s for every request.
#[test]
fn a_walk_step_condition_on_a_setting_shows_the_same_rows() {
    let predicate = "id IN (SELECT listed_descendants())";
    let values = [
        None,
        Some("doc_parents:read"),
        Some("docs:read,doc_parents:read"),
        Some("docs:read"),
        Some(""),
    ];
    let walked = ["d1", "d2", "d4"].as_slice();
    let seeded = ["d1"].as_slice();
    assert_setting_parity("alice", predicate, "app.bot_list", &values, &[walked; 5]);
    assert_setting_parity(
        "bob",
        predicate,
        "app.bot_list",
        &values,
        &[seeded, walked, walked, seeded, seeded],
    );
}

/// `bob`'s walk follows an edge only while `app_blocks` holds no row for the
/// request's app, and `alice`'s whatever it holds.
#[test]
fn a_walk_step_testing_a_table_shows_the_same_rows() {
    let predicate = "id IN (SELECT unblocked_descendants())";
    let values = [None, Some("a1"), Some("a2"), Some("")];
    let walked = ["d1", "d2", "d4"].as_slice();
    assert_setting_parity("alice", predicate, "app.app_id", &values, &[walked; 4]);
    assert_setting_parity(
        "bob",
        predicate,
        "app.app_id",
        &values,
        &[walked, &["d1"], walked, walked],
    );
}

#[test]
fn a_walk_step_the_acting_role_rules_out_follows_no_edge() {
    assert_role_parity("id IN (SELECT gated_descendants())", "alice", &["d1", "d2", "d4"]);
    assert_role_parity("id IN (SELECT gated_descendants())", "bob", &["d1"]);
}

/// The two arms read the same set through two columns, so `bob` keeps their
/// rows only for a request listing `doc_parents`.
#[test]
fn a_parent_arm_condition_on_a_setting_shows_the_same_rows() {
    let predicate = "id IN (SELECT listed_children())";
    let values = [None, Some("doc_parents:read"), Some("docs:read"), Some("")];
    let children = ["d2", "d4"].as_slice();
    assert_setting_parity("alice", predicate, "app.bot_list", &values, &[children; 4]);
    assert_setting_parity("bob", predicate, "app.bot_list", &values, &[&[], children, &[], &[]]);
}

#[test]
fn a_parent_arm_testing_a_table_shows_the_same_rows() {
    let predicate = "id IN (SELECT unblocked_children())";
    let values = [None, Some("a1"), Some("a2")];
    let children = ["d2"].as_slice();
    assert_setting_parity("alice", predicate, "app.app_id", &values, &[children; 3]);
    assert_setting_parity("bob", predicate, "app.app_id", &values, &[children, &[], children]);
}

#[test]
fn a_delimited_set_of_integers_shows_the_same_rows() {
    assert_setting_parity(
        "alice",
        "team = ANY (string_to_array(current_setting('app.teams', true), ',')::int[])",
        "app.teams",
        &[None, Some("1"), Some("1,2"), Some(""), Some("3")],
        &[&[], &["d1", "d4"], &["d1", "d2", "d4"], &[], &["d3"]],
    );
    assert_setting_parity(
        "alice",
        "team <> ALL (string_to_array(current_setting('app.teams', true), ',')::int[])",
        "app.teams",
        &[None, Some("1"), Some("")],
        &[&[], &["d2", "d3"], &["d1", "d2", "d3", "d4"]],
    );
}

/// `NULLIF(..., '')` turns an empty setting into a NULL set, so the test
/// answers NULL where the bare split answers an empty set, which tells the
/// two apart under `NOT`.
#[test]
fn a_delimited_set_read_through_nullif_shows_the_same_rows() {
    let split = "string_to_array(NULLIF(current_setting('app.teams', true), ''), ',')::int[]";
    assert_setting_parity(
        "alice",
        &format!("team = ANY ({split})"),
        "app.teams",
        &[None, Some("1"), Some("1,2"), Some("")],
        &[&[], &["d1", "d4"], &["d1", "d2", "d4"], &[]],
    );
    assert_setting_parity(
        "alice",
        &format!("NOT (team = ANY ({split}))"),
        "app.teams",
        &[None, Some("1"), Some("")],
        &[&[], &["d2", "d3"], &[]],
    );
}

/// A delimiter longer than one character splits left to right, as
/// `string_to_array('carol~~~alice', '~~')` answers `{carol,~alice}`.
#[test]
fn a_set_split_on_a_longer_delimiter_shows_the_same_rows() {
    assert_setting_parity(
        "alice",
        "owner = ANY (string_to_array(current_setting('app.owners', true), '~~'))",
        "app.owners",
        &[None, Some("alice~~bob"), Some("~"), Some("alice~~"), Some("carol~~~alice"), Some("")],
        &[&[], &["d1", "d2"], &[], &["d1"], &["d4"], &[]],
    );
}

/// A set joined by a delimiter is one text on the server, so a policy checking
/// that text's format before testing membership reads what the replica's
/// function answers. A trailing delimiter leaves `alice` an element but fails
/// the format.
#[test]
fn a_delimited_set_read_as_its_joined_text_shows_the_same_rows() {
    let setting = "current_setting('app.owners', true)";
    assert_setting_parity(
        "alice",
        &format!(
            "{setting} ~ '^[a-z]+(~~[a-z]+)*$' AND owner = ANY (string_to_array({setting}, '~~'))"
        ),
        "app.owners",
        &[None, Some("alice"), Some("alice~~bob"), Some("alice~~"), Some("")],
        &[&[], &["d1"], &["d1", "d2"], &[], &[]],
    );
    assert_setting_parity(
        "alice",
        &format!("owner = {setting}::text"),
        "app.owners",
        &[None, Some("alice"), Some("alice~~bob")],
        &[&[], &["d1"], &[]],
    );
}

#[test]
fn a_json_array_set_of_integers_shows_the_same_rows() {
    let setting = "current_setting('app.team_ids', true)::jsonb";
    assert_setting_parity(
        "alice",
        &format!("team = ANY (ARRAY(SELECT jsonb_array_elements_text({setting})::int))"),
        "app.team_ids",
        &[None, Some("[1]"), Some("[1, 2]"), Some("[]")],
        &[&[], &["d1", "d4"], &["d1", "d2", "d4"], &[]],
    );
    assert_setting_parity(
        "alice",
        &format!("team NOT IN (SELECT e::int FROM jsonb_array_elements_text({setting}) AS e)"),
        "app.team_ids",
        &[None, Some("[1]")],
        &[&["d1", "d2", "d3", "d4"], &["d2", "d3"]],
    );
    for spelling in [
        format!("SELECT e.value::int FROM jsonb_array_elements_text({setting}) AS e"),
        format!("SELECT e::int FROM LATERAL jsonb_array_elements_text({setting}) AS e"),
        format!("SELECT * FROM jsonb_array_elements_text({setting})"),
    ] {
        let left = if spelling.starts_with("SELECT *") { "team::text" } else { "team" };
        assert_setting_parity(
            "alice",
            &format!("{left} IN ({spelling})"),
            "app.team_ids",
            &[None, Some("[2]")],
            &[&[], &["d2"]],
        );
    }
}

#[test]
fn the_fields_of_a_json_setting_show_the_same_rows() {
    let claims = "current_setting('request.jwt.claims', true)::jsonb";
    assert_setting_parity(
        "alice",
        &format!("owner = {claims} ->> 'sub'"),
        "request.jwt.claims",
        &[None, Some(r#"{"sub": "alice"}"#), Some(r#"{"sub": "bob"}"#)],
        &[&[], &["d1"], &["d2"]],
    );
    assert_setting_parity(
        "alice",
        &format!("team IN (SELECT jsonb_array_elements_text({claims} -> 'teams')::int)"),
        "request.jwt.claims",
        &[None, Some(r#"{"teams": [2, 3]}"#)],
        &[&[], &["d2", "d3"]],
    );
    assert_setting_parity(
        "alice",
        &format!("({claims} ->> 'admin')::boolean"),
        "request.jwt.claims",
        &[None, Some(r#"{"admin": false}"#), Some(r#"{"admin": true}"#)],
        &[&[], &[], &["d1", "d2", "d3", "d4"]],
    );
}

/// A field read with `->>` answers PostgreSQL's text whatever the claim
/// holds, so a number or a boolean compares as the text it prints, and so
/// does a number a document built from a row holds.
#[test]
fn a_json_setting_field_reads_as_text_for_every_value_kind() {
    let claims = "current_setting('request.jwt.claims', true)::jsonb";
    assert_setting_parity(
        "alice",
        &format!("{claims} ->> 'sub' IN ('true', '7', '1.50', '100')"),
        "request.jwt.claims",
        &[
            None,
            Some(r#"{"sub": true}"#),
            Some(r#"{"sub": 7}"#),
            Some(r#"{"sub": 1.50}"#),
            Some(r#"{"sub": 1e2}"#),
            Some(r#"{"sub": "7"}"#),
            Some(r#"{"sub": 1.5}"#),
            Some(r#"{"sub": null}"#),
        ],
        &[
            &[],
            &["d1", "d2", "d3", "d4"],
            &["d1", "d2", "d3", "d4"],
            &["d1", "d2", "d3", "d4"],
            &["d1", "d2", "d3", "d4"],
            &["d1", "d2", "d3", "d4"],
            &[],
            &[],
        ],
    );
    assert_setting_parity(
        "alice",
        &format!("jsonb_build_object('team', team) ->> 'team' = {claims} ->> 'sub'"),
        "request.jwt.claims",
        &[None, Some(r#"{"sub": "1"}"#), Some(r#"{"sub": 2}"#)],
        &[&[], &["d1", "d4"], &["d2"]],
    );
}
