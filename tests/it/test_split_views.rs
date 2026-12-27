//! A view some acting roles compute on the replica and others receive from the
//! server, behind one name for all of them.

use diesel::SqliteConnection;
use pg2sqlite::prelude::{Pg2SqliteOptions, RolePermissions, WrapperKind, postgres_error};
use sqlstate::pg;

use crate::{
    helpers::raw_query::{execute, query_value},
    test_runtime_role::{act_as, authorize, batch, count, hosting, options},
};

/// `resources`, which `alice` reads and `bob` does not, owned by `mover`,
/// with `views` after it.
fn script(views: &str) -> String {
    format!(
        "CREATE ROLE mover;
         CREATE TABLE resources (
             id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL DEFAULT 7, note TEXT
         );
         ALTER TABLE resources OWNER TO mover;
         GRANT SELECT ON resources TO alice;
         {views}"
    )
}

const MOVES: &str = "CREATE VIEW resource_moves WITH (check_option = cascaded) AS
       SELECT id AS resource, parent_id, note || '!' AS shouted FROM resources
       WHERE parent_id > 0;
     ALTER VIEW resource_moves OWNER TO mover;
     GRANT SELECT, INSERT, UPDATE, DELETE ON resource_moves TO alice, bob;";

/// The options, under which a delivery is no client write.
fn delivering() -> Pg2SqliteOptions {
    options().with_delivery_function("write_is_exempt")
}

/// A replica of `views` over the schema, `alice` acting.
fn replica(views: &str) -> SqliteConnection {
    act_as(Some("alice"));
    let script = batch(&script(views)).translate(&delivering());
    hosting(&script.unwrap_or_else(|error| panic!("{error}")))
}

fn deliver(connection: &mut SqliteConnection, sql: &str) {
    crate::test_runtime_role::deliver(connection, sql);
}

/// `resource_moves` over two resources `alice` received, beside one move
/// `bob` did.
fn moves() -> SqliteConnection {
    let mut connection = replica(MOVES);
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 1, 'a'), (2, 0, 'b'), (3, 1, 'c')");
    deliver(&mut connection, "INSERT INTO resource_moves_rls VALUES (8, 5, 'Z')");
    connection
}

fn rows(connection: &mut SqliteConnection, sql: &str) -> String {
    query_value(
        connection,
        &format!("SELECT coalesce(group_concat(value, ' '), '') FROM ({sql})"),
        [],
    )
    .unwrap_or_else(|error| panic!("{error}\n{sql}"))
}

const LISTED: &str = "SELECT resource || ':' || parent_id || coalesce(shouted, '-') AS value
     FROM resource_moves ORDER BY resource";

/// The SQLSTATE a trigger or the role's record refuses `sql` with.
fn refused(connection: &mut SqliteConnection, sql: &str) -> sqlstate::SqlState {
    connection.remove_authorizer();
    let error = execute(connection, sql, []).expect_err(sql).to_string();
    postgres_error(&error).unwrap_or_else(|| panic!("not a PostgreSQL refusal: {error}")).sqlstate()
}

fn translation_error(views: &str) -> String {
    batch(&script(views)).translate(&delivering()).expect_err("refused").to_string()
}

#[test]
fn each_role_reads_its_own_rows_of_the_view() {
    let mut connection = moves();
    assert_eq!(rows(&mut connection, LISTED), "1:1a! 3:1c!");
    authorize(&mut connection, "bob");
    assert_eq!(rows(&mut connection, LISTED), "8:5Z");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM resource_moves WHERE resource = 1"), 0);
    connection.remove_authorizer();
    act_as(Some("mallory"));
    let error = query_value::<i64>(&mut connection, "SELECT count(*) FROM resource_moves", [])
        .expect_err("no acting role");
    assert!(error.to_string().contains("answers no acting role"), "{error}");
}

