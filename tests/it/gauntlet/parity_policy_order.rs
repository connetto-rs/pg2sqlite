//! Parity for the order the policies of a table are evaluated in, seen where
//! one of them may fail.

use super::{parity_policy_operand_order, parity_role_conditions};

const MAY_FAIL: &str = "label::json -> 'k' IS NOT NULL";

/// Admits every row, for restrictive policies to narrow.
const EVERY: &str = "CREATE POLICY every ON tags USING (id > -1);";

fn policy(kind: &str, name: &str, roles: &str, condition: &str) -> String {
    format!(
        "CREATE POLICY {name} ON tags AS {kind} TO {roles} USING ({condition}) \
         WITH CHECK ({condition});"
    )
}

/// Holds both sides to the same answers under a policy for everyone per name
/// and condition, each of `kind`.
fn agree(kind: &str, listed: &[(&str, &str)]) {
    let mut policies = String::new();
    if kind == "RESTRICTIVE" {
        policies.push_str(EVERY);
    }
    for (name, condition) in listed {
        policies.push_str(&policy(kind, name, "public", condition));
    }
    parity_policy_operand_order::agree(&policies, "(1)");
}

#[test]
fn permissive_policies_run_in_descending_name_order() {
    // PostgreSQL orders the names by their bytes.
    for (failing, admitting) in [("a", "b"), ("b", "a"), ("\"B\"", "a"), ("a", "\"B\"")] {
        agree("PERMISSIVE", &[(failing, MAY_FAIL), (admitting, "id > 1")]);
    }
    agree("PERMISSIVE", &[("b", MAY_FAIL), ("c", "id = 2"), ("a", "id > 2")]);
}

/// `abs` is not leakproof, so PostgreSQL leaves its condition in place.
#[test]
fn restrictive_policies_run_in_ascending_name_order() {
    for (failing, refusing) in [("a", "b"), ("b", "a"), ("\"B\"", "a"), ("a", "\"B\"")] {
        agree("RESTRICTIVE", &[(failing, MAY_FAIL), (refusing, "abs(id) < 2")]);
    }
}

/// Conditions binding the same roles, or alike for different ones, are
/// written together. The deciding condition holds a subquery, since SQLite
/// evaluates one holding none first wherever it is written.
#[test]
fn each_role_meets_its_policies_in_name_order() {
    for (kind, names, deciding, neutral) in [
        ("PERMISSIVE", ["c", "b", "a"], "id > (SELECT 1)", "id > 7"),
        ("RESTRICTIVE", ["a", "b", "c"], "abs(id) < (SELECT 2)", "abs(id) < 7"),
    ] {
        for listed in [
            [("alice", neutral), ("alice, bob", deciding), ("alice", MAY_FAIL)],
            [("alice", MAY_FAIL), ("bob", deciding), ("bob", MAY_FAIL)],
        ] {
            let mut policies = String::new();
            if kind == "RESTRICTIVE" {
                policies.push_str(EVERY);
            }
            for (name, (roles, condition)) in names.iter().zip(listed) {
                policies.push_str(&policy(kind, name, roles, condition));
            }
            parity_role_conditions::agree(&policies);
        }
    }
}

/// PostgreSQL holds the rows a statement reads to the restrictive policies
/// first, and the rows it writes to the permissive ones first.
#[test]
fn restrictive_policies_run_before_permissive_ones_on_rows_read() {
    for refusing in ["id < 2", "abs(id) < 2"] {
        parity_policy_operand_order::agree(
            &[
                policy("PERMISSIVE", "p", "public", MAY_FAIL),
                policy("RESTRICTIVE", "r", "public", refusing),
            ]
            .concat(),
            "(1)",
        );
        parity_policy_operand_order::agree(
            &[
                policy("PERMISSIVE", "p", "public", MAY_FAIL),
                policy("PERMISSIVE", "q", "public", "id < 0"),
                policy("RESTRICTIVE", "r", "public", refusing),
            ]
            .concat(),
            "(1)",
        );
    }
}

/// PostgreSQL moves a leakproof condition, as a comparison of integers is, to
/// the front.
#[test]
fn a_condition_that_cannot_fail_runs_first_on_rows_read() {
    let last = format!("{MAY_FAIL} AND id < 2");
    let first = format!("id < 2 AND {MAY_FAIL}");
    for (permissive, restrictive) in [
        ("id < 2", MAY_FAIL),
        (&*first, MAY_FAIL),
        (&*last, MAY_FAIL),
        (&*last, "id > -1"),
        ("id > -1", &*last),
    ] {
        parity_policy_operand_order::agree(
            &[
                policy("PERMISSIVE", "p", "public", permissive),
                policy("RESTRICTIVE", "r", "public", restrictive),
            ]
            .concat(),
            "(1)",
        );
    }
    agree("RESTRICTIVE", &[("a", MAY_FAIL), ("b", "id < 2")]);
    agree("PERMISSIVE", &[("p", &last)]);
}

#[test]
fn each_role_meets_restrictive_and_permissive_policies_in_order() {
    let guarded = format!("id < 2 AND {MAY_FAIL}");
    for listed in [
        // `alice` may fail in her permissive policy, `bob` in his
        // restrictive one.
        vec![
            ("PERMISSIVE", "alice", MAY_FAIL),
            ("RESTRICTIVE", "alice", "id < 2"),
            ("PERMISSIVE", "bob", "id < 2"),
            ("RESTRICTIVE", "bob", MAY_FAIL),
        ],
        // The policy they share stands alone for `bob`.
        vec![
            ("PERMISSIVE", "alice, bob", &*guarded),
            ("PERMISSIVE", "alice", "id = 2"),
            ("RESTRICTIVE", "bob", MAY_FAIL),
        ],
    ] {
        let policies: String = listed
            .iter()
            .enumerate()
            .map(|(place, (kind, roles, condition))| {
                policy(kind, &format!("p{place}"), roles, condition)
            })
            .collect();
        parity_role_conditions::agree(&policies);
    }
}

/// PostgreSQL holds the rows a locking read answers to the `UPDATE` policies
/// first, and to the `SELECT` ones after them.
#[test]
fn update_policies_run_before_select_ones_on_a_locking_read() {
    let failing_first = format!("{MAY_FAIL} AND id < 2");
    for (shown, changed) in [
        (MAY_FAIL, "id < 2"),
        (MAY_FAIL, "abs(id) < 2"),
        ("id < 2", MAY_FAIL),
        ("abs(id) < 2", MAY_FAIL),
        (&*failing_first, MAY_FAIL),
    ] {
        for roles in ["alice", "alice, bob"] {
            parity_role_conditions::agree_on_reads(&format!(
                "CREATE POLICY shown ON tags FOR SELECT TO {roles} USING ({shown});
                 CREATE POLICY changed ON tags FOR UPDATE TO {roles} USING ({changed});"
            ));
        }
    }
}
