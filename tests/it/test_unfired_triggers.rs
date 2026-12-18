//! Triggers the acting role can never fire.
//!
//! A trigger fires on the replica only for a write the acting role makes,
//! directly with the privilege for its event, or through a function it may
//! execute, a trigger it fires or a foreign key action. One it can never fire
//! is left off the replica with what its function writes.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["anon"], []))
        .with_acting_role("anon")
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

fn translated(pg: &str) -> Vec<String> {
    helpers::translate_pg(&script(pg), &options()).expect("the schema translates")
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
fn a_trigger_the_acting_role_never_fires_is_left_off_the_replica() {
    let statements = translated("");
    assert!(!creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");
}

#[test]
fn a_trigger_the_acting_role_fires_by_its_privilege_is_refused() {
    let message = refusal("GRANT INSERT ON resources TO anon;");
    for named in ["user_grants_founded", "anon reads organizations"] {
        assert!(message.contains(named), "{message}");
    }
}

#[test]
fn a_privilege_for_another_event_does_not_fire_the_trigger() {
    let statements = translated("GRANT UPDATE (kind) ON resources TO anon;");
    assert!(!creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");
}

#[test]
fn a_trigger_reached_through_a_definer_function_the_role_executes_is_refused() {
    let message = refusal(
        "CREATE FUNCTION fork_resource(source INTEGER) RETURNS VOID
         LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO resources (id, organization_id, kind)
                 SELECT id + 1000, organization_id, 'fork' FROM resources WHERE id = source;
         END
         $$;
         ALTER FUNCTION fork_resource(INTEGER) OWNER TO writer;
         GRANT EXECUTE ON FUNCTION fork_resource(INTEGER) TO anon;",
    );
    assert!(message.contains("user_grants_founded"), "{message}");

    // A function the role may not execute reaches nothing.
    let statements = translated(
        "CREATE FUNCTION fork_resource(source INTEGER) RETURNS VOID
         LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO resources (id, organization_id, kind)
                 SELECT id + 1000, organization_id, 'fork' FROM resources WHERE id = source;
         END
         $$;
         ALTER FUNCTION fork_resource(INTEGER) OWNER TO writer;
         REVOKE ALL ON FUNCTION fork_resource(INTEGER) FROM PUBLIC;",
    );
    assert!(!creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");
}

#[test]
fn a_trigger_reached_through_a_trigger_the_role_fires_is_refused() {
    let message = refusal(
        "CREATE TABLE fork_requests (source INTEGER NOT NULL);
         GRANT SELECT, INSERT ON fork_requests TO anon;
         CREATE FUNCTION fork_requested() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO resources (id, organization_id, kind)
                 SELECT id + 1000, organization_id, 'fork' FROM resources WHERE id = NEW.source;
             RETURN NULL;
         END
         $$;
         ALTER FUNCTION fork_requested() OWNER TO writer;
         CREATE TRIGGER fork_requests_forked AFTER INSERT ON fork_requests
             FOR EACH ROW EXECUTE FUNCTION fork_requested();",
    );
    assert!(message.contains("user_grants_founded"), "{message}");
}

#[test]
fn a_write_of_the_batch_firing_a_trigger_left_off_the_replica_is_denied() {
    let message = refusal("INSERT INTO resources VALUES (1, 1, 'fork', 7);");
    assert!(message.contains("permission denied for table resources"), "{message}");
}

/// The statements `pg` translates to once [`script_with`] without
/// `user_grants_founded`, and with `initial`, is in place.
fn translated_after(initial: &str, pg: &str) -> Vec<String> {
    translated_on(&script_with(false, initial), pg)
}

/// The statements `pg` translates to once `seed` is in place.
fn translated_on(seed: &str, pg: &str) -> Vec<String> {
    let seed = Pg2Sqlite::default().sql(seed).expect("parse").build_schema().expect("build");
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql_with_schema(&seed, &options())
        .expect("translate")
        .into_vec()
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

/// Whether `statements` create the queue of deferred checks.
fn creates_deferred_queue(statements: &[String]) -> bool {
    statements.iter().any(|statement| {
        statement.starts_with("CREATE TABLE") && statement.contains("pg2sqlite_deferred_checks ")
    })
}

#[test]
fn a_trigger_of_the_same_name_on_a_table_the_role_writes_stays_on_the_replica() {
    let statements = helpers::translate_pg(
        &format!(
            "{POSITIVE}
             GRANT INSERT ON b TO anon;
             CREATE TRIGGER positive AFTER INSERT ON a
                 FOR EACH ROW EXECUTE FUNCTION check_positive();
             CREATE CONSTRAINT TRIGGER positive AFTER INSERT ON b
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_positive();"
        ),
        &options(),
    )
    .expect("the schema translates");
    assert!(creates_deferred_queue(&statements), "{statements:#?}");
}

#[test]
fn a_later_grant_firing_a_seeded_deferred_trigger_queues_its_checks() {
    let seed = format!(
        "{POSITIVE}
         CREATE CONSTRAINT TRIGGER positive AFTER INSERT ON b
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_positive();"
    );
    let statements = translated_on(&seed, "GRANT INSERT ON b TO anon;");
    assert!(creates_deferred_queue(&statements), "{statements:#?}");
}

#[test]
fn a_function_whose_writes_cannot_be_read_fires_every_trigger() {
    let statements = helpers::translate_pg(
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
fn a_later_grant_letting_the_role_fire_the_trigger_emits_it() {
    // Without `user_grants_founded`, what the trigger writes stays off the
    // replica, so the trigger translates once the role fires it.
    let statements = translated_after("", "GRANT INSERT ON resources TO anon;");
    assert!(creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");

    let forking = "CREATE TABLE fork_requests (source INTEGER NOT NULL);
         GRANT SELECT ON fork_requests TO anon;
         CREATE FUNCTION fork_requested() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO resources (id, organization_id, kind)
                 SELECT id + 1000, organization_id, 'fork' FROM resources WHERE id = NEW.source;
             RETURN NULL;
         END
         $$;
         ALTER FUNCTION fork_requested() OWNER TO writer;
         CREATE TRIGGER fork_requests_forked AFTER INSERT ON fork_requests
             FOR EACH ROW EXECUTE FUNCTION fork_requested();";
    let statements = translated_after(forking, "GRANT INSERT ON fork_requests TO anon;");
    assert!(creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");
}

#[test]
fn a_later_revoke_leaving_the_role_unable_to_fire_the_trigger_drops_it() {
    let granted = "GRANT INSERT ON resources TO anon;";
    let statements = helpers::translate_pg(&script_with(false, granted), &options())
        .expect("the schema translates");
    assert!(creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");

    let statements = translated_after(granted, "REVOKE INSERT ON resources FROM anon;");
    assert!(
        statements.iter().any(|statement| {
            statement.starts_with("DROP TRIGGER") && statement.contains("resources_creator_admin")
        }),
        "{statements:#?}"
    );
    assert!(!creates_trigger(&statements, "resources_creator_admin"), "{statements:#?}");
}
