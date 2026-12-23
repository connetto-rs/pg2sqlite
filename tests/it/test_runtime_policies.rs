//! Policies and default deny of each acting role, held by one
//! script whose connections answer the role they act as.

use diesel::SqliteConnection;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::Deployment;

use crate::{
    helpers::raw_query::{execute, query_value},
    test_runtime_role::{act_as, batch, count, deliver, options, replica_with},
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
fn a_locking_read_reads_the_update_policies() {
    let sql = "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY reads ON tags FOR SELECT USING (true);
         CREATE POLICY changes ON tags FOR UPDATE TO alice USING (id = 2);
         CREATE POLICY rest ON tags FOR UPDATE TO bob USING (id > 1);
         GRANT SELECT, UPDATE ON tags TO alice, bob;";
    let mut connection = tags_with(sql, &options());
    let locking = query_over(sql, "SELECT sum(id) FROM (SELECT id FROM tags FOR UPDATE) AS t");
    for (role, sum) in [("alice", 2), ("bob", 5)] {
        act_as(Some(role));
        assert_eq!(count(&mut connection, &locking), sum, "{role}");
    }
    act_as(None);
    fails(&mut connection, &locking, UNKNOWN);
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
