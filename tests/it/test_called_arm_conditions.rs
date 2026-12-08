//! An arm reading another helper's rows, or an item of its `WITH`, keeps
//! only the rows its `WHERE` keeps on the replica.

use diesel::{prelude::*, sql_types::Text, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping};

use crate::helpers::{
    self,
    deployment::{caller, deployment, scalar},
};

diesel::define_sql_function! {
    fn app_user() -> diesel::sql_types::Nullable<Text>;
}

diesel::define_sql_function! {
    fn app_installation() -> diesel::sql_types::Nullable<Text>;
}

diesel::table! {
    grants (organization_id, user_id) {
        organization_id -> Text,
        user_id -> Text,
    }
}

diesel::table! {
    caps (organization_id, kind) {
        organization_id -> Text,
        kind -> Text,
    }
}

diesel::table! {
    resources (id) {
        id -> Text,
        organization_id -> Text,
        kind -> Text,
    }
}

diesel::table! {
    called_rows (helper, row) {
        helper -> Text,
        row -> Text,
    }
}

const CALLED: &str = "
CREATE ROLE owner NOLOGIN BYPASSRLS;
CREATE TYPE kind AS ENUM ('organization', 'project');
CREATE TABLE resources (id TEXT PRIMARY KEY, organization_id TEXT NOT NULL, kind kind NOT NULL);
CREATE TABLE grants (organization_id TEXT NOT NULL, user_id TEXT NOT NULL, PRIMARY KEY (organization_id, user_id));
CREATE TABLE caps (organization_id TEXT NOT NULL, kind kind NOT NULL, PRIMARY KEY (organization_id, kind));
GRANT SELECT ON resources, grants, caps TO owner;
CREATE FUNCTION acting_installation() RETURNS TEXT
LANGUAGE sql STABLE SET search_path = public AS $$
  SELECT NULLIF(current_setting('app.installation_id', true), '')
$$;
CREATE FUNCTION organizations_granted() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT grant_row.organization_id FROM grants grant_row WHERE grant_row.user_id = current_setting('app.user_id', true)
$$;
CREATE FUNCTION capped() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT cap.organization_id, cap.kind FROM caps cap
$$;
CREATE FUNCTION kinds_unconditioned() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id, allowed.kind FROM organizations_granted() granted (organization_id)
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
$$;
CREATE FUNCTION kinds_capped() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id, allowed.kind FROM organizations_granted() granted (organization_id)
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
  WHERE (granted.organization_id, allowed.kind) IN (SELECT * FROM capped())
$$;
CREATE FUNCTION kinds_excluded() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id, allowed.kind FROM organizations_granted() granted (organization_id)
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
  WHERE (granted.organization_id, allowed.kind) NOT IN (SELECT * FROM capped())
$$;
CREATE FUNCTION kinds_when_set() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id, allowed.kind FROM organizations_granted() granted (organization_id)
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
  WHERE current_setting('app.installation_id', true) IS NOT NULL
$$;
CREATE FUNCTION kinds_of_projects() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id, allowed.kind FROM organizations_granted() granted (organization_id)
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
  WHERE allowed.kind = 'project'
$$;
CREATE FUNCTION kinds_holding() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id, allowed.kind FROM organizations_granted() granted (organization_id)
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
  WHERE EXISTS (SELECT 1 FROM resources resource
    WHERE resource.organization_id = granted.organization_id AND resource.kind = allowed.kind)
$$;
CREATE FUNCTION organizations_holding() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT pair.organization_id FROM kinds_unconditioned() pair
  WHERE EXISTS (SELECT 1 FROM resources resource
    WHERE resource.organization_id = pair.organization_id AND resource.kind = pair.kind)
$$;
CREATE FUNCTION organizations_lacking() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT pair.organization_id FROM kinds_unconditioned() pair
  WHERE NOT EXISTS (SELECT 1 FROM resources resource
    WHERE resource.organization_id = pair.organization_id AND resource.kind = pair.kind)
$$;
CREATE FUNCTION organizations_with_project() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT pair.organization_id FROM kinds_unconditioned() pair WHERE pair.kind = 'project'
$$;
CREATE FUNCTION organizations_either() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT pair.organization_id FROM kinds_unconditioned() pair
  WHERE pair.organization_id = 'o2' OR EXISTS (SELECT 1 FROM resources resource
    WHERE resource.organization_id = pair.organization_id AND resource.kind = 'project')
$$;
CREATE FUNCTION organizations_while_projects() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT pair.organization_id FROM kinds_unconditioned() pair
  WHERE EXISTS (SELECT 1 FROM resources resource WHERE resource.kind = 'project')
