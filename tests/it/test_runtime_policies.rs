//! Policies, write grants and default deny of each acting role, held by one
//! script whose connections answer the role they act as.

use diesel::SqliteConnection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, Script};
use sql_traits::structs::Deployment;

use crate::{
    helpers::raw_query::{execute, query_value},
    test_runtime_role::{act_as, authorize, batch, count, deliver, options, replica, replica_with},
};

const UNKNOWN: &str = "request_role() answers no acting role";

/// A table under row-level security, `policies` binding it.
fn guarded(policies: &str) -> String {
    format!(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         {policies}
         GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON tags TO alice, bob;"
    )
}

/// A replica of `sql` whose `tags` holds the labels `a`, `b` and none.
fn tags_with(sql: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    let mut connection = replica_with(sql, options);
    act_as(Some("alice"));
    deliver(
        &mut connection,
        "INSERT INTO tags_rls (id, label) VALUES (1, 'a'), (2, 'b'), (3, NULL)",
    );
    connection
}

fn tags(policies: &str) -> SqliteConnection {
    tags_with(&guarded(policies), &options())
}

/// Runs each statement of `script`, or answers the first failure.
fn run(connection: &mut SqliteConnection, script: &Script) -> Result<(), String> {
    for statement in script.iter() {
        let statement = statement.to_string();
        execute(connection, &statement, []).map_err(|error| format!("{error}\n{statement}"))?;
    }
    Ok(())
}

/// Runs `statement`, translated over the schema `sql` declares.
fn translated(
    connection: &mut SqliteConnection,
    sql: &str,
    statement: &str,
    options: &Pg2SqliteOptions,
) -> Result<(), String> {
    let schema = batch(sql).batch().build_schema().expect("schema");
    let script = Pg2Sqlite::default()
        .sql(statement)
        .expect("parse")
        .translate_with_schema(&schema, options)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    let outcome = run(connection, &script);
    if outcome.is_err() {
        execute(connection, "DROP VIEW IF EXISTS temp.pg2sqlite_truncation", []).expect("cleanup");
    }
    outcome
}

fn seen(connection: &mut SqliteConnection, role: &str) -> String {
    act_as(Some(role));
    query_value(
        connection,
        "SELECT coalesce(group_concat(id, ','), '') FROM (SELECT id FROM tags ORDER BY id)",
        [],
    )
    .unwrap_or_else(|error| panic!("{role}: {error}"))
}

fn stored(connection: &mut SqliteConnection) -> String {
    query_value(
        connection,
        "SELECT group_concat(id || coalesce(label, ''), ',') \
         FROM (SELECT id, label FROM tags_rls ORDER BY id)",
        [],
    )
    .expect("the backing rows")
}

fn fails(connection: &mut SqliteConnection, statement: &str, expected: &str) {
    let error = execute(connection, statement, []).expect_err(statement).to_string();
    assert!(error.contains(expected), "{statement}: {error}");
}

fn runs(connection: &mut SqliteConnection, statement: &str) {
    execute(connection, statement, []).unwrap_or_else(|error| panic!("{statement}: {error}"));
}

#[test]
fn each_role_reads_through_the_policies_binding_it() {
    for (policies, alice, bob) in [
        (
            "CREATE POLICY every ON tags USING (id < 3);
             CREATE POLICY own ON tags TO bob USING (label IS NULL);",
            "1,2",
            "1,2,3",
        ),
        (
            "CREATE POLICY every ON tags USING (true);
             CREATE POLICY held ON tags AS RESTRICTIVE TO bob USING (label = 'b');",
            "1,2,3",
            "2",
        ),
        (
            "CREATE POLICY one ON tags TO alice USING (id = 1);
             CREATE POLICY two ON tags TO bob USING (id = 2);
             CREATE POLICY labelled ON tags AS RESTRICTIVE USING (label IS NOT NULL);",
            "1",
            "2",
        ),
        (
            "CREATE POLICY every ON tags USING (id > 1);
             CREATE POLICY none ON tags AS RESTRICTIVE TO alice USING (false);",
            "",
            "2,3",
        ),
        ("CREATE POLICY own ON tags TO bob USING (true);", "", "1,2,3"),
        ("", "", ""),
    ] {
        let mut connection = tags(policies);
        assert_eq!(seen(&mut connection, "alice"), alice, "{policies}");
        assert_eq!(seen(&mut connection, "bob"), bob, "{policies}");
    }
}