#[test]
fn a_condition_on_the_view_reaches_the_keys_underneath() {
    let mut connection = moves();
    let scans: Vec<String> = diesel::RunQueryDsl::load::<Plan>(
        diesel::sql_query(
            "EXPLAIN QUERY PLAN SELECT parent_id FROM resource_moves WHERE resource = 1",
        ),
        &mut connection,
    )
    .expect("the plan")
    .into_iter()
    .map(|step| step.detail)
    .collect();
    for table in ["resource_moves_rls", "resources"] {
        assert!(
            scans.iter().any(|step| step.starts_with(&format!("SEARCH {table} USING"))),
            "{table}: {scans:?}"
        );
    }
}

#[derive(diesel::QueryableByName)]
struct Plan {
    #[diesel(sql_type = diesel::sql_types::Text)]
    detail: String,
}

#[test]
fn each_role_writes_where_its_rows_are() {
    let mut connection = moves();
    let all = "SELECT id || ':' || parent_id AS value FROM resources ORDER BY id";
    let delivered = "SELECT resource || ':' || parent_id AS value FROM resource_moves_rls \
                     ORDER BY resource";
    authorize(&mut connection, "bob");
    for sql in [
        "INSERT INTO resource_moves (resource, parent_id) VALUES (9, 2)",
        "INSERT INTO resource_moves (resource) VALUES (10)",
        "UPDATE resource_moves SET parent_id = 6 WHERE resource = 8",
        "UPDATE resource_moves SET parent_id = 6 WHERE resource = 1",
        "DELETE FROM resource_moves WHERE resource = 9",
    ] {
        execute(&mut connection, sql, []).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    }
    connection.remove_authorizer();
    assert_eq!(rows(&mut connection, delivered), "8:6 10:7");
    assert_eq!(rows(&mut connection, all), "1:1 2:0 3:1");

    authorize(&mut connection, "alice");
    for sql in [
        "INSERT INTO resource_moves (resource, parent_id) VALUES (4, 2)",
        "INSERT INTO resource_moves (resource) VALUES (5)",
        "UPDATE resource_moves SET parent_id = 9 WHERE resource = 1",
        "DELETE FROM resource_moves WHERE resource = 3",
    ] {
        execute(&mut connection, sql, []).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    }
    connection.remove_authorizer();
    assert_eq!(rows(&mut connection, delivered), "8:6 10:7");
    assert_eq!(rows(&mut connection, all), "1:9 2:0 4:2 5:7");
}

#[test]
fn each_role_is_refused_what_postgresql_refuses_through_the_view() {
    let mut connection = moves();
    for (role, key) in [("alice", 1), ("bob", 8)] {
        authorize(&mut connection, role);
        let check = pg::WITH_CHECK_OPTION_VIOLATION;
        let computed = pg::FEATURE_NOT_SUPPORTED;
        for (sql, state) in [
            (format!("UPDATE resource_moves SET parent_id = 0 WHERE resource = {key}"), check),
            ("INSERT INTO resource_moves (resource, parent_id) VALUES (20, 0)".to_owned(), check),
            (format!("UPDATE resource_moves SET shouted = 'x' WHERE resource = {key}"), computed),
            ("INSERT INTO resource_moves VALUES (20, 1, 'x')".to_owned(), computed),
        ] {
            assert_eq!(refused(&mut connection, &sql), state, "{role}: {sql}");
        }
    }
}

