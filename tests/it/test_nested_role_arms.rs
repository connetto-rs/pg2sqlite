//! Policies of one table read in place inside the policies of another, on a
//! replica serving several roles.

use diesel::SqliteConnection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_traits::structs::Deployment;

use crate::{
    helpers::raw_query::{execute, query, query_value},
    test_runtime_role::{act_as, batch, deliver, hosting},
    test_shared_role_conditions::{cursors, serving},
};

const ROLES: [&str; 3] = ["alice", "bob", "carol"];

/// A policy on `table` for each of [`ROLES`] whose condition is not empty.
fn each(table: &str, conditions: [&str; 3]) -> String {
    ROLES
        .iter()
        .zip(conditions)
        .filter(|(_, condition)| !condition.is_empty())
        .map(|(role, condition)| {
            format!("CREATE POLICY {role}_{table} ON {table} TO {role} USING ({condition});")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Items judged by policies reading notes, which `carol` may not read, so
/// that the replica reads the notes in place of their name.
fn schema(items: &str, notes: [&str; 3]) -> String {
    format!(
        "CREATE ROLE carol;
         CREATE TABLE items (id INT PRIMARY KEY, label TEXT);
         CREATE TABLE notes (id INT PRIMARY KEY, item INT NOT NULL, body TEXT);
         CREATE TABLE marks (id INT PRIMARY KEY, note INT NOT NULL);
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         {items} {}
         GRANT SELECT, UPDATE, DELETE ON items TO alice, bob, carol;
         GRANT SELECT ON notes TO alice, bob;
         GRANT SELECT ON marks TO alice, bob, carol;",
        each("notes", notes)
    )
}

fn replica(sql: &str, roles: &[&str]) -> SqliteConnection {
    seeded(translated(sql, &serving(roles)))
}

/// A replica whose policies exempt no write, which leaves SQLite free to fill
/// the set of an `IN` ahead of the conditions beside it. It is read alone, its
/// triggers dropped for the seed to pass.
fn unexempted(sql: &str, roles: &[&str]) -> SqliteConnection {
    let deployment =
        Deployment::new("gateway", roles.iter().copied(), []).expect("a valid deployment");
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment)
        .with_runtime_role_function("request_role")
        .with_rls_audit_table_name("rls_audit");
    let mut connection = translated(sql, &options);
    for trigger in
        query(&mut connection, "SELECT name FROM sqlite_schema WHERE type = 'trigger'", [])
            .expect("the triggers")
    {
        let dropped = format!("DROP TRIGGER \"{}\"", trigger.get::<String>(0));
        execute(&mut connection, &dropped, []).expect("drop the trigger");
    }
    seeded(connection)
}

fn translated(sql: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    let script = batch(sql).translate(options).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    hosting(&script)
}

fn seeded(mut connection: SqliteConnection) -> SqliteConnection {
    act_as(Some("alice"));
    let marks = query_value::<String>(
        &mut connection,
        "SELECT max(name) FROM sqlite_schema WHERE name IN ('marks', 'marks_rls')",
        [],
    )
    .expect("the table of marks");
    for row in [
        "items_rls VALUES (1, '{\"k\": 1}'), (2, '{\"k\": 2}'), (3, '\"x\"'), (4, '\"y\"'), (5, '{}')",
        "notes_rls VALUES (1, 1, '{\"k\": 1}'), (2, 2, 'x'), (3, 3, '{\"k\": 3}'), (4, 5, 'y')",
        &format!("{marks} VALUES (1, 2), (2, 3)"),
    ] {
        deliver(&mut connection, &format!("INSERT INTO {row}"));
    }
    connection
}

fn read(connection: &mut SqliteConnection, role: Option<&str>) -> Result<String, String> {
    act_as(role);
    query_value(
        connection,
        "SELECT coalesce(group_concat(id), '') FROM (SELECT id FROM items ORDER BY id)",
        [],
    )
    .map_err(|error| error.to_string())
}

/// What `role` reads and may write, each write undone.
fn answers(connection: &mut SqliteConnection, role: Option<&str>) -> Vec<Result<String, String>> {
    let mut answers = vec![read(connection, role)];
    for write in ["UPDATE items SET label = '{\"k\": 7}'", "DELETE FROM items WHERE id > 1"] {
        execute(connection, "SAVEPOINT attempt", []).expect("savepoint");
        let answer = execute(connection, write, []).map_err(|error| error.to_string()).map(|_| {
            query_value::<String>(
                connection,
                "SELECT group_concat(id || ':' || label) \
                 FROM (SELECT * FROM items_rls ORDER BY id)",
                [],
            )
            .expect("the stored rows")
        });
        execute(connection, "ROLLBACK TO attempt", []).expect("rollback");
        execute(connection, "RELEASE attempt", []).expect("release");
        answers.push(answer);
    }
    answers
}

/// Holds a replica of `sql` serving every role to what one serving each role
/// alone answers it.
fn each_answers_as_alone(sql: &str) {
    let mut together = replica(sql, &ROLES);
    for role in ROLES {
        let alone = answers(&mut replica(sql, &[role]), Some(role));
        assert!(alone[0].is_ok(), "{role}: {alone:?}\n{sql}");
        assert_eq!(answers(&mut together, Some(role)), alone, "{role}: {sql}");
    }
}

const NOTED: &str = "id IN (SELECT item FROM notes)";
const MAY_FAIL: &str = "label::json -> 'k' IS NOT NULL";
const NOTE_MAY_FAIL: &str = "body::json -> 'k' IS NOT NULL";

/// The policies on items reading notes for `alice` alone, as the right side of
/// an `AND`, the right side of an `OR` and an arm of a `CASE`.
fn reading_for_alice() -> [String; 3] {
    let guarded = format!("{NOTED} AND {MAY_FAIL}");
    [
        each("items", [NOTED, "id > 2", "id < 4"]),
        format!(
            "CREATE POLICY every ON items USING (id > 0);
             CREATE POLICY noted ON items AS RESTRICTIVE TO alice USING ({NOTED});"
        ),
        each("items", [&guarded, "id > 2", "id < 4"]),
    ]
}

/// The cursors `SELECT` opens show whether an arm no reaching role matches is
/// still there, `bob` alone holding a policy on notes that reads marks.
#[test]
fn an_arm_of_a_role_that_cannot_reach_it_costs_nothing() {
    for items in reading_for_alice() {
        let opened = |bob: &str| {
            let sql = schema(&items, ["id < 9", bob, "id > 0"]);
            cursors(&mut replica(&sql, &ROLES), "SELECT id FROM items")
        };
        assert_eq!(opened("id IN (SELECT note FROM marks)"), opened("id > 1"), "{items}");
    }
}

/// `person` answers `bob`, the one role reaching the notes in place, `NULL`.
fn compared(condition: &str) -> String {
    format!(
        "CREATE FUNCTION person(kind TEXT) RETURNS INT LANGUAGE sql STABLE AS
         $$ SELECT CASE WHEN kind IN ('alice', 'carol') THEN 1 END $$;
         {}
         CREATE POLICY every ON notes USING ({condition});",
        schema(&each("items", ["id > 2", NOTED, "id < 4"]), ["", "", ""])
    )
}

const MINE: &str = "item = (SELECT person(current_user))";

fn explained(condition: &str) -> usize {
    let mut connection = replica(&compared(condition), &ROLES);
    query(&mut connection, "EXPLAIN SELECT id FROM items", []).expect("explain").len()
}

/// A comparison with `NULL` admits no row, so an `OR` does without it.
#[test]
fn a_term_comparing_with_null_for_the_reaching_role_costs_nothing() {
    let plain = explained("id < 3");
    for condition in [
        format!("{MINE} OR id < 3"),
        format!("id < 3 OR {MINE}"),
        format!("({MINE} AND id > 0) OR id < 3"),
        format!("CASE WHEN {MINE} THEN true ELSE false END OR id < 3"),
    ] {
        assert_eq!(explained(&condition), plain, "{condition}");
    }
}

/// A `NULL` whose place tells it from false, and one beside a condition that
/// may fail, answer as on a replica serving the role alone.
#[test]
fn a_comparison_with_null_answers_as_on_a_replica_serving_the_role_alone() {
    for condition in [
        format!("{MINE} OR id < 3"),
        format!("NOT ({MINE} OR id > 9)"),
        format!("({MINE} OR id > 9) IS NULL"),
        format!("CASE WHEN {MINE} OR id < 3 THEN true ELSE id > 3 END"),
        format!("({NOTE_MAY_FAIL} AND {MINE}) OR id < 3"),
        format!("{MINE} OR (id <> 2 AND {NOTE_MAY_FAIL})"),
    ] {
        let sql = compared(&condition);
        let mut together = replica(&sql, &ROLES);
        for role in ROLES {
            let alone = answers(&mut replica(&sql, &[role]), Some(role));
            assert_eq!(answers(&mut together, Some(role)), alone, "{role}: {condition}");
        }
    }
}

/// Each role reads and writes what a replica serving it alone answers.
#[test]
fn each_role_keeps_the_answers_of_a_replica_serving_it_alone() {
    let marked = "id IN (SELECT note FROM marks)";
    let mut policies = reading_for_alice().to_vec();
    policies.extend([
        each("items", [NOTED, NOTED, "id < 4"]),
        each("items", [NOTED, &format!("id > 2 AND {NOTED}"), "id < 4"]),
        each("items", ["id NOT IN (SELECT item FROM notes)", NOTED, "id < 4"]),
        each("items", [&format!("{NOTED} OR label = '\"y\"'"), "label = '\"x\"'", "id < 4"]),
    ]);
    for items in policies {
        for notes in [
            ["id < 3", marked, "id > 0"],
            [marked, "id = 4", "id > 0"],
            [&format!("id <> 2 AND id <> 4 AND {NOTE_MAY_FAIL}"), marked, "id > 0"],
            [marked, &format!("id = 1 AND {NOTE_MAY_FAIL}"), "id > 0"],
        ] {
            let sql = schema(&items, notes);
            each_answers_as_alone(&sql);
        }
    }
}

/// Role tests of the notes beside a condition that may fail, on either side
/// of an `AND`, alone, and below a `CASE` of the source.
#[test]
fn a_role_test_beside_any_condition_keeps_the_answers() {
    let marked = "id IN (SELECT note FROM marks)";
    let failing = format!("id <> 2 AND id <> 4 AND {NOTE_MAY_FAIL} AND {marked}");
    let strict = format!(
        "CREATE POLICY strict ON notes AS RESTRICTIVE TO alice
         USING (id <> 2 AND id <> 4 AND {NOTE_MAY_FAIL});"
    );
    let shut = "CREATE POLICY shut ON notes AS RESTRICTIVE TO bob USING (false);";
    let marks_unread = "ALTER TABLE marks ENABLE ROW LEVEL SECURITY;
         CREATE POLICY alice_marks ON marks TO alice USING (note::text::json IS NOT NULL);
         CREATE POLICY bob_marks ON marks TO bob USING (id > 1);
         REVOKE SELECT ON marks FROM carol;";
    let listing = "CREATE VIEW listed WITH (security_invoker = true) AS
             SELECT CASE WHEN id < 3 THEN item ELSE item + 0 END AS item FROM notes;
         GRANT SELECT ON listed TO alice, bob;
         CREATE POLICY listing ON items AS RESTRICTIVE TO alice
             USING (id IN (SELECT item FROM listed));";
    let [noted, _, guarded] = reading_for_alice();
    for (items, notes, more) in [
        (&noted, ["true", marked, "id > 0"], strict.as_str()),
        (&noted, [marked, marked, "id > 0"], shut),
        (&noted, [marked, marked, "id > 0"], marks_unread),
        (&noted, ["id < 4", marked, "id > 0"], listing),
        (&guarded, ["true", "", ""], ""),
        (&guarded, [failing.as_str(), marked, "id > 0"], ""),
    ] {
        let sql = format!("{} {more}", schema(items, notes));
        each_answers_as_alone(&sql);
    }
}

/// SQLite may fill the set an `IN` reads before it evaluates the role test
/// beside it, so `bob` is spared the notes only `alice`'s policies fail on.
#[test]
fn a_note_that_fails_one_role_fails_no_other() {
    let mut policies = reading_for_alice().to_vec();
    policies.push(format!("CREATE POLICY alice_items ON items TO alice USING ({NOTED});"));
    for items in policies {
        let sql = schema(&items, [NOTE_MAY_FAIL, "id > 1", "id > 0"]);
        for serve in [replica, unexempted] {
            let mut together = serve(&sql, &ROLES);
            let failing = read(&mut together, Some("alice"));
            assert_eq!(failing, Err("malformed JSON".to_owned()), "{sql}");
            for role in ["bob", "carol"] {
                let alone = read(&mut serve(&sql, &[role]), Some(role));
                assert!(alone.is_ok(), "{role}: {alone:?}");
                assert_eq!(read(&mut together, Some(role)), alone, "{role}: {sql}");
            }
        }
    }
}

#[test]
fn a_connection_acting_as_no_served_role_gets_nothing() {
    for items in reading_for_alice() {
        let mut together = replica(&schema(&items, ["id < 9", "id > 1", "id > 0"]), &ROLES);
        for role in [Some("mallory"), None] {
            for answer in answers(&mut together, role) {
                let refusal = answer.expect_err("a refusal");
                assert!(refusal.contains("answers no acting role"), "{role:?}: {refusal}");
            }
        }
    }
}
