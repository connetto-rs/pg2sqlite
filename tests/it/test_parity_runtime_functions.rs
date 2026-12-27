//! A replica registers the case fold and regex functions its owner options
//! name, so a schema reading `lower`, `upper` or `~` loads.

use pg2sqlite::{
    parity::{Probe, case_options},
    prelude::{CaseFoldFunctions, Pg2SqliteOptions, RegexFunctions},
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
    for (check, configure) in [
        (
            "email = lower(email) AND upper(email) = 'A@B.C'",
            (|options: Pg2SqliteOptions| {
                options.with_case_fold_functions(CaseFoldFunctions::new("pg_lower", "pg_upper"))
            }) as fn(Pg2SqliteOptions) -> Pg2SqliteOptions,
        ),
        (
            "email ~ '^[a-z]+@'",
            (|options: Pg2SqliteOptions| {
                options.with_regex_functions(RegexFunctions::new("pg_regex_match"))
            }) as fn(Pg2SqliteOptions) -> Pg2SqliteOptions,
        ),
    ] {
        let case = checked_case(check);
        let owner = configure(case_options(&case).expect("the case declares a caller"));
        assert_eq!(seeded_row_answer(&case, &owner), Answer::Visible, "{check}");
    }
}