#[test]
fn the_grants_of_each_role_hold_on_the_view() {
    let mut connection = replica(
        "CREATE VIEW resource_moves AS SELECT id AS resource, parent_id FROM resources;
         ALTER VIEW resource_moves OWNER TO mover;
         GRANT SELECT ON resource_moves TO alice, bob;
         GRANT INSERT ON resource_moves TO alice;
         GRANT UPDATE (parent_id) ON resource_moves TO bob;",
    );
    deliver(&mut connection, "INSERT INTO resource_moves_rls VALUES (8, 5)");
    execute(&mut connection, "INSERT INTO resource_moves VALUES (1, 1)", [])
        .expect("alice inserts");
    let denied = pg::INSUFFICIENT_PRIVILEGE;
    assert_eq!(refused(&mut connection, "UPDATE resource_moves SET parent_id = 2"), denied);
    assert_eq!(refused(&mut connection, "DELETE FROM resource_moves"), denied);
    authorize(&mut connection, "bob");
    execute(&mut connection, "UPDATE resource_moves SET parent_id = 6", []).expect("bob updates");
    assert_eq!(count(&mut connection, "SELECT parent_id FROM resource_moves"), 6);
    assert_eq!(refused(&mut connection, "UPDATE resource_moves SET resource = 2"), denied);
    assert_eq!(refused(&mut connection, "INSERT INTO resource_moves VALUES (2, 1)"), denied);
}

#[test]
fn a_view_that_is_not_updatable_is_read_by_each_role_and_written_by_none() {
    let mut connection = replica(
        "CREATE VIEW children AS
           SELECT parent_id, count(*) AS members FROM resources GROUP BY parent_id;
         ALTER VIEW children OWNER TO mover;
         GRANT SELECT, INSERT ON children TO alice, bob;",
    );
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 4, 'a'), (2, 4, 'b')");
    deliver(&mut connection, "INSERT INTO children_rls VALUES (9, 3)");
    for (role, held) in [("alice", "4:2"), ("bob", "9:3")] {
        authorize(&mut connection, role);
        let listed = "SELECT parent_id || ':' || members AS value FROM children";
        assert_eq!(rows(&mut connection, listed), held, "{role}");
        assert_eq!(
            refused(&mut connection, "INSERT INTO children VALUES (1, 1)"),
            pg::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "{role}"
        );
    }
}

/// `alice`'s rows hold text no number reads, which fails `bob`'s statement
/// unless the replica leaves them unread for him.
#[test]
fn a_role_receiving_the_view_never_evaluates_its_body() {
    let mut connection = replica(
        "CREATE VIEW parsed AS
           SELECT id, note::int AS size FROM resources WHERE note::int <> 0;
         ALTER VIEW parsed OWNER TO mover;
         GRANT SELECT ON parsed TO alice, bob;",
    );
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 1, 'no number')");
    deliver(&mut connection, "INSERT INTO parsed_rls VALUES (4, 40)");
    query_value::<i64>(&mut connection, "SELECT size FROM parsed", []).expect_err("no number");
    authorize(&mut connection, "bob");
    assert_eq!(count(&mut connection, "SELECT size FROM parsed"), 40);
}

#[test]
fn a_view_over_the_view_reads_and_writes_each_roles_rows() {
    let views = format!(
        "{MOVES}
         CREATE VIEW near WITH (check_option = cascaded) AS
           SELECT resource, parent_id FROM resource_moves WHERE parent_id < 9;
         ALTER VIEW near OWNER TO mover;
         GRANT SELECT, UPDATE ON near TO alice, bob;"
    );
    let mut connection = replica(&views);
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 1, 'a'), (2, 9, 'b')");
    deliver(&mut connection, "INSERT INTO resource_moves_rls VALUES (8, 5, 'Z'), (7, 9, 'Y')");
    for (role, key) in [("alice", 1), ("bob", 8)] {
        authorize(&mut connection, role);
        assert_eq!(rows(&mut connection, "SELECT resource AS value FROM near"), key.to_string());
        execute(&mut connection, "UPDATE near SET parent_id = 3", []).expect(role);
        assert_eq!(count(&mut connection, "SELECT parent_id FROM near"), 3, "{role}");
        assert_eq!(
            refused(&mut connection, "UPDATE near SET parent_id = 9"),
            pg::WITH_CHECK_OPTION_VIOLATION,
            "{role}"
        );
    }
}

