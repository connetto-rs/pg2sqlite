//! A replica registers the case fold functions its owner options name, so a
//! schema reading `lower` or `upper` loads.

use pg2sqlite::{
    parity::{Probe, case_options},
    prelude::{CaseFoldFunctions, Pg2SqliteOptions},
};
use sql_traits::parity::{Answer, Case};

use crate::helpers::parity::replay;

/// A table whose `CHECK` constraint reads `check`, seeded with one row.
fn checked_case(check: &str) -> Case {
    Case::parse(
        "runtime_function_check",
        &format!(
            "CREATE ROLE reader NOLOGIN;
             CREATE TABLE accounts (id INTEGER PRIMARY KEY, email TEXT NOT NULL CHECK ({check}));
             GRANT SELECT ON accounts TO reader;"
        ),
        "INSERT INTO accounts (id, email) VALUES (1, 'a@b.c');",
        r#"
        [[tables]]
        name = "accounts"
        key = ["id"]
        columns = ["id", "email"]

        [[callers]]
        name = "alice"
        role = "reader"
        settings = { "app.user_id" = "alice", "app.subjects" = "" }
        "#,
    )
    .expect("the case parses")
}

/// What the caller's read answers for the seeded row under `owner`.
fn seeded_row_answer(case: &Case, owner: &Pg2SqliteOptions) -> Answer {
    let statement = r#"SELECT "id" FROM "accounts""#;
    let mut replay =
        replay(case, owner, &[Probe { caller: "alice", row: "accounts:1", statement }])
            .expect("the replica loads its schema");
    assert_eq!(replay.refusal, None);
    replay.answers.swap_remove(0).answer
}

#[test]
fn parity_replay_installs_runtime_functions_for_schema_checks() {
    let case = checked_case("email = lower(email) AND upper(email) = 'A@B.C'");
    let owner = case_options(&case)
        .expect("the case declares a caller")
        .with_case_fold_functions(CaseFoldFunctions::new("pg_lower", "pg_upper"));
    assert_eq!(seeded_row_answer(&case, &owner), Answer::Visible);
}