/// PostgreSQL never evaluates a policy for a role it does not bind, so one
/// failing on a row fails the statements of the roles it binds alone.
#[test]
fn a_policy_failing_on_a_row_fails_the_roles_it_binds_alone() {
    for policies in [
        "CREATE POLICY every ON tags TO alice USING (id = 1);
         CREATE POLICY own ON tags TO bob USING (label::json -> 'k' IS NOT NULL);",
        "CREATE POLICY every ON tags USING (id < 3);
         CREATE POLICY held ON tags AS RESTRICTIVE TO bob USING (label::json -> 'k' IS NOT NULL);",
        "ALTER ROLE alice BYPASSRLS;
         CREATE POLICY own ON tags USING (label::json -> 'k' IS NOT NULL);",
        "CREATE POLICY every ON tags TO alice USING (true);
         CREATE POLICY own ON tags USING (label::json -> 'k' IS NOT NULL);",
    ] {
        let mut connection = tags(policies);
        act_as(Some("alice"));
        query_value::<i64>(&mut connection, "SELECT count(*) FROM tags", [])
            .unwrap_or_else(|error| panic!("{policies}: {error}"));
        runs(&mut connection, "UPDATE tags SET label = 'x' WHERE id = 2");
        act_as(Some("bob"));
        fails(&mut connection, "SELECT id FROM tags", "JSON");
    }
}

#[test]
fn an_exempt_role_passes_every_row_beside_a_bound_one() {
    for exemption in ["ALTER TABLE tags OWNER TO alice;", "ALTER ROLE alice BYPASSRLS;"] {
        let mut connection = tags(&format!(
            "{exemption} CREATE POLICY own ON tags USING (id = 2);
             CREATE POLICY held ON tags AS RESTRICTIVE USING (label IS NOT NULL);"
        ));
        assert_eq!(seen(&mut connection, "alice"), "1,2,3", "{exemption}");
        assert_eq!(seen(&mut connection, "bob"), "2", "{exemption}");
        runs(&mut connection, "UPDATE tags SET label = 'x'");
        fails(&mut connection, "INSERT INTO tags VALUES (9, 'n')", "row-level security");
        act_as(Some("alice"));
        runs(&mut connection, "INSERT INTO tags VALUES (4, 'n')");
        runs(&mut connection, "DELETE FROM tags WHERE id = 3");
        assert_eq!(stored(&mut connection), "1a,2x,4n", "{exemption}");
    }
}

#[test]
fn each_role_writes_through_the_policies_binding_it() {
    let mut connection = tags(
        "CREATE POLICY reads ON tags FOR SELECT USING (true);
         CREATE POLICY adds ON tags FOR INSERT TO alice WITH CHECK (label = 'a');
         CREATE POLICY changes ON tags FOR UPDATE TO bob USING (id < 3) WITH CHECK (label <> 'z');
         CREATE POLICY removes ON tags FOR DELETE TO alice USING (id = 3);",
    );
    act_as(Some("alice"));
    runs(&mut connection, "INSERT INTO tags VALUES (4, 'a')");
    fails(&mut connection, "INSERT INTO tags VALUES (5, 'b')", "row-level security");
    runs(&mut connection, "UPDATE tags SET label = 'x'");
    act_as(Some("bob"));
    fails(&mut connection, "INSERT INTO tags VALUES (5, 'a')", "row-level security");
    runs(&mut connection, "DELETE FROM tags");
    assert_eq!(stored(&mut connection), "1a,2b,3,4a");
    fails(&mut connection, "UPDATE tags SET label = 'z' WHERE id = 1", "row-level security");
    runs(&mut connection, "UPDATE tags SET label = 'y'");
    act_as(Some("alice"));
    runs(&mut connection, "DELETE FROM tags");
    assert_eq!(stored(&mut connection), "1y,2y,4a");
}

#[test]
fn each_role_is_held_to_its_policies_on_the_filled_row() {
    let mut connection = replica(&format!(
        "{}
         CREATE FUNCTION mark() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.label := NEW.label || '*'; RETURN NEW; END $$;
         CREATE TRIGGER tags_mark BEFORE INSERT OR UPDATE ON tags
             FOR EACH ROW EXECUTE FUNCTION mark();",
        guarded(
            "CREATE POLICY reads ON tags FOR SELECT USING (true);
             CREATE POLICY alice_adds ON tags FOR INSERT TO alice WITH CHECK (label = 'a*');
             CREATE POLICY bob_adds ON tags FOR INSERT TO bob WITH CHECK (label = 'b*');
             CREATE POLICY bob_changes ON tags FOR UPDATE TO bob
                 USING (true) WITH CHECK (label = 'c*');"
        )
    ));
    let violation = "row-level security policy";
    act_as(Some("alice"));
    runs(&mut connection, "INSERT INTO tags VALUES (1, 'a')");
    fails(&mut connection, "INSERT INTO tags VALUES (2, 'b')", violation);
    act_as(Some("bob"));
    runs(&mut connection, "INSERT INTO tags VALUES (2, 'b')");
    fails(&mut connection, "INSERT INTO tags VALUES (3, 'a')", violation);
    runs(&mut connection, "UPDATE tags SET label = 'c' WHERE id = 1");
    fails(&mut connection, "UPDATE tags SET label = 'c*' WHERE id = 1", violation);
    assert_eq!(stored(&mut connection), "1c*,2b*");
}

