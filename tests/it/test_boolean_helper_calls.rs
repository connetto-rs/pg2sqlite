//! A policy calling a boolean SQL helper whose body reads tables is refused
//! wherever its translation would answer differently from PostgreSQL: an
//! owner the table's policies bind, whether the helper's own or the one the
//! definer body calling an invoker helper runs as, an owner or caller lacking
//! `SELECT` on a table or on a column the body reads, a table the replica
//! leaves out, a helper calling itself, a setting the helper pins and a
//! function in its body reads, a `WITH` query named after a table with
//! row-level security, and a call where SQLite takes no subquery. Any other
//! call reads the helper function holding the body, which takes each argument
//! once.

use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};

use crate::helpers::{
    self,
    acting::ActingAs,
    deployment::{deployment, scalar},
};

/// The roles, with `{OWNER_ATTRIBUTES}` standing for what the helpers'
/// owner is granted beyond its login.
const ROLES: &str = "
CREATE ROLE app NOLOGIN;
CREATE ROLE archive_owner NOLOGIN {OWNER_ATTRIBUTES};
CREATE SCHEMA authz;
GRANT USAGE ON SCHEMA authz TO app, archive_owner;
CREATE TABLE resources (id UUID PRIMARY KEY, archived_at TIMESTAMPTZ);
CREATE TABLE resource_parents (id UUID PRIMARY KEY, parent_id UUID NOT NULL);
ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
";

/// A helper reading `resources` and walking `resource_parents`.
const HELPER: &str = "
CREATE FUNCTION authz.is_archived(resource UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT EXISTS (
    SELECT 1 FROM public.resources r
    WHERE r.id = resource AND r.archived_at IS NOT NULL
  ) OR EXISTS (
    SELECT 1 FROM public.resource_parents edge
    JOIN public.resources parent ON parent.id = edge.parent_id
    WHERE edge.id = resource AND parent.archived_at IS NOT NULL
  )
$$;
ALTER FUNCTION authz.is_archived(UUID) OWNER TO archive_owner;
GRANT EXECUTE ON FUNCTION authz.is_archived(UUID) TO app;
";

const READ: &str = "
GRANT SELECT ON resources TO app;
CREATE POLICY resources_read ON resources FOR SELECT TO app USING (NOT authz.is_archived(id));
";

fn options() -> Pg2SqliteOptions {
    without_acting_role().with_deployment(deployment(["app"], [])).acting_as("app")
}

fn without_acting_role() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_uuid_representation(UuidRepresentation::Text)
}

/// The refusal translating `document`, which has to be one.
fn refusal(document: &str) -> String {
    refusal_with(document, &options())
}

fn refusal_with(document: &str, options: &Pg2SqliteOptions) -> String {
    match helpers::translate_pg(document, options) {
        Ok(statements) => panic!("translated where a refusal was due: {statements:#?}"),
        Err(error) => error.to_string(),
    }
}

fn roles(owner_attributes: &str) -> String {
    ROLES.replace("{OWNER_ATTRIBUTES}", owner_attributes)
}

/// Every grant the helper's body needs, to the owner and the caller.
const GRANTS: &str = "
GRANT SELECT ON resources, resource_parents TO archive_owner;
GRANT SELECT ON resource_parents TO app;
";

#[test]
fn an_owner_the_policies_bind_is_refused() {
    let error = refusal(&format!("{}{HELPER}{GRANTS}{READ}", roles("")));
    assert!(
        error.contains("is_archived") && error.contains("archive_owner") && error.contains("bind"),
        "{error}"
    );
}

#[test]
fn an_owner_lacking_select_is_refused() {
    let error = refusal(&format!(
        "{}{HELPER}GRANT SELECT ON resources TO archive_owner; GRANT SELECT ON resource_parents TO \
         app;{READ}",
        roles("BYPASSRLS")
    ));
    assert!(error.contains("resource_parents") && error.contains("lacks SELECT"), "{error}");
}

/// PostgreSQL reads the value the helper pins for its own duration where a
/// function its body calls reads the setting, which in place of the call
/// would read the caller's.
#[test]
fn a_setting_the_helper_pins_and_a_function_in_its_body_reads_is_refused() {
    let pinned = "
CREATE FUNCTION authz.scope() RETURNS TEXT LANGUAGE sql STABLE AS $$
  SELECT current_setting('app.scope')
$$;
CREATE FUNCTION authz.is_archived(resource UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE SECURITY DEFINER SET app.scope = 'archive' AS $$
  SELECT EXISTS (
    SELECT 1 FROM public.resources r
    WHERE r.id = resource AND r.archived_at IS NOT NULL AND authz.scope() = 'archive'
  )
$$;
ALTER FUNCTION authz.is_archived(UUID) OWNER TO archive_owner;
GRANT EXECUTE ON FUNCTION authz.is_archived(UUID) TO app;
GRANT EXECUTE ON FUNCTION authz.scope() TO app, archive_owner;
";
    let error = refusal_with(
        &format!("{}{pinned}{GRANTS}{READ}", roles("BYPASSRLS")),
        &options()
            .with_deployment(deployment(["app"], [scalar("app.scope", "text")]))
            .with_session_variable(SessionVariableMapping::new("app.scope", "app_scope")),
    );
    assert!(error.contains("is_archived") && error.contains("own duration"), "{error}");
}

/// The translation reads the table with row-level security through its
/// backing table, which a `WITH` query of the same name would take.
#[test]
fn a_with_query_named_after_a_table_with_row_level_security_is_refused() {
    let shadowing = "
CREATE FUNCTION authz.is_archived(resource UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT EXISTS (
    WITH resources AS (SELECT resource AS id)
    SELECT 1 FROM resources JOIN public.resource_parents edge ON edge.id = resources.id
  )
$$;
ALTER FUNCTION authz.is_archived(UUID) OWNER TO archive_owner;
GRANT EXECUTE ON FUNCTION authz.is_archived(UUID) TO app;
";
    let error = refusal(&format!("{}{shadowing}{GRANTS}{READ}", roles("BYPASSRLS")));
    assert!(error.contains("names a WITH query resources"), "{error}");
}

#[test]
fn a_call_in_a_check_constraint_is_refused() {
    let error = refusal(&format!(
        "{}{HELPER}{GRANTS}CREATE TABLE notes (resource UUID CHECK (NOT \
         authz.is_archived(resource))); GRANT SELECT ON notes TO app;",
        roles("BYPASSRLS")
    ));
    assert!(error.contains("is_archived") && error.contains("subquery"), "{error}");
}