/// The triggers guarding `near`, a view over `shown`, itself over `relation`
/// read as its caller, once `shown` has an `INSTEAD OF` trigger, created last
/// when `late`. `held` is the table holding the delivered rows of `near`.
fn guards_of_near(relation: &str, held: &str, late: bool) -> String {
    let near = "CREATE VIEW near WITH (check_option = cascaded) AS
           SELECT resource, parent_id, shouted FROM shown WHERE parent_id < 9;
         ALTER VIEW near OWNER TO mover;
         GRANT SELECT, INSERT, UPDATE ON near TO alice, bob;";
    let trigger = "CREATE FUNCTION ask() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO asked VALUES (NEW.resource, NEW.shouted); RETURN NEW; END $$;
         CREATE TRIGGER ask INSTEAD OF INSERT ON shown
             FOR EACH ROW EXECUTE FUNCTION ask();";
    let (first, second) = if late { (near, trigger) } else { (trigger, near) };
    let mut connection = replica(&format!(
        "CREATE TABLE unread (id INTEGER PRIMARY KEY, parent_id INTEGER, note TEXT);
         ALTER TABLE unread OWNER TO mover;
         CREATE TABLE asked (resource INTEGER PRIMARY KEY, shouted TEXT);
         GRANT ALL ON asked TO alice, bob, mover;
         CREATE VIEW shown WITH (security_invoker = true) AS
           SELECT id AS resource, parent_id, note || '!' AS shouted FROM {relation};
         ALTER VIEW shown OWNER TO mover;
         GRANT ALL ON shown TO alice, bob;
         {first}{second}"
    ));
    let tables = "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = ";
    assert_eq!(count(&mut connection, &format!("{tables}'{held}'")), 1, "{held}");
    // SQLite's order among the triggers of one table and event is what counts.
    rows(
        &mut connection,
        "SELECT sql AS value FROM sqlite_schema
         WHERE type = 'trigger' AND tbl_name IN ('near', 'near_rls')
         ORDER BY tbl_name, name LIKE '%_view_insert%', rowid",
    )
}

/// PostgreSQL hands an `INSTEAD OF` trigger the writes through a view above
/// too, whichever of the two was there first.
#[test]
fn an_instead_of_trigger_below_reaches_a_delivered_view_created_before_it() {
    for (relation, held) in [("resources", "near_rls"), ("unread", "near")] {
        let late = guards_of_near(relation, held, true);
        assert_eq!(late, guards_of_near(relation, held, false), "{relation}");
        assert!(late.contains("_view_insert_check"), "{late}");
        assert!(!late.contains("_view_insert_computed"), "{late}");
        assert!(late.contains("_view_update_computed"), "{late}");
    }
}

/// `bob` may not read `resource_moves`, so the view over it reaches him from
/// the server, and `alice` computes it over rows she receives.
#[test]
fn a_view_over_a_view_one_role_may_not_read_is_split() {
    let mut connection = replica(
        "CREATE VIEW resource_moves AS SELECT id AS resource, parent_id FROM resources;
         ALTER VIEW resource_moves OWNER TO mover;
         GRANT SELECT ON resource_moves TO alice;
         CREATE VIEW near AS SELECT resource FROM resource_moves;
         ALTER VIEW near OWNER TO mover;
         GRANT SELECT ON near TO alice, bob;",
    );
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 1, 'a')");
    deliver(&mut connection, "INSERT INTO near_rls VALUES (8)");
    for (role, key) in [("alice", 1), ("bob", 8)] {
        authorize(&mut connection, role);
        assert_eq!(count(&mut connection, "SELECT resource FROM near"), key, "{role}");
    }
}

