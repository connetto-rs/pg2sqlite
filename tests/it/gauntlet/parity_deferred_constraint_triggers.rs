//! Parity for `DEFERRABLE INITIALLY DEFERRED` constraint triggers, with
//! connetto-schema's `resources_parent_required` and
//! `resource_parents_required` and their `check_resource_edge` body.
//!
//! PostgreSQL runs the body at commit against the rows as they stand then, so
//! a resource inserted before its parent edge commits, and a commit that
//! leaves one orphaned fails and rolls back. The replica commits through the
//! script's `before_commit` statements and has to accept and refuse the same
//! transactions and leave the same rows.

use diesel::{QueryResult, connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{Outcome, apply, fresh_database};

use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

/// connetto-schema `f276257`'s tables reduced to the columns the check reads,
/// with its body and triggers verbatim but for the identifier type.
const SOURCE: &str = "
CREATE SCHEMA authz_write;
CREATE TABLE resources (id TEXT PRIMARY KEY, kind TEXT NOT NULL);
CREATE TABLE resource_parents (id TEXT PRIMARY KEY, parent_id TEXT NOT NULL);
CREATE FUNCTION authz_write.check_resource_edge() RETURNS TRIGGER
LANGUAGE plpgsql SET search_path = '' AS $$
DECLARE
  orphan TEXT;
BEGIN
  SELECT resource.id INTO orphan FROM public.resources resource
  WHERE resource.id IN (OLD.id, NEW.id) AND resource.kind IN ('folder', 'project')
    AND NOT EXISTS (SELECT 1 FROM public.resource_parents edge WHERE edge.id = resource.id);
  IF orphan IS NOT NULL THEN
    RAISE EXCEPTION 'resource % requires a parent edge', orphan USING ERRCODE = 'check_violation';
  END IF;
  RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER resources_parent_required AFTER INSERT OR UPDATE ON resources
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION authz_write.check_resource_edge();
CREATE CONSTRAINT TRIGGER resource_parents_required AFTER DELETE OR UPDATE ON resource_parents
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION authz_write.check_resource_edge();
";

diesel::table! {
    resources (id) {
        id -> Text,
        kind -> Text,
    }
}

struct Replica {
    connection: SqliteConnection,
    before_commit: Vec<String>,
}

fn replica() -> Replica {
    let script = BothCatalogs::default()
        .sql(SOURCE)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate");
    let before_commit = script.before_commit.clone();
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    Replica { connection, before_commit }
}

fn postgres() -> postgres_harness::ServerDatabase {
    let mut connection = fresh_database();
    apply(connection.connection(), SOURCE).expect("apply the schema on PostgreSQL");
    connection
}

/// Runs `writes` in one transaction and commits it, rolling back a failed
/// commit on SQLite as PostgreSQL rolls it back.
fn transaction<C: SimpleConnection>(
    connection: &mut C,
    before_commit: &[String],
    writes: &str,
) -> QueryResult<()> {
    connection.batch_execute("BEGIN")?;
    let committed = connection.batch_execute(writes).and_then(|()| {
        before_commit.iter().try_for_each(|statement| connection.batch_execute(statement))?;
        connection.batch_execute("COMMIT")
    });
    if committed.is_err() {
        connection.batch_execute("ROLLBACK")?;
    }
    committed
}

/// Each transaction's outcome.
fn run<C: SimpleConnection>(
    connection: &mut C,
    before_commit: &[String],
    transactions: &[&str],
) -> Vec<Outcome> {
    transactions
        .iter()
        .map(|writes| Outcome::of(&transaction(connection, before_commit, writes)))
        .collect()
}

/// Asserts PostgreSQL and the replica agree on each transaction and on the
/// resources left after the last, and that PostgreSQL leaves `expected`.
fn assert_parity(transactions: &[&str], expected: &[Outcome]) {
    let mut postgres = postgres();
    let mut on_postgres = run(postgres.connection(), &[], transactions);
    on_postgres.push(Outcome::Rows(
        resources::table
            .select(resources::id)
            .order(resources::id)
            .load(postgres.connection())
            .expect("read the resources on PostgreSQL"),
    ));
    assert_eq!(on_postgres, expected, "PostgreSQL disagrees with the expectation");
    let Replica { mut connection, before_commit } = replica();
    let mut on_replica = run(&mut connection, &before_commit, transactions);
    on_replica.push(Outcome::Rows(
        resources::table
            .select(resources::id)
            .order(resources::id)
            .load(&mut connection)
            .expect("read the resources on SQLite"),
    ));
    assert_eq!(on_replica, on_postgres, "the replica disagrees with PostgreSQL");
}

const SEED: &str = "
INSERT INTO resources VALUES ('f1', 'folder');
INSERT INTO resource_parents VALUES ('f1', 'root');
";

#[test]
fn checks_of_two_triggers_run_in_the_order_they_were_queued() {
    let mut postgres = postgres();
    let Replica { mut connection, before_commit } = replica();
    transaction(postgres.connection(), &[], SEED).expect("seed PostgreSQL");
    transaction(&mut connection, &before_commit, SEED).expect("seed the replica");
    for (writes, refused) in [
        (
            "DELETE FROM resource_parents WHERE id = 'f1';
             INSERT INTO resources VALUES ('p1', 'project');",
            "resource f1 requires a parent edge",
        ),
        (
            "INSERT INTO resources VALUES ('p1', 'project');
             DELETE FROM resource_parents WHERE id = 'f1';",
            "resource p1 requires a parent edge",
        ),
    ] {
        let on_postgres = transaction(postgres.connection(), &[], writes).expect_err(writes);
        assert!(on_postgres.to_string().contains(refused), "PostgreSQL: {on_postgres}");
        let on_replica = transaction(&mut connection, &before_commit, writes).expect_err(writes);
        assert!(on_replica.to_string().contains(refused), "replica: {on_replica}");
    }
}

#[test]
fn deferred_constraints_check_the_final_transaction_state() {
    let cases: &[(&str, &[&str], &[Outcome])] = &[
        (
            "an_edge_inserted_after_its_resource_commits",
            &[SEED],
            &[Outcome::Accepted, Outcome::Rows(vec!["f1".into()])],
        ),
        (
            "a_resource_left_without_an_edge_fails_the_commit",
            &["INSERT INTO resources VALUES ('p1', 'project');"],
            &[Outcome::Refused, Outcome::Rows(Vec::new())],
        ),
        (
            "a_resource_needing_no_edge_commits_without_one",
            &["INSERT INTO resources VALUES ('d1', 'document');"],
            &[Outcome::Accepted, Outcome::Rows(vec!["d1".into()])],
        ),
        (
            "removing_the_edge_of_a_kept_resource_fails_the_commit",
            &[SEED, "DELETE FROM resource_parents WHERE id = 'f1';"],
            &[Outcome::Accepted, Outcome::Refused, Outcome::Rows(vec!["f1".into()])],
        ),
        (
            "removing_the_edge_and_its_resource_together_commits",
            &[
                SEED,
                "DELETE FROM resource_parents WHERE id = 'f1';
             DELETE FROM resources WHERE id = 'f1';",
            ],
            &[Outcome::Accepted, Outcome::Accepted, Outcome::Rows(Vec::new())],
        ),
        (
            "turning_a_resource_into_a_folder_needs_an_edge_by_commit",
            &[
                "INSERT INTO resources VALUES ('d1', 'document');",
                "UPDATE resources SET kind = 'folder' WHERE id = 'd1';",
                "UPDATE resources SET kind = 'folder' WHERE id = 'd1';
             INSERT INTO resource_parents VALUES ('d1', 'root');",
            ],
            &[
                Outcome::Accepted,
                Outcome::Refused,
                Outcome::Accepted,
                Outcome::Rows(vec!["d1".into()]),
            ],
        ),
    ];
    for (case_name, transactions, expected) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_parity(transactions, expected);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}
