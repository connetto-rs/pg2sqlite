//! Triggers the acting role can never fire.
//!
//! A trigger fires on the replica only for a write the acting role makes,
//! directly with the privilege for its event, or through a function it may
//! execute, a trigger it fires or a foreign key action. One it can never fire
//! is left off the replica with what its function writes.

use diesel::RunQueryDsl;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::acting::ActingAs};

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["anon"], []))
        .acting_as("anon")
}

/// `pg` after a schema where `anon` reads `organizations` and `resources`,
/// holds no privilege on `user_grants`, and an insert into `resources` grants
/// its creator `admin` through `user_grants`, which stamps the organization.
fn script(pg: &str) -> String {
    script_with(true, pg)
}

/// [`script`], with `user_grants_founded` only when `founded`.
fn script_with(founded: bool, pg: &str) -> String {
    let founded = if founded {
        "CREATE TRIGGER user_grants_founded AFTER INSERT ON user_grants
             FOR EACH ROW EXECUTE FUNCTION stamp_founded_at();"
    } else {
        ""
    };
    format!(
        "CREATE ROLE anon;
         CREATE ROLE writer;
         CREATE TABLE organizations (id INTEGER PRIMARY KEY, founded_at TIMESTAMPTZ);
         CREATE TABLE resources (
             id INTEGER PRIMARY KEY,
             organization_id INTEGER NOT NULL,
             kind TEXT NOT NULL,
             created_by INTEGER
         );
         CREATE TABLE user_grants (
             resource_id INTEGER NOT NULL,
             organization_id INTEGER NOT NULL,
             user_id INTEGER,
             role TEXT NOT NULL
         );
         GRANT SELECT ON organizations, resources TO anon;
         GRANT SELECT, UPDATE ON organizations TO writer;
         GRANT SELECT, INSERT ON resources, user_grants TO writer;
         CREATE FUNCTION stamp_founded_at() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             UPDATE organizations SET founded_at = now()
                 WHERE id = NEW.organization_id AND founded_at IS NULL;
             RETURN NULL;
         END
         $$;
         ALTER FUNCTION stamp_founded_at() OWNER TO writer;
         {founded}
         CREATE FUNCTION grant_creator_admin() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO user_grants VALUES (NEW.id, NEW.organization_id, NEW.created_by, 'admin');
             RETURN NULL;
         END
         $$;
         ALTER FUNCTION grant_creator_admin() OWNER TO writer;
         CREATE TRIGGER resources_creator_admin AFTER INSERT ON resources
             FOR EACH ROW EXECUTE FUNCTION grant_creator_admin();
         {pg}"
    )
}

fn refusal(pg: &str) -> String {
    helpers::translate_pg(&script(pg), &options())
        .expect_err("the schema should be refused")
        .to_string()
}

/// Whether `statements` create the SQLite trigger `name`.
fn creates_trigger(statements: &[String], name: &str) -> bool {
    statements.iter().any(|statement| {
        statement.starts_with("CREATE TRIGGER") && statement.contains(&format!("{name} "))
    })
}

#[test]
fn a_trigger_the_acting_role_fires_by_its_privilege_is_refused() {
    let message = refusal("GRANT INSERT ON resources TO anon;");
    for named in ["user_grants_founded", "anon reads organizations"] {
        assert!(message.contains(named), "{message}");
    }
}

const POSITIVE: &str = "CREATE ROLE anon;
     CREATE TABLE a (id INTEGER PRIMARY KEY, v INTEGER);
     CREATE TABLE b (id INTEGER PRIMARY KEY, v INTEGER);
     GRANT SELECT ON a, b TO anon;
     CREATE FUNCTION check_positive() RETURNS trigger LANGUAGE plpgsql AS $$
     BEGIN
         IF NEW.v < 0 THEN RAISE EXCEPTION 'negative'; END IF;
         RETURN NULL;
     END $$;";

#[test]
fn a_function_whose_writes_cannot_be_read_fires_every_trigger() {
    let statements = helpers::translate_pg_parserdb(
        &format!(
            "{POSITIVE}
             CREATE FUNCTION non_empty(label TEXT) RETURNS BOOLEAN LANGUAGE c STRICT
                 AS '$libdir/labels', 'non_empty';
             CREATE TRIGGER positive AFTER INSERT ON a
                 FOR EACH ROW EXECUTE FUNCTION check_positive();"
        ),
        &options().with_user_defined_functions(["non_empty"]),
    )
    .expect("the schema translates");
    assert!(creates_trigger(&statements, "positive"), "{statements:#?}");
}

#[test]
fn a_later_revoke_leaving_the_role_unable_to_fire_the_trigger_drops_it() {
    let granted = "GRANT INSERT ON resources TO anon;";
    let statements = helpers::translate_pg(&script_with(false, granted), &options())
        .expect("the schema translates");
    assert!(creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");

    let mut connection = helpers::apply_with_options(
        &script_with(false, &format!("{granted} REVOKE INSERT ON resources FROM anon;")),
        &options(),
    )
    .expect("the script runs on SQLite");
    let remaining = diesel::sql_query(
        "SELECT count(*) AS count FROM sqlite_master
         WHERE type = 'trigger' AND name = 'resources_creator_admin'",
    )
    .get_result::<helpers::Count>(&mut connection)
    .expect("count the triggers")
    .count;
    assert_eq!(remaining, 0);
}
