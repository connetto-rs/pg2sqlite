//! Parity for `SECURITY DEFINER` trigger functions, which read and write with
//! their owner's rights.
//!
//! An owner exempt from a table's row-level security lets the body see every
//! row and store rows the caller's policies refuse. PostgreSQL runs each
//! scenario as the non-owner role `app`, and the replica as the same signed-in
//! user, and both have to accept or refuse the write and leave the same rows.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping};
use postgres_harness::{Outcome, apply, fresh_database, set_session_user};

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{caller, deployment},
    postgres as postgres_harness,
};

/// The roles, created once per cluster on PostgreSQL and declared in the
/// translated source.
const BYPASSING_OWNER: &str = "CREATE ROLE trigger_owner NOLOGIN BYPASSRLS;";
const BOUND_OWNER: &str = "CREATE ROLE trigger_bound_owner NOLOGIN;";

const TABLES: &str = "
CREATE SCHEMA authz;
CREATE TABLE organizations (id TEXT PRIMARY KEY, created_by TEXT NOT NULL);
CREATE TABLE organization_grants (
  organization_id TEXT NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
  principal_id TEXT NOT NULL,
  role TEXT NOT NULL CHECK (role IN ('read', 'write', 'admin')),
  PRIMARY KEY (organization_id, principal_id));
";

/// R100's founding trigger, with its owner left to the scenario.
const FOUNDING: &str = "
CREATE FUNCTION authz.found_organization() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  INSERT INTO public.organization_grants VALUES (NEW.id, NEW.created_by, 'admin');
  RETURN NULL;
END
$$;
CREATE TRIGGER organizations_found AFTER INSERT ON organizations
  FOR EACH ROW EXECUTE FUNCTION authz.found_organization();
";

const POLICIES: &str = "
ALTER TABLE organizations ENABLE ROW LEVEL SECURITY;
CREATE POLICY organizations_read ON organizations FOR SELECT
  USING (created_by = current_setting('app.user_id', true));
CREATE POLICY organizations_insert ON organizations FOR INSERT
  WITH CHECK (created_by = current_setting('app.user_id', true));
ALTER TABLE organization_grants ENABLE ROW LEVEL SECURITY;
CREATE POLICY organization_grants_read ON organization_grants FOR SELECT
  USING (principal_id = current_setting('app.user_id', true));
CREATE POLICY organization_grants_insert ON organization_grants FOR INSERT WITH CHECK (false);
CREATE POLICY organization_grants_delete ON organization_grants FOR DELETE
  USING (principal_id = current_setting('app.user_id', true));
";

mod schema {
    diesel::table! {
        organizations (id) {
            id -> Text,
            created_by -> Text,
        }
    }
    diesel::table! {
        organizations_rls (id) {
            id -> Text,
            created_by -> Text,
        }
    }
    diesel::table! {
        organization_grants (organization_id, principal_id) {
            organization_id -> Text,
            principal_id -> Text,
            role -> Text,
        }
    }
    diesel::table! {
        organization_grants_rls (organization_id, principal_id) {
            organization_id -> Text,
            principal_id -> Text,
            role -> Text,
        }
    }
}

diesel::define_sql_function! {
    /// The signed-in user, `current_setting('app.user_id', true)` on PostgreSQL.
    fn definer_app_user() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

diesel::define_sql_function! {
    /// Whether the connection writes past the row-level-security guards.
    fn definer_write_exempt() -> diesel::sql_types::Bool;
}

type Grant = (String, String, String);

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment([], [caller("app.user_id", "text")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "definer_app_user"))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("definer_write_exempt")
}

fn translate(source: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    Ok(BothCatalogs::default().sql(source)?.translate_to_sql(&options())?.into_vec())
}

/// One owner running one trigger function over the shared tables.
struct Scenario {
    /// The owner's `CREATE ROLE`.
    role: &'static str,
    owner: &'static str,
    /// The function and its trigger.
    triggers: &'static str,
    function: &'static str,
    /// The row-level security set up after the triggers.
    policies: &'static str,
}

impl Scenario {
    fn ownership(&self) -> String {
        format!("ALTER FUNCTION {} OWNER TO {};", self.function, self.owner)
    }

