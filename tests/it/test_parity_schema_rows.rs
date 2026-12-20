//! A replica loads the rows its schema inserts as PostgreSQL's table owner
//! does, past the guards of a table the acting role only reads.

use pg2sqlite::{
    parity::{Probe, case_options, replay},
    prelude::Pg2SqliteOptions,
};
use sql_traits::parity::{Answer, Case};

/// A schema inserting a row into a table its only caller may only read.
fn read_only_case() -> Case {
    Case::parse(
        "schema_row_read_only",
        "CREATE ROLE app_reader NOLOGIN;
         CREATE TABLE namespaces (id INTEGER PRIMARY KEY, reserved BOOLEAN NOT NULL DEFAULT false);
         GRANT SELECT ON namespaces TO app_reader;
         INSERT INTO namespaces (id, reserved) VALUES (1, true);",
        "",
        r#"
        [[tables]]
        name = "namespaces"
        key = ["id"]
        columns = ["id"]

        [[callers]]
        name = "alice"
        role = "app_reader"
        settings = { "app.user_id" = "alice", "app.subjects" = "" }
        "#,
    )
    .expect("the case parses")
}

/// What the caller's read answers for the schema's row under `owner`.
fn schema_row_answer(case: &Case, owner: &Pg2SqliteOptions) -> Answer {
    let statement = r#"SELECT "id" FROM "namespaces""#;
    let mut replay =
        replay(case, owner, &[Probe { caller: "alice", row: "namespaces:1", statement }])
            .expect("the replica loads its schema");
    assert_eq!(replay.refusal, None);
    replay.answers.swap_remove(0).answer
}

#[test]
fn schema_row_in_a_table_the_acting_role_only_reads_is_visible() {
    let case = read_only_case();
    let owner = case_options(&case).expect("the case declares a caller");
    assert_eq!(schema_row_answer(&case, &owner), Answer::Visible);
}

#[test]
fn schema_row_loads_when_one_function_marks_exemption_and_delivery() {
    let case = read_only_case();
    let owner = case_options(&case)
        .expect("the case declares a caller")
        .with_delivery_function("connetto_write_exempt");
    assert_eq!(schema_row_answer(&case, &owner), Answer::Visible);
}
