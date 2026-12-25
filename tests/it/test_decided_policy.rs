//! A policy condition the acting role decides, read as PostgreSQL runs it,
//! which never runs the branch the condition rules out.

use diesel::prelude::*;
use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};
use sql_traits::structs::Deployment;

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
};

diesel::define_sql_function! {
    /// Whether the server is delivering rows past the generated guards.
    fn server_delivery() -> diesel::sql_types::Bool;
}

diesel::table! {
    /// The storage behind `resources`.
    resources_rls (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// The resources the caller reads under its own policies.
    resources (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// The moves the caller makes as `mover`.
    resource_moves (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// The callers kept out.
    blocks (id) {
        /// Primary key.
        id -> Integer,
    }
}

const UNBLOCKED: &str = "(SELECT authz.caller_kind()) NOT IN ('app') OR (SELECT authz.unblocked())";

/// A schema whose policies on `resources` hold `app`, directly and through
/// `mover`'s view, to `condition`, where `authz.unblocked()` reads `blocks`,
/// which only `app` may read, and `granted` names who may call it.
fn script(condition: &str, granted: &str) -> String {
    format!(
        "CREATE ROLE web; CREATE ROLE app; CREATE ROLE bot; CREATE ROLE mover; CREATE ROLE keeper;
         CREATE SCHEMA authz;
         GRANT USAGE ON SCHEMA authz TO app, bot, mover;
         CREATE FUNCTION authz.caller_kind() RETURNS TEXT LANGUAGE sql STABLE
           SET search_path = pg_catalog, pg_temp AS $$ SELECT current_setting('role') $$;
         CREATE TABLE blocks (id INT PRIMARY KEY);
         GRANT SELECT ON blocks TO app, keeper;
         CREATE FUNCTION authz.unblocked() RETURNS BOOLEAN LANGUAGE sql STABLE SECURITY DEFINER
           SET search_path = pg_catalog, pg_temp
           AS $$ SELECT NOT EXISTS (SELECT 1 FROM public.blocks) $$;
         ALTER FUNCTION authz.unblocked() OWNER TO keeper;
         REVOKE EXECUTE ON FUNCTION authz.unblocked() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION authz.unblocked() TO {granted};
         CREATE TABLE resources (id INT PRIMARY KEY, parent_id INT);
         ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
         CREATE POLICY resources_read ON resources FOR SELECT TO app, bot USING (TRUE);
         CREATE POLICY resources_unblocked ON resources AS RESTRICTIVE FOR ALL TO app, bot
           USING ({condition});
         CREATE POLICY mover_all ON resources FOR ALL TO mover USING (TRUE);
         CREATE POLICY mover_unblocked ON resources AS RESTRICTIVE FOR ALL TO mover
           USING ({condition}) WITH CHECK ({condition});
         GRANT SELECT ON resources TO app, bot;
         GRANT SELECT, UPDATE (parent_id) ON resources TO mover;
         CREATE VIEW resource_moves WITH (check_option = cascaded, security_barrier = true) AS
           SELECT id, parent_id FROM resources WHERE parent_id > 0;
         ALTER VIEW resource_moves OWNER TO mover;
         GRANT SELECT, UPDATE (parent_id) ON resource_moves TO app, bot;"
    )
}

/// The translation of a deployment acting as `role` alone.
fn options(role: &str) -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_deployment(Deployment::new("web", [role], []).expect("a valid deployment"))
        .acting_as(role)
}

/// `role`'s replica of `script`, holding resources 1 to 3 under resource 1,
/// with `blocked` kept out where the replica keeps `blocks`.
fn replica(script: &str, role: &str, blocked: Option<i32>) -> SqliteConnection {
    let mut connection =
        helpers::apply_with_options(script, &options(role)).expect("the script applies");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    diesel::insert_into(resources_rls::table)
        .values(
            &(1..=3)
                .map(|id| (resources_rls::id.eq(id), resources_rls::parent_id.eq(Some(1))))
                .collect::<Vec<_>>(),
        )
        .execute(&mut connection)
        .expect("seed the storage");
    if let Some(blocked) = blocked {
        diesel::insert_into(blocks::table)
            .values(blocks::id.eq(blocked))
            .execute(&mut connection)
            .expect("seed the blocks");
    }
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

/// The resources the caller reads, directly and through the view.
fn shown(connection: &mut SqliteConnection) -> (Vec<i32>, Vec<i32>) {
    let direct = resources::table
        .select(resources::id)
        .order(resources::id)
        .load(connection)
        .expect("the table reads");
    let moves = resource_moves::table
        .select(resource_moves::id)
        .order(resource_moves::id)
        .load(connection)
        .expect("the view reads");
    (direct, moves)
}

fn move_to(connection: &mut SqliteConnection, id: i32, parent: i32) -> QueryResult<usize> {
    diesel::update(resource_moves::table.filter(resource_moves::id.eq(id)))
        .set(resource_moves::parent_id.eq(parent))
        .execute(connection)
}

/// The parent of each stored resource.
fn parents(connection: &mut SqliteConnection) -> Vec<Option<i32>> {
    resources_rls::table
        .select(resources_rls::parent_id)
        .order(resources_rls::id)
        .load(connection)
        .expect("the storage reads")
}

/// The statements translating `script` for `role` emits.
fn translated(script: &str, role: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(script)
        .expect("parse")
        .translate_to_sql(&options(role))
        .expect("the script translates")
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// The refusal translating `script` for `role` meets.
fn refusal(script: &str, role: &str) -> String {
    match BothCatalogs::default().sql(script).expect("parse").translate_to_sql(&options(role)) {
        Err(Error::TranslationRefusal(refusal)) => refusal.detail().to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// [`script`] where `keeper` may not read `blocks`, so `authz.unblocked()`
/// raises.
fn raising_script(condition: &str) -> String {
    script(condition, "app, bot")
        .replace("GRANT SELECT ON blocks TO app, keeper;", "GRANT SELECT ON blocks TO app;")
}

#[test]
fn role_decisions_drop_only_helpers_that_cannot_run_before_them() {
    enum Expected<'case> {
        Executes((Vec<i32>, Vec<i32>), [Option<i32>; 3]),
        Output(&'case [String]),
        Refusal(&'static str, &'static str),
    }
    let baseline = translated(&raising_script("parent_id > 0"), "bot");
    let after_a_false_term = format!("(SELECT authz.caller_kind()) = 'app' OR {UNBLOCKED}");
    for (condition, expected) in [
        (
            UNBLOCKED,
            Expected::Executes((vec![1, 2, 3], vec![1, 2, 3]), [Some(1), Some(3), Some(1)]),
        ),
        (
            after_a_false_term.as_str(),
            Expected::Executes((vec![1, 2, 3], vec![1, 2, 3]), [Some(1), Some(3), Some(1)]),
        ),
        (
            "parent_id > 0 OR ((SELECT authz.caller_kind()) = 'app' AND id > 1 AND parent_id = 1)",
            Expected::Output(&baseline),
        ),
        (
            "((SELECT authz.caller_kind()) = 'app' AND id > 1 AND parent_id = 1) OR parent_id > 0",
            Expected::Output(&baseline),
        ),
        (
            "parent_id > 0 OR ((SELECT authz.caller_kind()) = 'app' AND (SELECT authz.unblocked()))",
            Expected::Output(&baseline),
        ),
        (
            "((SELECT authz.caller_kind()) = 'app' AND (SELECT authz.unblocked())) OR parent_id > 0",
            Expected::Output(&baseline),
        ),
        (
            "parent_id > 0 OR ((SELECT authz.unblocked()) AND (SELECT authz.caller_kind()) = 'app')",
            Expected::Refusal("unblocked", "blocks"),
        ),
        (
            "(SELECT authz.unblocked()) OR (SELECT authz.caller_kind()) NOT IN ('app')",
            Expected::Refusal("unblocked", "blocks"),
        ),
    ] {
        match expected {
            Expected::Executes(visible, expected_parents) => {
                let mut connection = replica(&raising_script(condition), "bot", None);
                assert_eq!(shown(&mut connection), visible, "{condition}");
                move_to(&mut connection, 2, 3)
                    .unwrap_or_else(|error| panic!("{condition} {error}"));
                assert_eq!(parents(&mut connection), expected_parents, "{condition}");
            }
            Expected::Output(baseline) => {
                assert_eq!(translated(&raising_script(condition), "bot"), baseline, "{condition}");
            }
            Expected::Refusal(function, relation) => {
                let detail = refusal(&raising_script(condition), "bot");
                assert!(
                    detail.contains(function) && detail.contains(relation),
                    "{condition} {detail}"
                );
            }
        }
    }
}
