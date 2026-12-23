//! Pins the subquery qualifier-rewrite path in the RLS expression transformer.
//!
//! A policy with a correlated EXISTS subquery references two tables: the
//! guarded table (whose column refs become `NEW.col` or `OLD.col` in trigger
//! guards) and the subquery's own FROM table. Only the guarded table's
//! qualified refs must receive the prefix. A qualifier naming any other table
//! must keep its own name.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping};

use crate::{
    helpers,
    helpers::deployment::{caller, deployment},
};
// Tests (a) and (c): members + t, where members.team is absent from t.
diesel::table! {
    /// Lookup table used in the correlated-subquery policy tests.
    members (owner) {
        /// Membership owner identifier.
        owner -> Text,
        /// Team the owner belongs to.
        team -> Text,
    }
}

diesel::table! {
    /// Backing table for the t view used in tests (a) and (c).
    t_rls (id) {
        /// Row id.
        id -> Integer,
        /// Owner of the row.
        owner -> Text,
        /// Arbitrary integer payload.
        n -> Integer,
    }
}

diesel::table! {
    /// View for t with a correlated-subquery RLS policy (tests a and c).
    t (id) {
        /// Row id.
        id -> Integer,
        /// Owner of the row.
        owner -> Text,
        /// Arbitrary integer payload.
        n -> Integer,
    }
}

// Test (d): access_list (RLS) + resources (RLS policy reads access_list).
diesel::table! {
    /// Backing table for the access_list view used in test (d).
    access_list_rls (user_id) {
        /// User identifier.
        user_id -> Text,
    }
}

diesel::table! {
    /// Backing table for the resources view used in test (d).
    resources_rls (id) {
        /// Resource id.
        id -> Integer,
        /// Owner of the resource.
        owner -> Text,
    }
}

diesel::table! {
    /// View for resources whose RLS policy reads access_list (test d).
    resources (id) {
        /// Resource id.
        id -> Integer,
        /// Owner of the resource.
        owner -> Text,
    }
}

const POLICY_VIOLATION: &str = "new row violates row-level security policy";

fn base_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

fn opts_with_username() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment([], [caller("app.username", "text")]))
        .with_session_variable(SessionVariableMapping::new("app.username", "current_app_username"))
}

/// The `members` rows, `alice` on the blue team and `bob` on the red team.
fn seed_members(conn: &mut SqliteConnection) {
    diesel::insert_into(members::table)
        .values(&[
            (members::owner.eq("alice"), members::team.eq("blue")),
            (members::owner.eq("bob"), members::team.eq("red")),
        ])
        .execute(conn)
        .expect("seed members");
}

/// Inserts an `id`/`owner` row into the `t` view.
fn insert_t(
    conn: &mut SqliteConnection,
    id: i32,
    owner: &str,
) -> diesel::result::QueryResult<usize> {
    diesel::insert_into(t::table)
        .values((t::id.eq(id), t::owner.eq(owner), t::n.eq(0)))
        .execute(conn)
}

/// Unaliased correlated subquery where the referenced table has a column that
/// the guarded table does not. The prefix bug rewrites `members.team` to
/// `NEW.team`, which SQLite rejects as "no such column" when the trigger fires.
/// After the fix, `members.owner = NEW.owner` is the correct correlation and
/// `members.team = 'blue'` is a table-scoped comparison, so admitted rows land
/// and forbidden rows are refused.
#[test]
fn unaliased_cross_table_distinct_column() {
    const SQL: &str = r#"
        CREATE TABLE members (owner TEXT PRIMARY KEY, team TEXT NOT NULL);
        CREATE TABLE t (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, n INTEGER);
        ALTER TABLE t ENABLE ROW LEVEL SECURITY;
        CREATE POLICY p ON t USING (
            EXISTS (SELECT 1 FROM members WHERE members.owner = t.owner AND members.team = 'blue')
        );
    "#;
    let mut conn = helpers::apply_translated_ddl(SQL, &base_opts());
    // alice is in the blue team, bob in the red team.
    seed_members(&mut conn);

    // alice is in the blue team so the policy admits her row.
    insert_t(&mut conn, 1, "alice").expect("admitted row must land");

    let stored: Vec<(i32, String, i32)> = t_rls::table
        .select((t_rls::id, t_rls::owner, t_rls::n))
        .load(&mut conn)
        .expect("read backing table");
    assert_eq!(
        stored,
        vec![(1, "alice".to_owned(), 0)],
        "admitted row must be visible in the backing table"
    );

    // bob is not in the blue team so the policy forbids his row.
    let err = insert_t(&mut conn, 2, "bob").expect_err("forbidden row must be refused");
    assert!(err.to_string().contains(POLICY_VIOLATION), "expected policy violation but got: {err}");
}

/// When the subquery's FROM table carries its own RLS SELECT policy, the
/// trigger guard must read through that table's view so the second policy
/// applies. A row the current session user cannot see in the second table must
/// be absent from the guard's perspective.
#[test]
fn policy_reads_second_rls_table_through_its_view() {
    // access_list controls whose entries are visible (each user sees only their
    // own row). resources uses access_list membership to gate inserts: a
    // resource is insertable only when the session user can see the
    // access_list entry matching resources.owner.
    const SQL: &str = r#"
        CREATE TABLE access_list (user_id TEXT PRIMARY KEY);
        ALTER TABLE access_list ENABLE ROW LEVEL SECURITY;
        CREATE POLICY access_list_p ON access_list
            USING (user_id = current_setting('app.username'));

        CREATE TABLE resources (id INTEGER PRIMARY KEY, owner TEXT NOT NULL);
        ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
        CREATE POLICY resources_p ON resources
            USING (EXISTS (
                SELECT 1 FROM access_list WHERE access_list.user_id = resources.owner
            ));
    "#;

    let opts = opts_with_username();
    let mut conn = helpers::apply_translated_ddl(SQL, &opts);

    // Set alice as the session user before any DB operation. The monitoring
    // trigger on access_list_rls evaluates the access_list view, which calls
    // current_app_username(), so the session must be established first.
    helpers::set_session_username("alice");

    // Seed alice's access_list entry directly into the backing table,
    // simulating a server-side sync that bypasses the view.
    diesel::insert_into(access_list_rls::table)
        .values(access_list_rls::user_id.eq("alice"))
        .execute(&mut conn)
        .expect("seed access_list backing table");

    // As alice (already set above), inserting a resource owned by alice must
    // succeed: alice can see her own access_list entry so EXISTS is satisfied.
    diesel::insert_into(resources::table)
        .values((resources::id.eq(1), resources::owner.eq("alice")))
        .execute(&mut conn)
        .expect("alice can insert her own resource");

    let count: i64 =
        resources_rls::table.count().get_result(&mut conn).expect("count after alice insert");
    assert_eq!(count, 1);

    // As bob, inserting a resource owned by alice must fail: bob cannot see
    // alice's access_list entry, so EXISTS finds nothing and the guard denies
    // the write. Without behavior 2 the guard reads the backing table and sees
    // alice's entry regardless of session user, letting the insert through.
    helpers::set_session_username("bob");
    let err = diesel::insert_into(resources::table)
        .values((resources::id.eq(2), resources::owner.eq("alice")))
        .execute(&mut conn)
        .expect_err("bob must not insert a resource owned by alice");
    assert!(err.to_string().contains(POLICY_VIOLATION), "expected policy violation but got: {err}");

    let count: i64 =
        resources_rls::table.count().get_result(&mut conn).expect("count after bob attempt");
    assert_eq!(count, 1, "no second row must have been inserted");
}