    /// The PostgreSQL source the replica is translated from.
    fn source(&self) -> String {
        [self.role, TABLES, self.triggers, &self.ownership(), self.policies].concat()
    }

    /// The same source on a cluster where an earlier case may have created the
    /// role, with the privileges PostgreSQL checks besides policies.
    fn postgres_script(&self) -> String {
        let role = self.role.trim_end_matches(';');
        let role = format!(
            "DO $$ BEGIN {role}; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;"
        );
        let privileges = format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO app, {};",
            self.owner
        );
        [role.as_str(), TABLES, self.triggers, &self.ownership(), self.policies, &privileges]
            .concat()
    }
}

const FOUNDED_BY_BYPASSING_OWNER: Scenario = Scenario {
    role: BYPASSING_OWNER,
    owner: "trigger_owner",
    triggers: FOUNDING,
    function: "authz.found_organization()",
    policies: POLICIES,
};

const FOUNDED_BY_BOUND_OWNER: Scenario = Scenario {
    role: BOUND_OWNER,
    owner: "trigger_bound_owner",
    triggers: FOUNDING,
    function: "authz.found_organization()",
    policies: POLICIES,
};

/// `scenario` on PostgreSQL, seeded as the superuser, then acting as `app`
/// with `nina` signed in.
fn postgres(scenario: &Scenario, seeded: &[(&str, &str)]) -> postgres_harness::ServerDatabase {
    let mut connection = fresh_database();
    apply(connection.connection(), &scenario.postgres_script())
        .expect("apply the schema on PostgreSQL");
    if !seeded.is_empty() {
        diesel::insert_into(schema::organizations::table)
            .values((
                schema::organizations::id.eq("org2"),
                schema::organizations::created_by.eq("nina"),
            ))
            .execute(connection.connection())
            .expect("seed org2");
        for &(principal, granted) in seeded {
            diesel::insert_into(schema::organization_grants::table)
                .values((
                    schema::organization_grants::organization_id.eq("org2"),
                    schema::organization_grants::principal_id.eq(principal),
                    schema::organization_grants::role.eq(granted),
                ))
                .execute(connection.connection())
                .expect("seed grant");
        }
    }
    set_session_user(connection.connection(), "nina");
    // Taking on another role is a session command the query DSL has no form
    // for.
    diesel::sql_query("SET ROLE app").execute(connection.connection()).expect("act as app");
    connection
}

