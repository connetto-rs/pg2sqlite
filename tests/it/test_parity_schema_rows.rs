//! A replica loads the rows its schema inserts as PostgreSQL's table owner
//! does, past the guards of a table the acting role only reads.

use pg2sqlite::parity::{Probe, case_options, replay};
use sql_traits::parity::{Answer, Case};

#[test]
fn schema_row_in_a_table_the_acting_role_only_reads_is_visible() {
    let case = Case::parse(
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
    .expect("the case parses");
    let statement = r#"SELECT "id" FROM "namespaces""#;
    let replay = replay(
        &case,
        &case_options(&case).expect("the case declares a caller"),
        &[Probe { caller: "alice", row: "namespaces:1", statement }],
    )
    .expect("the replica loads its schema");
    assert_eq!(replay.refusal, None);
    assert_eq!(replay.answers[0].answer, Answer::Visible);
}