/// Here `alice` receives `resource_moves` from the server and computes `near`
/// over it, which SQLite's authorizer would refuse `bob`.
#[test]
fn a_view_over_a_delivered_view_one_role_may_not_read_is_refused() {
    let error = translation_error(
        "CREATE TABLE hidden (id INTEGER PRIMARY KEY);
         ALTER TABLE hidden OWNER TO mover;
         CREATE VIEW hidden_ids AS SELECT id FROM hidden;
         ALTER VIEW hidden_ids OWNER TO mover;
         GRANT SELECT ON hidden_ids TO alice;
         CREATE VIEW near AS SELECT id FROM hidden_ids;
         ALTER VIEW near OWNER TO mover;
         GRANT SELECT ON near TO alice, bob;",
    );
    assert!(error.contains("the acting role 'bob'"), "{error}");
    assert!(error.contains("Grant SELECT on hidden_ids"), "{error}");
}

#[test]
fn the_manifest_names_both_forms_with_the_roles_of_each() {
    let manifest = batch(&script(&MOVES.replace(", DELETE", "")))
        .translation_manifest(&delivering())
        .expect("the manifest");
    let table = manifest
        .tables
        .iter()
        .find(|entry| entry.logical == "resource_moves")
        .expect("the delivered table");
    assert_eq!(table.wrapper, WrapperKind::ViewTable);
    assert_eq!(table.physical, "resource_moves_rls");
    let named = |permissions: &[RolePermissions]| -> Vec<String> {
        permissions.iter().map(|held| held.role.clone()).collect()
    };
    assert_eq!(named(&table.permissions), ["bob"]);
    let view =
        manifest.views.iter().find(|entry| entry.name == "resource_moves").expect("the view");
    assert_eq!(named(&view.permissions), ["alice"]);
}

#[test]
fn an_instead_of_trigger_on_the_view_is_refused() {
    let error = translation_error(&format!(
        "{MOVES}
         CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             RETURN NEW;
         END $$;
         CREATE TRIGGER keep INSTEAD OF UPDATE ON resource_moves
             FOR EACH ROW EXECUTE FUNCTION keep();"
    ));
    assert!(error.contains("INSTEAD OF trigger on view resource_moves"), "{error}");
}

/// The key `alice` draws and `bob` may not.
#[test]
fn a_role_that_may_not_draw_the_key_is_refused_it() {
    let mut connection = replica(
        "CREATE TABLE entries (id SERIAL PRIMARY KEY, body TEXT);
         ALTER TABLE entries OWNER TO mover;
         GRANT SELECT ON entries TO alice;
         GRANT USAGE ON SEQUENCE entries_id_seq TO alice;
         CREATE VIEW written AS SELECT id, body FROM entries;
         ALTER VIEW written OWNER TO mover;
         GRANT SELECT, INSERT ON written TO alice, bob;",
    );
    let insert = "INSERT INTO written (body) VALUES ('x')";
    execute(&mut connection, insert, []).expect("alice draws the key");
    assert_eq!(count(&mut connection, "SELECT id FROM written"), 1);
    authorize(&mut connection, "bob");
    assert_eq!(refused(&mut connection, insert), pg::INSUFFICIENT_PRIVILEGE);
    execute(&mut connection, "INSERT INTO written VALUES (5, 'y')", []).expect("bob names the key");
    assert_eq!(count(&mut connection, "SELECT id FROM written"), 5);
}

#[test]
fn a_view_replaced_in_the_batch_keeps_both_forms() {
    let mut connection = replica(&format!(
        "{MOVES}
         CREATE OR REPLACE VIEW resource_moves AS
           SELECT id AS resource, parent_id, note || '!' AS shouted FROM resources;"
    ));
    deliver(&mut connection, "INSERT INTO resources VALUES (2, 0, 'b')");
    deliver(&mut connection, "INSERT INTO resource_moves_rls VALUES (8, 0, 'Z')");
    assert_eq!(rows(&mut connection, LISTED), "2:0b!");
    authorize(&mut connection, "bob");
    assert_eq!(rows(&mut connection, LISTED), "8:0Z");
}