#[test]
fn strict_write_denial_refuses_only_the_roles_no_policy_admits() {
    let mut connection = tags_with(
        &guarded(
            "CREATE POLICY reads ON tags FOR SELECT USING (true);
             CREATE POLICY changes ON tags FOR UPDATE TO bob USING (id = 1);
             CREATE POLICY removes ON tags FOR DELETE TO bob USING (id = 2);",
        ),
        &options().with_strict_rls_write_deny(),
    );
    act_as(Some("alice"));
    fails(&mut connection, "UPDATE tags SET label = 'x'", "UPDATE");
    fails(&mut connection, "DELETE FROM tags", "DELETE");
    act_as(Some("bob"));
    runs(&mut connection, "UPDATE tags SET label = 'x'");
    runs(&mut connection, "DELETE FROM tags");
    assert_eq!(stored(&mut connection), "1x,3");
}

#[test]
fn a_write_no_policy_admits_is_ignored_without_an_exemption_function() {
    let deployment = Deployment::new("gateway", ["alice", "bob"], []).expect("a valid deployment");
    let mut connection = tags_with(
        &guarded(
            "CREATE POLICY reads ON tags FOR SELECT USING (true);
             CREATE POLICY adds ON tags FOR INSERT WITH CHECK (true);",
        ),
        &Pg2SqliteOptions::default()
            .with_deployment(deployment)
            .with_runtime_role_function("request_role")
            .with_rls_audit_table_name("rls_audit"),
    );
    for role in ["alice", "bob"] {
        act_as(Some(role));
        runs(&mut connection, "UPDATE tags SET label = 'x'");
        runs(&mut connection, "DELETE FROM tags");
        assert_eq!(seen(&mut connection, role), "1,2,3", "{role}");
    }
    assert_eq!(stored(&mut connection), "1a,2b,3");
    act_as(None);
    fails(&mut connection, "UPDATE tags SET label = 'x'", UNKNOWN);
}

/// The write grants two roles hold differently, over a plain table, one with
/// row-level security and one with a column hidden from both.
#[test]
fn each_role_writes_what_it_is_granted() {
    let secured = "ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
                   CREATE POLICY every ON tags USING (true);";
    for (extra, read, stored) in [
        ("", "GRANT SELECT ON tags TO alice, bob;", "tags"),
        (secured, "GRANT SELECT ON tags TO alice, bob;", "tags_rls"),
        ("", "GRANT SELECT (id, label, note) ON tags TO alice, bob;", "tags_rls"),
    ] {
        let mut connection = replica(&format!(
            "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT, note TEXT, hidden TEXT);
             {extra} {read}
             GRANT INSERT, UPDATE ON tags TO alice;
             GRANT UPDATE (label), DELETE ON tags TO bob;"
        ));
        let denied = "permission denied for table tags";
        act_as(Some("alice"));
        runs(&mut connection, "INSERT INTO tags (id, label, note) VALUES (1, 'a', 'n')");
        runs(&mut connection, "UPDATE tags SET note = 'm'");
        fails(&mut connection, "DELETE FROM tags", denied);
        act_as(Some("bob"));
        fails(&mut connection, "INSERT INTO tags (id, label) VALUES (2, 'b')", denied);
        fails(&mut connection, "UPDATE tags SET note = 'b'", denied);
        runs(&mut connection, "UPDATE tags SET label = 'b'");
        let row: String =
            query_value(&mut connection, &format!("SELECT label || note FROM {stored}"), [])
                .expect("the row");
        assert_eq!(row, "bm");
        runs(&mut connection, "DELETE FROM tags");
        act_as(None);
        fails(&mut connection, "INSERT INTO tags (id, label) VALUES (3, 'c')", UNKNOWN);
    }
}

