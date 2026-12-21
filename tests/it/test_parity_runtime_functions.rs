//! A replica registers the case fold and regex functions its owner options
//! name, so a schema reading `lower`, `upper` or `~` loads.

use pg2sqlite::{
    parity::{Probe, case_options, replay},
    prelude::{CaseFoldFunctions, CharacterFunctions, Pg2SqliteOptions, RegexFunctions},
};
use sql_traits::parity::{Answer, Case};

/// A table whose `CHECK` constraint reads `check`, seeded with one row.
fn checked_case(check: &str, data_type: &str) -> Case {
    Case::parse(
        "runtime_function_check",
        &format!(
            "CREATE ROLE reader NOLOGIN;
             CREATE TABLE accounts (id INTEGER PRIMARY KEY, email {data_type} NOT NULL CHECK ({check}));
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
fn character_seed_rows_retain_their_declared_width() {
    let case = checked_case("email = 'a@b.c'", "CHARACTER(8)");
    let owner = case_options(&case)
        .expect("the case declares a caller")
        .with_character_functions(CharacterFunctions::new("pg_character"));
    let probes = [Probe {
        caller: "alice",
        row: "accounts:1",
        statement: "SELECT id FROM accounts WHERE octet_length(email) = 8",
    }];
    let replay = replay(&case, &owner, &probes).expect("the character replica loads");
    assert_eq!(replay.refusal, None);
    assert_eq!(replay.answers[0].answer, Answer::Visible);
}

#[test]
fn schema_reading_lower_and_upper_loads_under_case_fold_functions() {
    let case = checked_case("email = lower(email) AND upper(email) = 'A@B.C'", "TEXT");
    let owner = case_options(&case)
        .expect("the case declares a caller")
        .with_case_fold_functions(CaseFoldFunctions::new("pg_lower", "pg_upper"));
    assert_eq!(seeded_row_answer(&case, &owner), Answer::Visible);
}

#[test]
fn schema_reading_a_regex_match_loads_under_regex_functions() {
    let case = checked_case("email ~ '^[a-z]+@'", "TEXT");
    let owner = case_options(&case)
        .expect("the case declares a caller")
        .with_regex_functions(RegexFunctions::new("pg_regex_match"));
    assert_eq!(seeded_row_answer(&case, &owner), Answer::Visible);
}