/// `alice` computes `outer_moves` over a view she receives, whose relation
/// the replica does not hold, so her write has nowhere to land.
#[test]
fn a_write_landing_on_no_relation_of_the_replica_is_refused() {
    let mut connection = replica(
        "CREATE TABLE hidden (id INTEGER PRIMARY KEY, size INTEGER);
         ALTER TABLE hidden OWNER TO mover;
         CREATE VIEW sizes AS SELECT id, size FROM hidden;
         ALTER VIEW sizes OWNER TO mover;
         GRANT SELECT ON sizes TO alice, bob;
         CREATE VIEW large AS SELECT id, size FROM sizes
           WHERE id IN (SELECT id FROM resources);
         ALTER VIEW large OWNER TO mover;
         GRANT SELECT, UPDATE ON large TO alice, bob;",
    );
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 1, 'a')");
    deliver(&mut connection, "INSERT INTO sizes VALUES (1, 10)");
    deliver(&mut connection, "INSERT INTO large_rls VALUES (8, 80)");
    let update = "UPDATE large SET size = size + 1";
    assert_eq!(count(&mut connection, "SELECT size FROM large"), 10);
    assert_eq!(refused(&mut connection, update), pg::FEATURE_NOT_SUPPORTED);
    authorize(&mut connection, "bob");
    execute(&mut connection, update, []).expect("bob writes his own rows");
    assert_eq!(count(&mut connection, "SELECT size FROM large"), 81);
}

/// The owner of both views is bound by the policies of `resources`, and `bob`
/// may read one column of the view underneath.
#[test]
fn a_checked_view_over_the_view_reads_a_new_row_back_for_each_role() {
    let mut connection = replica(
        "CREATE ROLE keeper;
         ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON resources USING (true);
         GRANT SELECT, UPDATE ON resources TO keeper;
         CREATE VIEW resource_moves AS SELECT id AS resource, parent_id FROM resources;
         ALTER VIEW resource_moves OWNER TO keeper;
         GRANT SELECT ON resource_moves TO alice;
         GRANT SELECT (resource) ON resource_moves TO bob;
         CREATE VIEW near WITH (check_option = cascaded) AS
           SELECT resource, parent_id FROM resource_moves WHERE parent_id < 9;
         ALTER VIEW near OWNER TO keeper;
         GRANT SELECT, UPDATE ON near TO alice, bob;",
    );
    deliver(&mut connection, "INSERT INTO resources_rls VALUES (1, 1, 'a')");
    deliver(&mut connection, "INSERT INTO resource_moves_rls VALUES (8, 5)");
    for (role, key) in [("alice", 1), ("bob", 8)] {
        authorize(&mut connection, role);
        assert_eq!(count(&mut connection, "SELECT resource FROM near"), key, "{role}");
        execute(&mut connection, "UPDATE near SET parent_id = 3", [])
            .unwrap_or_else(|error| panic!("{role}: {error}"));
        assert_eq!(count(&mut connection, "SELECT parent_id FROM near"), 3, "{role}");
        assert_eq!(
            refused(&mut connection, "UPDATE near SET parent_id = 9"),
            pg::WITH_CHECK_OPTION_VIOLATION,
            "{role}"
        );
    }
}

#[test]
fn a_view_replaced_to_read_a_column_added_later_holds_it_for_each_role() {
    let mut connection = replica(
        "CREATE VIEW resource_moves AS SELECT id AS resource, parent_id FROM resources;
         ALTER VIEW resource_moves OWNER TO mover;
         GRANT SELECT ON resource_moves TO alice, bob;
         ALTER TABLE resources ADD COLUMN size INTEGER;
         CREATE OR REPLACE VIEW resource_moves AS
           SELECT id AS resource, parent_id, size FROM resources;",
    );
    deliver(&mut connection, "INSERT INTO resources VALUES (1, 1, 'a', 10)");
    deliver(&mut connection, "INSERT INTO resource_moves_rls VALUES (8, 5, 80)");
    for (role, size) in [("alice", 10), ("bob", 80)] {
        authorize(&mut connection, role);
        assert_eq!(count(&mut connection, "SELECT size FROM resource_moves"), size, "{role}");
    }
}