#[test]
fn an_insert_grant_on_columns_holds_the_role_lacking_one() {
    let mut connection = replica(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT, note TEXT DEFAULT 'n');
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags USING (true);
         GRANT SELECT ON tags TO alice, bob;
         GRANT INSERT ON tags TO alice;
         GRANT INSERT (id, label) ON tags TO bob;",
    );
    act_as(Some("alice"));
    runs(&mut connection, "INSERT INTO tags VALUES (1, 'a', 'x')");
    act_as(Some("bob"));
    runs(&mut connection, "INSERT INTO tags (id, label) VALUES (2, 'b')");
    fails(
        &mut connection,
        "INSERT INTO tags VALUES (3, 'c', 'x')",
        "permission denied for table tags",
    );
}

#[test]
fn a_role_only_reading_is_refused_beside_one_writing() {
    let mut connection = replica(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags USING (true);
         GRANT SELECT ON tags TO alice, bob;
         GRANT INSERT, UPDATE, DELETE ON tags TO alice;",
    );
    act_as(Some("alice"));
    runs(&mut connection, "INSERT INTO tags VALUES (1, 'a')");
    act_as(Some("bob"));
    for statement in
        ["INSERT INTO tags VALUES (2, 'b')", "UPDATE tags SET label = 'b'", "DELETE FROM tags"]
    {
        fails(&mut connection, statement, "permission denied for table tags");
        let direct = statement.replace("tags", "tags_rls");
        fails(&mut connection, &direct, "tags");
    }
    assert_eq!(stored(&mut connection), "1a");
}

#[test]
fn a_role_without_the_sequence_draws_no_default() {
    let sql = "CREATE TABLE tags (id SERIAL PRIMARY KEY, label TEXT);
         GRANT SELECT, INSERT ON tags TO alice, bob;
         GRANT USAGE ON SEQUENCE tags_id_seq TO alice;";
    let mut connection = replica(sql);
    act_as(Some("alice"));
    runs(&mut connection, "INSERT INTO tags (label) VALUES ('a')");
    act_as(Some("bob"));
    fails(
        &mut connection,
        "INSERT INTO tags (label) VALUES ('b')",
        "permission denied for sequence tags_id_seq",
    );
    runs(&mut connection, "INSERT INTO tags (id, label) VALUES (7, 'b')");

    let mut connection = replica(
        "CREATE TABLE tags (id SERIAL PRIMARY KEY, label TEXT);
         GRANT SELECT, INSERT ON tags TO alice, bob;",
    );
    for role in ["alice", "bob"] {
        act_as(Some(role));
        fails(
            &mut connection,
            "INSERT INTO tags (label) VALUES ('a')",
            "permission denied for sequence tags_id_seq",
        );
    }
}

/// A view over a table no acting role reaches is a table on the replica.
#[test]
fn a_view_table_draws_its_key_for_every_role_or_for_none() {
    let sql = "CREATE ROLE mover;
         CREATE TABLE resources (id SERIAL PRIMARY KEY, parent_id INT NOT NULL);
         ALTER TABLE resources OWNER TO mover;
         CREATE VIEW moves AS SELECT id, parent_id FROM resources;
         ALTER VIEW moves OWNER TO mover;
         GRANT SELECT, INSERT ON moves TO alice, bob;";
    let mut connection = replica(sql);
    for (id, role) in [(1, "alice"), (2, "bob")] {
        act_as(Some(role));
        fails(
            &mut connection,
            "INSERT INTO moves (parent_id) VALUES (1)",
            "permission denied for sequence resources_id_seq",
        );
        runs(&mut connection, &format!("INSERT INTO moves VALUES ({id}, 1)"));
    }
    let ranked = sql.replace("(id SERIAL", "(rank SERIAL, id SERIAL");
    let error = batch(&format!("{ranked} GRANT USAGE ON SEQUENCE resources_id_seq TO alice;"))
        .translate(&options())
        .expect_err("one role draws the key");
    assert!(error.to_string().contains("only some of the acting roles may advance"), "{error}");
}

/// An insert returning only what it writes goes through the view, whose
/// triggers hold each role to its grants.
#[test]
fn a_returning_insert_through_the_view_is_held_to_each_grant() {
    let sql = "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags USING (true);
         GRANT SELECT ON tags TO alice, bob;
         GRANT INSERT ON tags TO alice;";
    let mut connection = replica(sql);
    let insert = "INSERT INTO tags (id, label) VALUES (1, 'a') RETURNING label";
    act_as(Some("bob"));
    let error = translated(&mut connection, sql, insert, &options()).expect_err("no INSERT");
    assert!(error.contains("permission denied for table tags"), "{error}");
    act_as(Some("alice"));
    translated(&mut connection, sql, insert, &options()).expect("alice inserts");
    assert_eq!(stored(&mut connection), "1a");
}

