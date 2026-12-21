//! A view declared `WITH (security_barrier)` evaluates its own conditions on
//! every row before any condition its caller writes, so a caller function that
//! errors on a value never sees a row the view hides. Row 2 holds the value on
//! which `abs` overflows, and only `shown` decides it stays hidden. The
//! expected rows are PostgreSQL 18's.

use crate::helpers::run_translated::run_translated_default;

const SCHEMA: &str = "CREATE TABLE items (id INT PRIMARY KEY, secret BIGINT NOT NULL);
    CREATE TABLE shown (item INT PRIMARY KEY);
    INSERT INTO items VALUES (1, 0), (2, -9223372036854775808);
    INSERT INTO shown VALUES (1);";

fn run(statements: &str) -> Vec<Option<String>> {
    run_translated_default(&format!("{SCHEMA}\n{statements}"))
}

#[test]
fn a_caller_condition_never_reads_a_row_the_view_condition_hides() {
    for option in [
        "security_barrier",
        "security_barrier = true",
        "check_option = cascaded, security_barrier = on",
    ] {
        assert_eq!(
            run(&format!(
                "CREATE VIEW fenced WITH ({option}) AS
                     SELECT id, secret FROM items WHERE EXISTS (SELECT 1 FROM shown WHERE item = id);
                 SELECT id FROM fenced WHERE abs(secret) >= 0;"
            )),
            [Some("1".to_owned())],
            "{option}"
        );
    }
}
