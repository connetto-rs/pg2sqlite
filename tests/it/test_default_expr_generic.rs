//! Tests for generic fallback translation of DEFAULT expressions.

use pg2sqlite::prelude::Pg2SqliteOptions;
use translate_helpers::translate_default as translate;

use crate::{helpers, helpers::translate as translate_helpers};

#[test]
fn test_default_case_when() {
    let sql =
        "CREATE TABLE t (id INT PRIMARY KEY, status INT DEFAULT CASE WHEN true THEN 1 ELSE 0 END);";
    let output = translate(sql);
    assert!(output.contains("DEFAULT"), "Expected DEFAULT in output: {output}");
    helpers::execute_all(sql, &Pg2SqliteOptions::default());
}