/// The translated schema on SQLite, seeded through the backing tables under
/// the RLS exemption, then with `nina` signed in.
fn replica(translated: &[String], seeded: &[(&str, &str)]) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    definer_app_user_utils::register_nondeterministic_impl(&mut connection, || Some("nina"))
        .expect("register the signed-in user");
    definer_write_exempt_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the seed");
    for statement in translated {
        diesel::connection::SimpleConnection::batch_execute(&mut connection, statement)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    if !seeded.is_empty() {
        diesel::insert_into(schema::organizations_rls::table)
            .values((
                schema::organizations_rls::id.eq("org2"),
                schema::organizations_rls::created_by.eq("nina"),
            ))
            .execute(&mut connection)
            .expect("seed org2");
        for &(principal, granted) in seeded {
            diesel::insert_into(schema::organization_grants_rls::table)
                .values((
                    schema::organization_grants_rls::organization_id.eq("org2"),
                    schema::organization_grants_rls::principal_id.eq(principal),
                    schema::organization_grants_rls::role.eq(granted),
                ))
                .execute(&mut connection)
                .expect("seed grant");
        }
    }
    definer_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

fn found_org3<C>(connection: &mut C) -> Outcome
where
    C: Connection,
    diesel::dsl::Values<
        diesel::dsl::insert_into<schema::organizations::table>,
        (
            diesel::dsl::Eq<schema::organizations::id, &'static str>,
            diesel::dsl::Eq<schema::organizations::created_by, &'static str>,
        ),
    >: diesel::query_dsl::methods::ExecuteDsl<C>,
{
    Outcome::of(
        &diesel::insert_into(schema::organizations::table)
            .values((
                schema::organizations::id.eq("org3"),
                schema::organizations::created_by.eq("nina"),
            ))
            .execute(connection),
    )
}

fn pg_grants_held(connection: &mut PgConnection) -> Vec<Grant> {
    // Reset so the read sees every row, as the backing table does on SQLite.
    diesel::sql_query("RESET ROLE").execute(connection).expect("reset role");
    use schema::organization_grants::dsl::*;
    organization_grants
        .select((organization_id, principal_id, role))
        .order((organization_id, principal_id))
        .load(connection)
        .expect("read grants")
}

fn sqlite_grants_held(connection: &mut SqliteConnection) -> Vec<Grant> {
    use schema::organization_grants_rls::dsl::*;
    organization_grants_rls
        .select((organization_id, principal_id, role))
        .order((organization_id, principal_id))
        .load(connection)
        .expect("read grants")
}

/// Nina grants nora admin of `org3` herself, which the grant policy refuses.
fn grant_nora<C>(connection: &mut C) -> Outcome
where
    C: Connection,
    diesel::dsl::Values<
        diesel::dsl::insert_into<schema::organization_grants::table>,
        (
            diesel::dsl::Eq<schema::organization_grants::organization_id, &'static str>,
            diesel::dsl::Eq<schema::organization_grants::principal_id, &'static str>,
            diesel::dsl::Eq<schema::organization_grants::role, &'static str>,
        ),
    >: diesel::query_dsl::methods::ExecuteDsl<C>,
{
    Outcome::of(
        &diesel::insert_into(schema::organization_grants::table)
            .values((
                schema::organization_grants::organization_id.eq("org3"),
                schema::organization_grants::principal_id.eq("nora"),
                schema::organization_grants::role.eq("admin"),
            ))
            .execute(connection),
    )
}

#[test]
fn a_bypassing_owner_founds_the_organization_the_caller_inserts() {
    let scenario = FOUNDED_BY_BYPASSING_OWNER;
    let mut pg = postgres(&scenario, &[]);
    let mut sqlite = replica(&translate(&scenario.source()).expect("translate"), &[]);

    assert_eq!(found_org3(pg.connection()), Outcome::Accepted);
    assert_eq!(found_org3(&mut sqlite), Outcome::Accepted);
    // The owner's rights end with the trigger body.
    assert_eq!(grant_nora(pg.connection()), Outcome::Refused);
    assert_eq!(grant_nora(&mut sqlite), Outcome::Refused);
    let backing = diesel::insert_into(schema::organization_grants_rls::table)
        .values((
            schema::organization_grants_rls::organization_id.eq("org3"),
            schema::organization_grants_rls::principal_id.eq("nora"),
            schema::organization_grants_rls::role.eq("admin"),
        ))
        .execute(&mut sqlite);
    assert_eq!(Outcome::of(&backing), Outcome::Refused);

    let founded = vec![("org3".to_owned(), "nina".to_owned(), "admin".to_owned())];
    assert_eq!(pg_grants_held(pg.connection()), founded);
    assert_eq!(sqlite_grants_held(&mut sqlite), founded);
}

#[test]
fn an_owner_the_policies_bind_founds_nothing() {
    let scenario = FOUNDED_BY_BOUND_OWNER;
    let mut pg = postgres(&scenario, &[]);
    assert_eq!(found_org3(pg.connection()), Outcome::Refused);

    let message = translate(&scenario.source())
        .expect_err("SQLite cannot apply the owner's policies")
        .to_string();
    assert!(
        message.contains("trigger_bound_owner") && message.contains("organization_grants"),
        "{message}"
    );
}

#[test]
fn a_trigger_naming_its_function_in_another_database_is_refused() {
    let source = [
        TABLES,
        "CREATE FUNCTION authz.noop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER organizations_noop BEFORE INSERT ON organizations
           FOR EACH ROW EXECUTE FUNCTION elsewhere.authz.noop();",
    ]
    .concat();
    let pg = apply(fresh_database().connection(), &source)
        .expect_err("PostgreSQL refuses it")
        .to_string();
    assert!(pg.contains("cross-database references are not implemented"), "{pg}");
    let message = Pg2Sqlite::default()
        .sql(&source)
        .and_then(|batch| batch.translate_to_sql(&options()))
        .expect_err("pg2sqlite refuses it")
        .to_string();
    assert!(message.contains("elsewhere.authz.noop"), "{message}");
}