$$;
CREATE FUNCTION projects_holding() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  WITH projects AS (
    SELECT pair.organization_id, pair.kind FROM kinds_unconditioned() pair WHERE pair.kind = 'project'
  )
  SELECT project.organization_id FROM projects project
  WHERE EXISTS (SELECT 1 FROM resources resource
    WHERE resource.organization_id = project.organization_id AND resource.kind = project.kind)
$$;
CREATE FUNCTION organizations_capped_to_projects() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT granted.organization_id FROM organizations_granted() granted (organization_id)
  WHERE (granted.organization_id, 'project'::kind) IN (SELECT * FROM capped())
$$;
CREATE FUNCTION organization_kinds_with() RETURNS TABLE (organization_id TEXT, kind kind)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  WITH organizations AS MATERIALIZED (
    SELECT grant_row.organization_id AS id FROM grants grant_row
    WHERE grant_row.user_id = current_setting('app.user_id', true)
  )
  SELECT organizations.id, allowed.kind FROM organizations
  CROSS JOIN unnest(enum_range(NULL::kind)) allowed (kind)
  WHERE (SELECT acting_installation()) IS NULL
    OR (organizations.id, allowed.kind) IN (SELECT * FROM capped())
$$;
CREATE FUNCTION organizations_reaching() RETURNS TABLE (organization_id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT organization.organization_id FROM organization_kinds_with() organization
  WHERE EXISTS (SELECT 1 FROM resources resource
    WHERE resource.organization_id = organization.organization_id AND resource.kind = organization.kind)
$$;
ALTER FUNCTION organizations_granted() OWNER TO owner;
ALTER FUNCTION capped() OWNER TO owner;
ALTER FUNCTION kinds_unconditioned() OWNER TO owner;
ALTER FUNCTION kinds_capped() OWNER TO owner;
ALTER FUNCTION kinds_excluded() OWNER TO owner;
ALTER FUNCTION kinds_when_set() OWNER TO owner;
ALTER FUNCTION kinds_of_projects() OWNER TO owner;
ALTER FUNCTION kinds_holding() OWNER TO owner;
ALTER FUNCTION organizations_holding() OWNER TO owner;
ALTER FUNCTION organizations_lacking() OWNER TO owner;
ALTER FUNCTION organizations_with_project() OWNER TO owner;
ALTER FUNCTION organizations_either() OWNER TO owner;
ALTER FUNCTION organizations_while_projects() OWNER TO owner;
ALTER FUNCTION projects_holding() OWNER TO owner;
ALTER FUNCTION organization_kinds_with() OWNER TO owner;
ALTER FUNCTION organizations_reaching() OWNER TO owner;
ALTER FUNCTION organizations_capped_to_projects() OWNER TO owner;
";

const PAIRS: [&str; 6] = [
    "kinds_capped",
    "kinds_excluded",
    "kinds_when_set",
    "kinds_of_projects",
    "kinds_holding",
    "organization_kinds_with",
];

const ORGANIZATIONS: [&str; 8] = [
    "organizations_holding",
    "organizations_lacking",
    "organizations_with_project",
    "organizations_either",
    "organizations_while_projects",
    "projects_holding",
    "organizations_reaching",
    "organizations_capped_to_projects",
];

/// Every helper's rows under the `helper` that returns them, a pair written
/// `<organization>,<kind>`.
fn called_rows() -> String {
    let pairs = PAIRS.iter().map(|helper| {
        format!(
            "SELECT '{helper}' AS helper, pair.organization_id || ',' || pair.kind::TEXT AS row \
             FROM {helper}() pair"
        )
    });
    let organizations = ORGANIZATIONS.iter().map(|helper| {
        format!(
            "SELECT '{helper}' AS helper, organization.organization_id AS row \
             FROM {helper}() organization (organization_id)"
        )
    });
    let rows: Vec<String> = pairs.chain(organizations).collect();
    format!("CREATE VIEW called_rows AS {};", rows.join(" UNION "))
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new("app.user_id", "app_user"))
        .with_session_variable(SessionVariableMapping::new(
            "app.installation_id",
            "app_installation",
        ))
        .with_deployment(deployment(
            [],
            [caller("app.user_id", "text"), scalar("app.installation_id", "text")],
        ))
}

