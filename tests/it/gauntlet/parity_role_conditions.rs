//! Parity for policy conditions that may fail on a row an earlier operand
//! decides, on a replica serving several roles.

use diesel::{connection::SimpleConnection, prelude::*};
use postgres_harness::{apply, fresh_database};

use super::parity_policy_operand_order::{locked, locking_read};
use crate::{
    helpers::postgres as postgres_harness,
    test_runtime_role::{act_as, batch, deliver, hosting, options},
};

diesel::table! {
    tags (id) {
        id -> Integer,
        label -> Nullable<Text>,
    }
}

diesel::table! {
    tags_rls (id) {
        id -> Integer,
        label -> Nullable<Text>,
    }
}

type Tags = Vec<(i32, Option<String>)>;

const MAY_FAIL: &str = "label::json -> 'k' IS NOT NULL";

const SEED: &str = "(1, '{\"k\": 1}'), (2, 'x')";

const WRITES: [&str; 5] = [
    "UPDATE tags SET label = '{\"k\": 2}'",
    "UPDATE tags SET label = 'z' WHERE id = 1",
    "UPDATE tags SET id = 5 WHERE id = 1",
    "INSERT INTO tags VALUES (3, 'y')",
    "INSERT INTO tags VALUES (0, '{\"k\": 3}')",
];

/// What a statement did, a refusal by the policies apart from any other
/// failure.
#[derive(Debug, PartialEq)]
enum Answer {
    Rows(Tags),
    Violation,
    Failure,
}

fn answer(result: QueryResult<Tags>) -> Answer {
    match result {
        Ok(rows) => Answer::Rows(rows),
        Err(error) if error.to_string().contains("violates row-level security") => {
            Answer::Violation
        }
        Err(_) => Answer::Failure,
    }
}

/// Holds PostgreSQL and a replica serving `alice` and `bob` to the same
/// answers to each of them, under `policies` on `tags`.
pub(crate) fn agree(policies: &str) {
    agree_on(policies, &WRITES);
}

/// [`agree`] on the reads alone.
pub(crate) fn agree_on_reads(policies: &str) {
    agree_on(policies, &[]);
}

fn agree_on(policies: &str, writes: &[&str]) {
    let schema = format!(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         {policies}
         GRANT SELECT, INSERT, UPDATE ON tags TO alice, bob;"
    );
    let mut database = fresh_database();
    let postgres = database.connection();
    apply(postgres, &schema).expect("PostgreSQL takes the schema");
    apply(postgres, &format!("INSERT INTO tags VALUES {SEED}")).expect("seed PostgreSQL");

    let script = batch(&schema).translate(&options()).expect("translate");
    let mut sqlite = hosting(&script);
    let query = locking_read(&schema, &options());
    act_as(Some("alice"));
    deliver(&mut sqlite, &format!("INSERT INTO tags_rls VALUES {SEED}"));

    for role in ["alice", "bob"] {
        act_as(Some(role));
        apply(postgres, &format!("SET ROLE {role}")).expect("act as the role");
        assert_eq!(
            answer(tags::table.order(tags::id).load(&mut sqlite)),
            answer(tags::table.order(tags::id).load(postgres)),
            "{role} reads under {policies}"
        );
        let (replica, server) = locked(&mut sqlite, &query, postgres);
        assert_eq!(answer(replica), answer(server), "{role} locks under {policies}");
        for write in writes {
            sqlite.batch_execute("BEGIN").expect("begin on the replica");
            let replica = sqlite
                .batch_execute(write)
                .and_then(|()| tags_rls::table.order(tags_rls::id).load(&mut sqlite));
            sqlite.batch_execute("ROLLBACK").expect("roll the replica back");
            apply(postgres, "BEGIN").expect("begin on PostgreSQL");
            let server = apply(postgres, write)
                .and_then(|()| apply(postgres, "RESET ROLE"))
                .and_then(|()| tags::table.order(tags::id).load(postgres));
            apply(postgres, "ROLLBACK").expect("roll PostgreSQL back");
            assert_eq!(answer(replica), answer(server), "{role} runs {write} under {policies}");
        }
    }
}

/// `alice` and `bob` each under a policy of their own.
fn each_under(alice: &str, bob: &str) -> String {
    [("alice", alice), ("bob", bob)]
        .map(|(role, condition)| {
            format!(
                "CREATE POLICY {role}_tags ON tags TO {role} USING ({condition}) \
                 WITH CHECK ({condition});"
            )
        })
        .join(" ")
}

#[test]
fn an_operand_that_may_fail_is_spared_the_rows_an_earlier_one_rules_out() {
    agree(&each_under(&format!("id < 2 AND {MAY_FAIL}"), "id > 0"));
    agree(&each_under(&format!("id < 2 AND id >= 0 AND {MAY_FAIL}"), "id > 0 AND id < 9"));
}

#[test]
fn an_operand_that_may_fail_is_spared_the_rows_an_earlier_one_admits() {
    agree(&each_under(&format!("id > 1 OR {MAY_FAIL}"), "id > 0"));
}

/// The failing operand is written once for both roles, the one before it for
/// `alice` alone.
#[test]
fn a_shared_operand_that_may_fail_follows_the_operands_of_each_role() {
    agree(&each_under(&format!("id < 2 AND {MAY_FAIL}"), MAY_FAIL));
    agree(&each_under(
        &format!("id < 2 AND {MAY_FAIL} AND id > 0"),
        &format!("{MAY_FAIL} AND id > 0"),
    ));
    agree(&each_under(&format!("id > 1 OR {MAY_FAIL}"), &format!("id > 5 OR {MAY_FAIL}")));
}

#[test]
fn a_restrictive_operand_that_may_fail_is_spared_the_rows_an_earlier_one_rules_out() {
    agree(&format!(
        "CREATE POLICY every ON tags USING (id > -1) WITH CHECK (id > -1); {}",
        each_under(&format!("id < 2 AND {MAY_FAIL}"), "id > 0")
            .replace(" TO ", " AS RESTRICTIVE TO ")
    ));
}
