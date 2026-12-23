//! Replayed `TEMP` objects keep the column names and keys the batch gave them.

use diesel::prelude::*;

use super::{create_and_reopen, script};

diesel::table! {
    #[sql_name = "scratch"]
    values_scratch (n) { n -> Integer, body -> Text, }
}

#[test]
fn derived_values_ctas_uses_the_declared_column_names() {
    let script = script(
        "CREATE TEMP TABLE scratch AS SELECT column1 AS n, column2 AS body FROM (VALUES (1, 'a'), (2, 'b'));",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let rows = values_scratch::table
        .order(values_scratch::n)
        .load::<(i32, String)>(&mut reopened)
        .expect("the replayed values rows");
    assert_eq!(rows, [(1, "a".to_owned()), (2, "b".to_owned())]);
}