fn seed(connection: &mut SqliteConnection) {
    diesel::insert_into(grants::table)
        .values(&[("o1", "alice"), ("o2", "alice"), ("o3", "bob")].map(|(organization, user)| {
            (grants::organization_id.eq(organization), grants::user_id.eq(user))
        }))
        .execute(connection)
        .expect("seed grants");
    diesel::insert_into(caps::table)
        .values(&[("o1", "project"), ("o2", "organization"), ("o3", "project")].map(
            |(organization, kind)| (caps::organization_id.eq(organization), caps::kind.eq(kind)),
        ))
        .execute(connection)
        .expect("seed caps");
    diesel::insert_into(resources::table)
        .values(
            &[
                ("r1", "o1", "organization"),
                ("r2", "o1", "project"),
                ("r3", "o2", "organization"),
                ("r4", "o3", "organization"),
            ]
            .map(|(id, organization, kind)| {
                (
                    resources::id.eq(id),
                    resources::organization_id.eq(organization),
                    resources::kind.eq(kind),
                )
            }),
        )
        .execute(connection)
        .expect("seed resources");
}

/// The rows each helper returns for a caller and an installation, measured
/// on PostgreSQL over the rows [`seed`] writes.
const MEASURED: &[(&str, &str, Option<&str>, &[&str])] = &[
    ("kinds_capped", "alice", None, &["o1,project", "o2,organization"]),
    ("kinds_capped", "bob", None, &["o3,project"]),
    ("kinds_capped", "carol", None, &[]),
    ("kinds_excluded", "alice", None, &["o1,organization", "o2,project"]),
    ("kinds_excluded", "bob", None, &["o3,organization"]),
    ("kinds_when_set", "bob", None, &[]),
    ("kinds_when_set", "bob", Some("i1"), &["o3,organization", "o3,project"]),
    ("kinds_of_projects", "alice", None, &["o1,project", "o2,project"]),
    ("kinds_of_projects", "bob", None, &["o3,project"]),
    ("kinds_holding", "alice", None, &["o1,organization", "o1,project", "o2,organization"]),
    ("kinds_holding", "bob", None, &["o3,organization"]),
    ("organizations_holding", "alice", None, &["o1", "o2"]),
    ("organizations_holding", "bob", None, &["o3"]),
    ("organizations_lacking", "alice", None, &["o2"]),
    ("organizations_lacking", "bob", None, &["o3"]),
    ("organizations_with_project", "alice", None, &["o1", "o2"]),
    ("organizations_either", "alice", None, &["o1", "o2"]),
    ("organizations_either", "bob", None, &[]),
    ("organizations_while_projects", "bob", None, &["o3"]),
    ("projects_holding", "alice", None, &["o1"]),
    ("projects_holding", "bob", None, &[]),
    (
        "organization_kinds_with",
        "alice",
        None,
        &["o1,organization", "o1,project", "o2,organization", "o2,project"],
    ),
    ("organization_kinds_with", "alice", Some("i1"), &["o1,project", "o2,organization"]),
    ("organization_kinds_with", "bob", Some("i1"), &["o3,project"]),
    ("organizations_reaching", "alice", None, &["o1", "o2"]),
    ("organizations_reaching", "bob", None, &["o3"]),
    ("organizations_reaching", "bob", Some("i1"), &[]),
    ("organizations_reaching", "carol", None, &[]),
    ("organizations_capped_to_projects", "alice", None, &["o1"]),
    ("organizations_capped_to_projects", "bob", None, &["o3"]),
];

/// Each condition a called arm writes, a restriction, a lifted cap, an
/// exclusion, a semi-join, an anti-join, a request condition and a table
/// test, on the set's columns and on the labels it is crossed with, keeps
/// the rows PostgreSQL keeps.
#[test]
fn a_called_arm_keeps_the_rows_its_conditions_keep() {
    let script = helpers::translate_script(&format!("{CALLED}{}", called_rows()), &options())
        .unwrap_or_else(|error| panic!("refused: {error}"));
    let mut connection = helpers::applied_script(&script, None);
    seed(&mut connection);
    for &(helper, user, installation, measured) in MEASURED {
        let user = user.to_owned();
        app_user_utils::register_impl(&mut connection, move || Some(user.clone()))
            .expect("register the caller");
        let installation = installation.map(str::to_owned);
        app_installation_utils::register_impl(&mut connection, move || installation.clone())
            .expect("register the installation");
        let rows = called_rows::table
            .filter(called_rows::helper.eq(helper))
            .select(called_rows::row)
            .order(called_rows::row)
            .load::<String>(&mut connection)
            .unwrap_or_else(|error| panic!("{helper}: {error}"));
        assert_eq!(rows, measured, "{helper}");
    }
}
