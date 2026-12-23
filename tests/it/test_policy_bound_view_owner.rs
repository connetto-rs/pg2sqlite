//! A client reading and writing through a view whose owner the table's
//! row-level security policies bind.
//!
//! PostgreSQL reads and writes the table through the owner's policies, while
//! `current_user` in them stays the caller. The answers are PostgreSQL 18's
//! for the same script and statements.

use diesel::prelude::*;
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2SqliteOptions, postgres_error},
};
use sqlstate::pg;

use crate::helpers::{self, catalogs::BothCatalogs, deployment::deployment};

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
        /// Whether the resource is archived.
        archived -> Bool,
    }
}

diesel::table! {
    /// The moves `app` makes as `mover`.
    resource_moves (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// The moves `app` makes as `mover` under a resource that exists.
    placed_moves (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// The moves `app` makes through `resource_moves`.
    outer_moves (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

const SCRIPT: &str = "CREATE ROLE app;
     CREATE ROLE mover;
     CREATE TABLE resources (id INT PRIMARY KEY, parent_id INT, archived BOOLEAN NOT NULL DEFAULT FALSE);
     ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
     CREATE POLICY app_read ON resources FOR SELECT TO app USING (id <= 2);
     CREATE POLICY mover_read ON resources FOR SELECT TO mover
       USING (id <> 4 AND parent_id <> 7 AND current_user = 'app');
     CREATE POLICY mover_update ON resources FOR UPDATE TO mover
       USING (id <> 2) WITH CHECK (parent_id <> 5);
     CREATE POLICY mover_insert ON resources FOR INSERT TO mover WITH CHECK (parent_id <> 5);
     CREATE POLICY mover_delete ON resources FOR DELETE TO mover USING (id <> 3);
     CREATE VIEW resource_moves WITH (check_option = cascaded, security_barrier = true) AS
       SELECT id, parent_id FROM resources WHERE parent_id > 0;
     ALTER VIEW resource_moves OWNER TO mover;
     CREATE VIEW placed_moves WITH (check_option = cascaded) AS
       SELECT id, parent_id FROM resources WHERE parent_id IN (SELECT id FROM resources);
     ALTER VIEW placed_moves OWNER TO mover;
     CREATE VIEW outer_moves WITH (check_option = cascaded) AS
       SELECT id, parent_id FROM resource_moves WHERE id < 100;
     ALTER VIEW outer_moves OWNER TO mover;
     CREATE VIEW move_ids AS SELECT id FROM resource_moves;
     ALTER VIEW move_ids OWNER TO mover;
     CREATE VIEW invoker_moves WITH (security_invoker = true) AS SELECT id FROM resource_moves;
     GRANT SELECT, INSERT, UPDATE (parent_id), DELETE ON resources TO mover;
     GRANT SELECT ON resources TO app;
     GRANT SELECT, INSERT, UPDATE (parent_id), DELETE
       ON resource_moves, placed_moves, outer_moves TO app;
     GRANT SELECT, UPDATE ON move_ids, invoker_moves TO app;";

/// The translation for `app`'s replica.
fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_deployment(deployment(["app"], []))
        .with_acting_role("app")
}

/// The replica `app` writes, holding resources 1 to 4 under resource 1.
fn replica() -> SqliteConnection {
    let mut connection =
        helpers::apply_with_options(SCRIPT, &options()).expect("the script applies");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    diesel::insert_into(resources_rls::table)
        .values(
            &(1..=4)
                .map(|id| (resources_rls::id.eq(id), resources_rls::parent_id.eq(Some(1))))
                .collect::<Vec<_>>(),
        )
        .execute(&mut connection)
        .expect("seed the storage");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

fn move_to(connection: &mut SqliteConnection, id: i32, parent: i32) -> QueryResult<usize> {
    diesel::update(resource_moves::table.filter(resource_moves::id.eq(id)))
        .set(resource_moves::parent_id.eq(parent))
        .execute(connection)
}

/// Each stored resource with its parent.
fn stored(connection: &mut SqliteConnection) -> Vec<(i32, Option<i32>)> {
    resources_rls::table
        .select((resources_rls::id, resources_rls::parent_id))
        .order(resources_rls::id)
        .load(connection)
        .expect("the storage reads")
}

/// The SQLSTATE PostgreSQL reports for the refusal `result` carries.
fn refusal(result: QueryResult<usize>) -> sqlstate::SqlState {
    match result {
        Err(diesel::result::Error::DatabaseError(_, information)) => {
            postgres_error(information.message())
                .unwrap_or_else(|| panic!("not a PostgreSQL refusal: {}", information.message()))
                .sqlstate()
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The view shows the rows `mover`'s policy admits, which `app`'s own policy
/// would not, and `current_user` in that policy is `app`.
#[test]
fn the_view_shows_the_owner_s_rows_to_the_caller() {
    let mut connection = replica();
    let shown: Vec<i32> = resource_moves::table
        .select(resource_moves::id)
        .order(resource_moves::id)
        .load(&mut connection)
        .expect("the view reads");
    assert_eq!(shown, [1, 2, 3]);
}

#[test]
fn owner_policies_filter_old_rows_and_reject_invalid_updates() {
    for &(name, identifier, parent, expected_refusal, position, expected_row) in &[
        ("hidden old row", 2, 3, None, 1, (2, Some(1))),
        ("write check", 3, 5, Some(pg::INSUFFICIENT_PRIVILEGE), 2, (3, Some(1))),
        ("read check", 3, 7, Some(pg::INSUFFICIENT_PRIVILEGE), 2, (3, Some(1))),
    ] {
        std::panic::catch_unwind(|| {
            let mut connection = replica();
            let result = move_to(&mut connection, identifier, parent);
            if let Some(expected) = expected_refusal {
                assert_eq!(refusal(result), expected, "{name}");
            } else {
                result.expect(name);
            }
            assert_eq!(stored(&mut connection)[position], expected_row, "{name}");
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

/// The refusal translating `statement` for `role` meets.
fn lock_refusal(statement: &str, role: &str) -> String {
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment([role], []))
        .with_acting_role(role);
    match BothCatalogs::default()
        .sql(&format!("{SCRIPT} {statement}"))
        .expect("parse")
        .translate_to_sql(&options)
    {
        Err(Error::TranslationRefusal(refusal)) => refusal.detail().to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// PostgreSQL locks only the rows `mover`'s `UPDATE` policy admits too, which
/// the view's rows on the replica do not follow, whoever reads the view and
/// through whichever view the lock reaches it.
#[test]
fn a_lock_reaching_the_view_is_refused() {
    for (statement, role) in [
        ("SELECT id FROM resource_moves FOR UPDATE;", "app"),
        ("SELECT id FROM resource_moves FOR SHARE;", "mover"),
        ("SELECT id FROM move_ids FOR UPDATE;", "app"),
        ("SELECT id FROM invoker_moves FOR UPDATE;", "app"),
    ] {
        assert!(
            lock_refusal(statement, role).contains("row lock on view 'resource_moves'"),
            "{statement} as {role}"
        );
    }
}

/// A subquery of the view's conditions reads through `mover`'s policies,
/// which hide resource 4.
#[test]
fn the_check_option_s_subquery_reads_through_the_owner_s_read_policy() {
    let mut connection = replica();
    let refused = diesel::insert_into(placed_moves::table)
        .values((placed_moves::id.eq(8), placed_moves::parent_id.eq(Some(4))))
        .execute(&mut connection);
    assert_eq!(refusal(refused), pg::WITH_CHECK_OPTION_VIOLATION);
    diesel::insert_into(placed_moves::table)
        .values((placed_moves::id.eq(8), placed_moves::parent_id.eq(Some(1))))
        .execute(&mut connection)
        .expect("the insert runs");
    assert_eq!(stored(&mut connection)[4], (8, Some(1)));
}

/// A view writing through `resource_moves` checks the conditions of both
/// views apart from `mover`'s `SELECT` policy.
#[test]
fn a_view_over_the_view_checks_both_conditions_alone() {
    let mut connection = replica();
    diesel::insert_into(outer_moves::table)
        .values((outer_moves::id.eq(9), outer_moves::parent_id.eq(Some(7))))
        .execute(&mut connection)
        .expect("the insert runs");
    for (id, parent) in [(10, 0), (200, 1)] {
        let refused = diesel::insert_into(outer_moves::table)
            .values((outer_moves::id.eq(id), outer_moves::parent_id.eq(Some(parent))))
            .execute(&mut connection);
        assert_eq!(refusal(refused), pg::WITH_CHECK_OPTION_VIOLATION, "({id}, {parent})");
    }
    let ids: Vec<i32> = stored(&mut connection).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [1, 2, 3, 4, 9]);
}

diesel::table! {
    /// The storage behind `notes`.
    notes_rls (id) {
        /// Primary key.
        id -> Integer,
        /// The folder holding the note.
        folder_id -> Integer,
    }
}

diesel::table! {
    /// The notes `app` writes as `scribe`.
    scribed (id) {
        /// Primary key.
        id -> Integer,
        /// The folder holding the note.
        folder_id -> Integer,
    }
}

/// `scribe` holds no `INSERT` or `DELETE` policy on `notes`.
const NOTES_SCRIPT: &str = "CREATE ROLE app;
     CREATE ROLE scribe;
     CREATE TABLE notes (id INT PRIMARY KEY, folder_id INT NOT NULL);
     ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
     CREATE POLICY scribe_read ON notes FOR SELECT TO scribe USING (true);
     CREATE POLICY scribe_update ON notes FOR UPDATE TO scribe USING (true)
       WITH CHECK (folder_id <> 5);
     CREATE TABLE folders (id INT PRIMARY KEY);
     ALTER TABLE folders ENABLE ROW LEVEL SECURITY;
     CREATE POLICY scribe_folders ON folders FOR SELECT TO scribe USING (true);
     CREATE POLICY app_folders ON folders FOR SELECT TO app USING (true);
     CREATE VIEW scribed AS SELECT id, folder_id FROM notes;
     ALTER VIEW scribed OWNER TO scribe;
     CREATE VIEW note_folders AS SELECT folder_id FROM notes;
     ALTER VIEW note_folders OWNER TO scribe;
     CREATE VIEW filed WITH (check_option = cascaded) AS
       SELECT id, folder_id FROM notes WHERE folder_id IN (SELECT id FROM folders);
     ALTER VIEW filed OWNER TO scribe;
     GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO scribe;
     GRANT SELECT ON folders TO scribe, app;
     CREATE POLICY app_notes ON notes FOR SELECT TO app USING (true);
     GRANT SELECT ON notes TO app;
     GRANT SELECT, INSERT, UPDATE, DELETE ON scribed, note_folders, filed TO app;";

diesel::table! {
    /// The storage behind `folders`.
    folders_rls (id) {
        /// Primary key.
        id -> Integer,
    }
}

/// `app`'s replica of [`NOTES_SCRIPT`] translated with `options`, holding
/// notes 1 and 2 in folder 1 and folders 1 and 2.
fn notes_replica(options: &Pg2SqliteOptions) -> SqliteConnection {
    let mut connection =
        helpers::apply_with_options(NOTES_SCRIPT, options).expect("the script applies");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    diesel::insert_into(notes_rls::table)
        .values(&[
            (notes_rls::id.eq(1), notes_rls::folder_id.eq(1)),
            (notes_rls::id.eq(2), notes_rls::folder_id.eq(1)),
        ])
        .execute(&mut connection)
        .expect("seed the storage");
    diesel::insert_into(folders_rls::table)
        .values(&[folders_rls::id.eq(1), folders_rls::id.eq(2)])
        .execute(&mut connection)
        .expect("seed the folders");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

/// Each stored note with its folder.
fn stored_notes(connection: &mut SqliteConnection) -> Vec<(i32, i32)> {
    notes_rls::table.order(notes_rls::id).load(connection).expect("the storage reads")
}

/// PostgreSQL deletes no row as an owner no `DELETE` policy admits, which
/// strict write denial turns into a refusal.
#[test]
fn a_delete_the_owner_holds_no_policy_for_deletes_nothing() {
    let mut connection = notes_replica(&options());
    diesel::delete(scribed::table.filter(scribed::id.eq(1)))
        .execute(&mut connection)
        .expect("the delete runs");
    assert_eq!(stored_notes(&mut connection), [(1, 1), (2, 1)]);
    let mut strict = notes_replica(&options().with_strict_rls_write_deny());
    let refused = diesel::delete(scribed::table.filter(scribed::id.eq(1))).execute(&mut strict);
    assert_eq!(refusal(refused), pg::INSUFFICIENT_PRIVILEGE);
    assert_eq!(stored_notes(&mut strict), [(1, 1), (2, 1)]);
}

diesel::table! {
    /// The replica's schema objects.
    sqlite_master (name) {
        /// The object's name.
        name -> Text,
    }
}

/// `mover`'s policy calls a helper only `app` may execute.
const HELPER_SCRIPT: &str = "CREATE ROLE app;
     CREATE ROLE anon;
     CREATE ROLE mover;
     CREATE ROLE authz;
     CREATE TABLE resources (id INT PRIMARY KEY, parent_id INT);
     ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
     CREATE FUNCTION scope_allows() RETURNS boolean LANGUAGE sql STABLE SECURITY DEFINER
       AS 'SELECT true';
     ALTER FUNCTION scope_allows() OWNER TO authz;
     REVOKE EXECUTE ON FUNCTION scope_allows() FROM PUBLIC;
     GRANT EXECUTE ON FUNCTION scope_allows() TO app;
     CREATE POLICY readers ON resources FOR SELECT TO app, anon USING (true);
     CREATE POLICY mover_read ON resources FOR SELECT TO mover USING ((SELECT scope_allows()));
     CREATE VIEW resource_moves AS SELECT id, parent_id FROM resources;
     ALTER VIEW resource_moves OWNER TO mover;
     GRANT SELECT ON resources TO app, anon, mover;
     GRANT SELECT ON resource_moves TO app;";

/// Whether the replica translated from [`HELPER_SCRIPT`] for `role` holds
/// `resource_moves`.
fn holds_resource_moves(role: &str) -> bool {
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment([role], []))
        .with_acting_role(role);
    let mut connection =
        helpers::apply_with_options(HELPER_SCRIPT, &options).expect("the script applies");
    diesel::select(diesel::dsl::exists(
        sqlite_master::table.filter(sqlite_master::name.eq("resource_moves")),
    ))
    .get_result(&mut connection)
    .expect("the schema reads")
}

/// PostgreSQL refuses `anon` the view before `mover`'s policy calls a helper
/// `anon` may not execute, so `anon`'s replica leaves the view out.
#[test]
fn a_role_holding_no_privilege_on_the_view_does_not_get_it() {
    assert!(!holds_resource_moves("anon"));
    assert!(holds_resource_moves("app"));
}