#[test]
fn truncate_empties_the_table_for_the_roles_holding_it() {
    for (security, stored) in [
        ("", "tags"),
        (
            "ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
             CREATE POLICY own ON tags USING (id = 1);",
            "tags_rls",
        ),
    ] {
        for holds in ["TRUNCATE", "INSERT, UPDATE, DELETE, TRUNCATE"] {
            let others = holds.trim_end_matches("TRUNCATE").trim_end_matches(", ");
            let bob = if others.is_empty() {
                String::new()
            } else {
                format!("GRANT {others} ON tags TO bob;")
            };
            let sql = format!(
                "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT); {security}
                 GRANT SELECT ON tags TO alice, bob;
                 GRANT {holds} ON tags TO alice; {bob}"
            );
            let mut connection = replica(&sql);
            act_as(Some("alice"));
            deliver(&mut connection, &format!("INSERT INTO {stored} VALUES (1, 'a'), (2, 'b')"));
            let truncate = |connection: &mut SqliteConnection| {
                translated(connection, &sql, "TRUNCATE tags", &options())
            };
            for (role, expected) in
                [(Some("bob"), "permission denied for table tags"), (None, UNKNOWN)]
            {
                act_as(role);
                let error = truncate(&mut connection).expect_err("no TRUNCATE");
                assert!(error.contains(expected), "{error}");
            }
            assert_eq!(count(&mut connection, &format!("SELECT count(*) FROM {stored}")), 2);
            act_as(Some("alice"));
            truncate(&mut connection).expect("alice holds TRUNCATE");
            assert_eq!(count(&mut connection, &format!("SELECT count(*) FROM {stored}")), 0);
        }
    }
}

/// The single statement `query` translates to over `sql`.
fn query_over(sql: &str, query: &str) -> String {
    let schema = batch(sql).batch().build_schema().expect("schema");
    let script = Pg2Sqlite::default()
        .sql(query)
        .expect("parse")
        .translate_with_schema(&schema, &options())
        .unwrap_or_else(|error| panic!("{error}"));
    script.iter().last().expect("a query").to_string()
}

#[test]
fn a_locking_read_needs_update_and_reads_its_policies() {
    let sql = "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY reads ON tags FOR SELECT USING (true);
         CREATE POLICY changes ON tags FOR UPDATE TO alice USING (id = 2);
         CREATE POLICY rest ON tags FOR UPDATE TO bob USING (id > 1);
         GRANT SELECT ON tags TO alice, bob;";
    let both = format!("{sql} GRANT UPDATE ON tags TO alice, bob;");
    let mut connection = tags_with(&both, &options());
    let locking = query_over(&both, "SELECT sum(id) FROM (SELECT id FROM tags FOR UPDATE) AS t");
    for (role, sum) in [("alice", 2), ("bob", 5)] {
        act_as(Some(role));
        assert_eq!(count(&mut connection, &locking), sum, "{role}");
    }
    act_as(None);
    fails(&mut connection, &locking, UNKNOWN);

    let one = format!("{sql} GRANT UPDATE ON tags TO alice;");
    let mut connection = tags_with(&one, &options());
    for (written, first) in [
        ("SELECT id FROM tags ORDER BY id FOR UPDATE", 2),
        ("SELECT id FROM tags WHERE id > 0 ORDER BY id LIMIT 1 FOR SHARE", 2),
    ] {
        let locking = query_over(&one, written);
        act_as(Some("alice"));
        assert_eq!(count(&mut connection, &locking), first, "{written}");
        act_as(Some("bob"));
        let error = query_value::<i64>(&mut connection, &locking, []).expect_err("no UPDATE");
        assert!(error.to_string().contains("permission denied for table tags"), "{error}");
        act_as(None);
        let error = query_value::<i64>(&mut connection, &locking, []).expect_err("no role");
        assert!(error.to_string().contains(UNKNOWN), "{error}");
    }
}

