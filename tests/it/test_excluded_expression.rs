//! Conflict updates resolve the incoming row throughout their expressions.

use crate::helpers::run_translated::run_translated_default;

#[test]
fn excluded_expression_existing_row() {
    assert_eq!(
        run_translated_default(
            "CREATE TABLE t (k INTEGER PRIMARY KEY, n INTEGER); INSERT INTO t VALUES (1, 15); INSERT INTO t VALUES (1, 10) ON CONFLICT (k) DO UPDATE SET n = t.n + excluded.n; SELECT n FROM t;"
        ),
        vec![Some("25".to_owned())]
    );
}
