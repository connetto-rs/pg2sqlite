//! Replayed `TEMP` objects keep the column names and keys the batch gave them.

use diesel::{connection::SimpleConnection, prelude::*};

use super::{create_and_reopen, script};

diesel::table! {
    #[sql_name = "scratch"]
    values_scratch (n) { n -> Integer, body -> Text, }
}

diesel::table! {
    #[sql_name = "v"]
    values_view (column1) { column1 -> Integer, column2 -> Text, }
}

diesel::table! {
    #[sql_name = "scratch"]
    set_returning_scratch (key) {
        key -> Text,
        value -> Text,
    }
}

diesel::table! {
    #[sql_name = "t"]
    fk_child (id) { id -> Integer, fid -> Integer, }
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

#[test]
fn values_cte_keeps_the_positional_column_names() {
    let script =
        script("CREATE TEMP VIEW v AS WITH w AS (VALUES (7, 'k')) SELECT column1, column2 FROM w;");
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let row =
        values_view::table.first::<(i32, String)>(&mut reopened).expect("the replayed values cte");
    assert_eq!(row, (7, "k".to_owned()));
}

#[test]
fn set_returning_ctas_keeps_the_mapped_output_columns() {
    let script =
        script(r#"CREATE TEMP TABLE scratch AS SELECT * FROM json_each('{"a":"aye","b":"bee"}');"#);
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let rows = set_returning_scratch::table
        .order(set_returning_scratch::key)
        .load::<(String, String)>(&mut reopened)
        .expect("the replayed set-returning columns");
    assert_eq!(
        rows,
        [("a".to_owned(), r#""aye""#.to_owned()), ("b".to_owned(), r#""bee""#.to_owned())]
    );
}

#[test]
fn temporary_foreign_key_is_enforced_after_reconnect() {
    let script = script(
        "CREATE TEMP TABLE refd(id INT PRIMARY KEY, x TEXT NOT NULL);
         INSERT INTO refd VALUES(1, 'r');
         CREATE TEMP TABLE t(id INT PRIMARY KEY, fid INT NOT NULL REFERENCES refd(id));",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    reopened.batch_execute("PRAGMA foreign_keys = ON").expect("enforce the foreign key");
    diesel::insert_into(fk_child::table)
        .values((fk_child::id.eq(1), fk_child::fid.eq(1)))
        .execute(&mut reopened)
        .expect("valid reference");
    let orphaned = diesel::insert_into(fk_child::table)
        .values((fk_child::id.eq(2), fk_child::fid.eq(99)))
        .execute(&mut reopened);
    assert!(matches!(
        orphaned,
        Err(diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::ForeignKeyViolation,
            _
        ))
    ));
    let rows = fk_child::table
        .order(fk_child::id)
        .load::<(i32, i32)>(&mut reopened)
        .expect("retained references");
    assert_eq!(rows, [(1, 1)]);
}
