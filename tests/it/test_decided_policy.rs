//! A policy condition the acting role decides, read as PostgreSQL runs it,
//! which never runs the branch the condition rules out.

use diesel::prelude::*;
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, postgres_error},
};
use sql_traits::structs::Deployment;
use sqlstate::pg;

use crate::helpers;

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

/// The translation for `role`'s replica.
fn options(role: &str) -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_deployment(Deployment::new("web", ["app", "bot"], []).expect("a valid deployment"))
        .with_acting_role(role)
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
    Pg2Sqlite::default()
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
    match Pg2Sqlite::default().sql(script).expect("parse").translate_to_sql(&options(role)) {
        Err(Error::TranslationRefusal(refusal)) => refusal.detail().to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// `bot`'s replica leaves `blocks` out, which PostgreSQL never reads for
/// `bot`, so its reads and moves pass whatever `blocks` holds.
#[test]
fn a_branch_the_acting_role_rules_out_reads_nothing() {
    for condition in [UNBLOCKED, "current_setting('role') = 'bot' OR (SELECT authz.unblocked())"] {
        let mut connection = replica(&script(condition, "app, bot"), "bot", None);
        assert_eq!(shown(&mut connection), (vec![1, 2, 3], vec![1, 2, 3]), "{condition}");
        move_to(&mut connection, 2, 3).expect("the move runs");
        assert_eq!(parents(&mut connection), [Some(1), Some(3), Some(1)], "{condition}");
    }
}

/// For `app` the condition leaves the call, which hides every row once
/// `blocks` holds one.
#[test]
fn the_branch_the_acting_role_keeps_still_decides() {
    let mut connection = replica(&script(UNBLOCKED, "app, bot"), "app", None);
    assert_eq!(shown(&mut connection), (vec![1, 2, 3], vec![1, 2, 3]));
    move_to(&mut connection, 2, 3).expect("the move runs");
    assert_eq!(parents(&mut connection), [Some(1), Some(3), Some(1)]);

    let mut connection = replica(&script(UNBLOCKED, "app, bot"), "app", Some(7));
    assert_eq!(shown(&mut connection), (Vec::new(), Vec::new()));
    assert_eq!(move_to(&mut connection, 2, 3).expect("the update runs"), 0);
    assert_eq!(parents(&mut connection), [Some(1); 3]);
}

/// [`script`] where `keeper` may not read `blocks`, so `authz.unblocked()`
/// raises.
fn raising_script(condition: &str) -> String {
    script(condition, "app, bot")
        .replace("GRANT SELECT ON blocks TO app, keeper;", "GRANT SELECT ON blocks TO app;")
}

/// PostgreSQL runs the terms of `OR` left to right up to the first `TRUE`.
#[test]
fn a_helper_that_may_raise_after_a_decided_true_term_is_dropped() {
    let after_a_false_term = format!("(SELECT authz.caller_kind()) = 'app' OR {UNBLOCKED}");
    for condition in [UNBLOCKED, after_a_false_term.as_str()] {
        let mut connection = replica(&raising_script(condition), "bot", None);
        assert_eq!(shown(&mut connection), (vec![1, 2, 3], vec![1, 2, 3]), "{condition}");
        move_to(&mut connection, 2, 3).expect("the move runs");
        assert_eq!(parents(&mut connection), [Some(1), Some(3), Some(1)], "{condition}");
    }
}

/// PostgreSQL runs an `AND` term of an `OR` left to right up to the first
/// `FALSE`, so a conjunct the acting role decides `FALSE` drops its term.
#[test]
fn a_term_a_decided_false_conjunct_rules_out_is_dropped() {
    let alone = translated(&raising_script("parent_id > 0"), "bot");
    for term in [
        "(SELECT authz.caller_kind()) = 'app' AND id > 1 AND parent_id = 1",
        "(SELECT authz.caller_kind()) = 'app' AND (SELECT authz.unblocked())",
    ] {
        for condition in
            [format!("parent_id > 0 OR ({term})"), format!("({term}) OR parent_id > 0")]
        {
            assert_eq!(translated(&raising_script(&condition), "bot"), alone, "{condition}");
        }
    }
}

/// A conjunct that may raise left of the decided one still runs.
#[test]
fn a_helper_that_may_raise_before_a_decided_false_conjunct_stays() {
    let script = raising_script(
        "parent_id > 0 OR ((SELECT authz.unblocked()) AND (SELECT authz.caller_kind()) = 'app')",
    );
    let detail = refusal(&script, "bot");
    assert!(detail.contains("unblocked") && detail.contains("blocks"), "{detail}");
}

/// A term that may raise left of the decided one still runs.
#[test]
fn a_helper_that_may_raise_before_a_decided_true_term_stays() {
    let script =
        raising_script("(SELECT authz.unblocked()) OR (SELECT authz.caller_kind()) NOT IN ('app')");
    let detail = refusal(&script, "bot");
    assert!(detail.contains("unblocked") && detail.contains("blocks"), "{detail}");
}

/// PostgreSQL checks `EXECUTE` on every function a statement calls before
/// running any branch of it.
#[test]
fn a_branch_the_acting_role_rules_out_keeps_its_execute_check() {
    let detail = refusal(&script(UNBLOCKED, "app"), "bot");
    assert!(detail.contains("unblocked") && detail.contains("lacks EXECUTE"), "{detail}");
}

/// PostgreSQL checks `SELECT` on every relation a statement names before
/// running any branch of it, so `bot`'s read of `blocks`, which its replica
/// leaves out, fails.
#[test]
fn a_condition_naming_a_relation_keeps_every_branch() {
    let condition =
        "(SELECT authz.caller_kind()) NOT IN ('app') OR NOT EXISTS (SELECT 1 FROM blocks)";
    let mut connection =
        helpers::apply_with_options(&script(condition, "app, bot"), &options("bot"))
            .expect("the script applies");
    let read = resources::table.select(resources::id).load::<i32>(&mut connection);
    assert!(read.is_err_and(|error| error.to_string().contains("blocks")));
}

/// The SQLSTATE PostgreSQL reports for the refusal `result` carries.
fn sqlstate(result: QueryResult<usize>) -> sqlstate::SqlState {
    match result {
        Err(diesel::result::Error::DatabaseError(_, information)) => {
            postgres_error(information.message())
                .unwrap_or_else(|| panic!("not a PostgreSQL refusal: {}", information.message()))
                .sqlstate()
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A move `mover`'s `WITH CHECK` refuses for `app`, whom `blocks` keeps out
/// only after the row is read.
#[test]
fn a_write_the_kept_branch_refuses_is_refused() {
    let condition = "(SELECT authz.caller_kind()) NOT IN ('app') OR (SELECT authz.unblocked()) OR parent_id <> 3";
    let script = script(condition, "app, bot");
    let mut connection = replica(&script, "app", Some(7));
    assert_eq!(sqlstate(move_to(&mut connection, 2, 3)), pg::INSUFFICIENT_PRIVILEGE);
    let mut connection = replica(&script, "bot", None);
    move_to(&mut connection, 2, 3).expect("the move runs");
    assert_eq!(parents(&mut connection), [Some(1), Some(3), Some(1)]);
}
