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