#[test]
fn a_locking_read_reads_past_what_another_roles_policy_reads() {
    let sql = "CREATE TABLE owned (id INT PRIMARY KEY);
         GRANT SELECT ON owned TO alice;
         CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY reads ON tags FOR SELECT USING (true);
         CREATE POLICY changes ON tags FOR UPDATE TO alice USING (id IN (SELECT id FROM owned));
         CREATE POLICY rest ON tags FOR UPDATE TO bob USING (id > 1);
         GRANT SELECT, UPDATE ON tags TO alice, bob;";
    let mut connection = tags_with(sql, &options());
    deliver(&mut connection, "INSERT INTO owned_rls (id) VALUES (2)");
    let locking = query_over(sql, "SELECT sum(id) FROM (SELECT id FROM tags FOR UPDATE) AS t");
    for (role, sum) in [("alice", 2), ("bob", 5)] {
        let _authorizer = authorize(&mut connection, role);
        assert_eq!(count(&mut connection, &locking), sum, "{role}");
        connection.remove_authorizer();
    }
}

#[test]
fn a_locking_read_is_refused_what_the_roles_own_policies_may_not_read() {
    let owned = "USING (id IN (SELECT id FROM owned))";
    for (reads, changes, view) in [
        ("USING (true)", owned, false),
        (owned, "USING (true)", false),
        (owned, "USING (id > 1)", false),
        ("USING (true)", owned, true),
    ] {
        let sql = format!(
            "CREATE TABLE owned (id INT PRIMARY KEY);
             GRANT SELECT ON owned TO alice;
             CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
             ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
             CREATE POLICY reads ON tags FOR SELECT {reads};
             CREATE POLICY changes ON tags FOR UPDATE {changes};
             GRANT SELECT, UPDATE ON tags TO alice, bob;
             CREATE VIEW labels WITH (security_invoker = true) AS SELECT id FROM tags;
             GRANT SELECT, UPDATE ON labels TO alice, bob;"
        );
        let mut connection = tags_with(&sql, &options());
        deliver(&mut connection, "INSERT INTO owned_rls (id) VALUES (2)");
        let from = if view { "labels" } else { "tags" };
        let locking = query_over(
            &sql,
            &format!("SELECT sum(id) FROM (SELECT id FROM {from} FOR UPDATE) AS t"),
        );
        let _alice = authorize(&mut connection, "alice");
        assert_eq!(count(&mut connection, &locking), 2, "{reads} {changes}");
        let bob = authorize(&mut connection, "bob");
        let error = query_value::<i64>(&mut connection, &locking, [])
            .expect_err("bob holds nothing on owned");
        let refusal = bob.refusal(&error).unwrap_or_else(|| error.to_string());
        assert!(
            refusal.contains("permission denied for table owned"),
            "{reads} {changes} {from}: {refusal}"
        );
        connection.remove_authorizer();
    }
}

#[test]
fn a_locking_read_every_role_is_refused_is_not_translated() {
    let sql = "CREATE TABLE tags (id INT PRIMARY KEY); GRANT SELECT ON tags TO alice, bob;";
    let schema = batch(sql).batch().build_schema().expect("schema");
    let error = Pg2Sqlite::default()
        .sql("SELECT id FROM tags FOR UPDATE")
        .expect("parse")
        .translate_with_schema(&schema, &options())
        .expect_err("no role may lock");
    assert!(error.to_string().contains("permission denied for table tags"), "{error}");
}

#[test]
fn a_strict_insert_past_the_view_is_held_to_each_grant() {
    let strict = options().with_strict_rls_validation();
    let sql = "CREATE TABLE tags (id SERIAL PRIMARY KEY, label TEXT, note TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags USING (true);
         GRANT SELECT ON tags TO alice, bob;
         GRANT INSERT, UPDATE ON tags TO alice;
         GRANT USAGE ON SEQUENCE tags_id_seq TO alice;
         GRANT INSERT (id, label), UPDATE (label) ON tags TO bob;";
    let mut connection = replica_with(sql, &strict);
    let mut insert = |role, statement: &str| {
        act_as(role);
        translated(&mut connection, sql, statement, &strict)
    };
    for (statement, refusal) in [
        ("INSERT INTO tags (label) VALUES ('a') RETURNING id", "sequence tags_id_seq"),
        ("INSERT INTO tags (id, note) VALUES (5, 'n') RETURNING id", "table tags"),
        ("INSERT INTO tags (id, note) SELECT 6, 'n' RETURNING id", "table tags"),
        (
            "INSERT INTO tags (id, label) VALUES (5, 'b') \
             ON CONFLICT (id) DO UPDATE SET note = 'm' RETURNING id",
            "table tags",
        ),
    ] {
        let error = insert(Some("bob"), statement).expect_err(statement);
        assert!(error.contains(&format!("permission denied for {refusal}")), "{error}");
        let error = insert(None, statement).expect_err(statement);
        assert!(error.contains(UNKNOWN), "{error}");
        insert(Some("alice"), statement).unwrap_or_else(|error| panic!("{error}"));
    }
    insert(Some("bob"), "INSERT INTO tags (id, label) VALUES (9, 'b') RETURNING id")
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(count(&mut connection, "SELECT count(*) FROM tags_rls WHERE id = 9"), 1);

    let schema = batch(sql).batch().build_schema().expect("schema");
    let error = Pg2Sqlite::default()
        .sql("INSERT INTO tags DEFAULT VALUES RETURNING id")
        .expect("parse")
        .translate_with_schema(&schema, &strict)
        .expect_err("no source to hold the refusal");
    assert!(error.to_string().contains("DEFAULT VALUES"), "{error}");
}

#[test]
fn a_strict_insert_past_the_view_reads_what_each_role_may() {
    let strict = options().with_strict_rls_validation();
    let sql = "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags USING (true);
         GRANT SELECT, INSERT, UPDATE ON tags TO alice;
         GRANT SELECT (id), INSERT, UPDATE ON tags TO bob;";
    let mut connection = replica_with(sql, &strict);
    for statement in [
        "INSERT INTO tags (id, label) VALUES (1, 'a') RETURNING label",
        "INSERT INTO tags (id, label) VALUES (1, 'b') RETURNING *",
        "INSERT INTO tags (id, label) VALUES (1, 'c') \
         ON CONFLICT (id) DO UPDATE SET label = excluded.label",
        "INSERT INTO tags (id, label) VALUES (1, 'd') \
         ON CONFLICT (id) DO UPDATE SET label = 'e' WHERE tags.label = 'c'",
    ] {
        act_as(Some("bob"));
        let error =
            translated(&mut connection, sql, statement, &strict).expect_err("bob reads no label");
        assert!(error.contains("permission denied for table tags"), "{statement}: {error}");
    }
    act_as(Some("bob"));
    for statement in [
        "INSERT INTO tags (id, label) VALUES (1, 'a') RETURNING id",
        "INSERT INTO tags (id, label) VALUES (1, 'z') ON CONFLICT DO NOTHING",
        "INSERT INTO tags (id, label) VALUES (1, 'z') ON CONFLICT (id) DO UPDATE SET label = 'b'",
    ] {
        translated(&mut connection, sql, statement, &strict)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    act_as(Some("alice"));
    translated(
        &mut connection,
        sql,
        "INSERT INTO tags (id, label) VALUES (1, 'c') \
         ON CONFLICT (id) DO UPDATE SET label = excluded.label RETURNING label",
        &strict,
    )
    .expect("alice reads the label");
    assert_eq!(stored(&mut connection), "1c");
}

#[test]
fn a_view_is_written_by_the_roles_granted_it() {
    let mut connection = replica(
        "CREATE ROLE keeper;
         CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags OWNER TO keeper;
         CREATE VIEW shown AS SELECT id, label FROM tags;
         ALTER VIEW shown OWNER TO keeper;
         GRANT SELECT ON tags, shown TO alice, bob;
         GRANT INSERT, UPDATE (id) ON shown TO alice;
         GRANT UPDATE (label), DELETE ON shown TO bob;",
    );
    let denied = "permission denied for view shown";
    act_as(Some("alice"));
    runs(&mut connection, "INSERT INTO shown VALUES (1, 'a')");
    runs(&mut connection, "UPDATE shown SET id = 2");
    fails(&mut connection, "UPDATE shown SET label = 'x'", denied);
    fails(&mut connection, "DELETE FROM shown", denied);
    act_as(Some("bob"));
    fails(&mut connection, "INSERT INTO shown VALUES (3, 'b')", denied);
    fails(&mut connection, "UPDATE shown SET id = 3", denied);
    runs(&mut connection, "UPDATE shown SET label = 'x'");
    assert_eq!(count(&mut connection, "SELECT id FROM tags WHERE label = 'x'"), 2);
    act_as(None);
    fails(&mut connection, "DELETE FROM shown", UNKNOWN);
    act_as(Some("bob"));
    runs(&mut connection, "DELETE FROM shown");
}

#[test]
fn a_definer_body_writes_as_its_owner_for_every_role() {
    let mut connection = replica(
        "CREATE ROLE keeper;
         CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         CREATE TABLE log (tag INT PRIMARY KEY);
         ALTER TABLE log OWNER TO keeper;
         ALTER TABLE log ENABLE ROW LEVEL SECURITY;
         CREATE POLICY one ON log TO alice USING (tag = 1);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
           SET search_path = '' AS $$
         BEGIN
           INSERT INTO public.log VALUES (NEW.id) ON CONFLICT DO NOTHING;
           RETURN NULL;
         END $$;
         ALTER FUNCTION note() OWNER TO keeper;
         CREATE TRIGGER noted AFTER INSERT ON tags FOR EACH ROW EXECUTE FUNCTION note();
         GRANT SELECT, INSERT ON tags TO alice, bob;
         GRANT SELECT ON log TO alice, bob;
         GRANT INSERT ON log TO bob;",
    );
    for (id, role) in [(1, "alice"), (2, "bob")] {
        act_as(Some(role));
        runs(&mut connection, &format!("INSERT INTO tags VALUES ({id}, 'a')"));
    }
    assert_eq!(count(&mut connection, "SELECT count(*) FROM log_rls"), 2);
    for (role, rows) in [("alice", 1), ("bob", 0)] {
        act_as(Some(role));
        assert_eq!(count(&mut connection, "SELECT count(*) FROM log"), rows, "{role}");
        execute(&mut connection, "INSERT INTO log VALUES (9)", []).expect_err(role);
    }
}

#[test]
fn an_unknown_role_fails_every_command_whatever_the_policies() {
    for policies in [
        "CREATE POLICY labelled ON tags USING (label IS NOT NULL);",
        "CREATE POLICY every ON tags USING (true);",
        "ALTER ROLE alice BYPASSRLS; ALTER ROLE bob BYPASSRLS;",
        "",
    ] {
        let mut connection = tags(policies);
        let before = stored(&mut connection);
        let locking = query_over(&guarded(policies), "SELECT id FROM tags FOR UPDATE");
        for role in [Some("mallory"), None] {
            act_as(role);
            for statement in [
                "SELECT id FROM tags",
                &locking,
                "UPDATE tags SET label = 'taken'",
                "DELETE FROM tags",
            ] {
                let error = query_value::<i64>(&mut connection, statement, [])
                    .expect_err("an unknown role is refused");
                assert!(
                    error.to_string().contains(UNKNOWN),
                    "{policies} {role:?} running {statement}: {error}"
                );
            }
            execute(&mut connection, "INSERT INTO tags VALUES (30, 'taken')", [])
                .expect_err("an unknown role inserts nothing");
        }
        assert_eq!(stored(&mut connection), before, "{policies}");
    }
}

#[test]
fn a_trigger_fires_for_the_one_role_writing_its_table() {
    let mut connection = replica(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         CREATE TABLE log (tag INT PRIMARY KEY);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log VALUES (NEW.id); RETURN NULL; END $$;
         CREATE TRIGGER noted AFTER INSERT ON tags FOR EACH ROW EXECUTE FUNCTION note();
         GRANT SELECT ON tags, log TO alice, bob;
         GRANT INSERT ON tags, log TO bob;",
    );
    act_as(Some("bob"));
    runs(&mut connection, "INSERT INTO tags VALUES (1, 'a')");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM log"), 1);
}

#[test]
fn one_acting_role_in_the_deployment_needs_no_role_test() {
    let deployment = Deployment::new("gateway", ["alice"], []).expect("a valid deployment");
    let connection = &mut tags_with(
        &guarded("CREATE POLICY own ON tags TO alice USING (id = 1);"),
        &options().with_deployment(deployment),
    );
    assert_eq!(seen(connection, "alice"), "1");
    act_as(Some("bob"));
    query_value::<i64>(connection, "SELECT id FROM tags", []).expect_err("bob is not declared");
}

/// PostgreSQL checks the relations a policy reads as the role the policy
/// binds, so `bob` alone is denied.
#[test]
fn a_policy_reading_a_table_one_role_lacks_fails_that_role_alone() {
    let mut connection = tags(
        "CREATE TABLE owned (id INT PRIMARY KEY);
         GRANT SELECT ON owned TO alice;
         CREATE POLICY own ON tags USING (id IN (SELECT id FROM owned));",
    );
    deliver(&mut connection, "INSERT INTO owned (id) VALUES (2)");
    assert_eq!(seen(&mut connection, "alice"), "2");
    let authorizer = authorize(&mut connection, "bob");
    let error = query_value::<i64>(&mut connection, "SELECT count(*) FROM tags", [])
        .expect_err("bob holds nothing on owned");
    assert_eq!(
        authorizer.refusal(&error).as_deref(),
        Some("42501: permission denied for table owned")
    );
}
