//! Columns whose names differ only in case, which SQLite reads as one name,
//! stay apart in the emitted conditions.

use diesel::prelude::*;

use crate::helpers::{apply_rls_sql, translate_rls_sql};

diesel::table! {
    #[sql_name = "menus"]
    menus (key) {
        #[sql_name = "KEY"]
        key -> Text,
    }
}

const TABLES: &str = r#"
    CREATE TABLE grants (key TEXT PRIMARY KEY, label VARCHAR);
    CREATE TABLE menus ("KEY" TEXT PRIMARY KEY);
    INSERT INTO grants VALUES ('a', 'a');
"#;

const MENUS: &str = "INSERT INTO menus VALUES ('a'), ('b');";

/// The menus the view shows under the policy `condition`.
fn shown(condition: &str) -> Vec<String> {
    let sql = format!(
        "{TABLES} ALTER TABLE menus ENABLE ROW LEVEL SECURITY;
         CREATE POLICY p ON menus FOR SELECT USING ({condition});
         CREATE POLICY seed ON menus FOR INSERT WITH CHECK (true); {MENUS}"
    );
    let mut connection = apply_rls_sql(&sql).expect("apply");
    menus::table.select(menus::key).order(menus::key).load(&mut connection).expect("read")
}

/// PostgreSQL 18 shows the row `a` alone under each.
#[test]
fn a_policy_tells_its_row_from_a_column_of_another_case() {
    for condition in [
        r#"EXISTS (SELECT 1 FROM grants g WHERE g.key = menus."KEY")"#,
        r#"EXISTS (SELECT 1 FROM grants g WHERE key = "KEY")"#,
        r#"EXISTS (SELECT 1 FROM grants g WHERE g.label::text = menus."KEY")"#,
        r#"EXISTS (SELECT 1 FROM (SELECT label AS key FROM grants) g WHERE g.key = menus."KEY")"#,
        r#"EXISTS (SELECT 1 FROM grants g WHERE EXISTS (SELECT 1 WHERE g.key = menus."KEY"))"#,
    ] {
        assert_eq!(shown(condition), ["a"], "{condition}");
    }
}

/// The name in lower case is the policy's row and the capital one is inside.
#[test]
fn a_policy_tells_a_lower_case_row_column_from_a_capital_one() {
    let sql = format!(
        r#"{TABLES} {MENUS} ALTER TABLE grants ENABLE ROW LEVEL SECURITY;
        CREATE POLICY p ON grants FOR SELECT
            USING (EXISTS (SELECT 1 FROM menus m WHERE m."KEY" = grants.key));
        CREATE POLICY seed ON grants FOR INSERT WITH CHECK (true);
        INSERT INTO grants VALUES ('c', 'c');"#
    );
    diesel::table! { grants (key) { key -> Text, } }
    let mut connection = apply_rls_sql(&sql).expect("apply");
    let read: Vec<String> = grants::table.select(grants::key).load(&mut connection).expect("read");
    assert_eq!(read, ["a"]);
}

#[test]
fn a_check_tells_the_new_row_from_a_column_of_another_case() {
    let sql = format!(
        r#"{TABLES} ALTER TABLE menus ENABLE ROW LEVEL SECURITY;
        CREATE POLICY r ON menus FOR SELECT USING (true);
        CREATE POLICY w ON menus FOR INSERT
            WITH CHECK (EXISTS (SELECT 1 FROM grants g WHERE g.label = menus."KEY" OR g.key = "KEY"));
        INSERT INTO grants VALUES ('c', 'c');"#
    );
    let mut connection = apply_rls_sql(&sql).expect("apply");
    let mut insert = |key: &str| {
        diesel::insert_into(menus::table).values(menus::key.eq(key)).execute(&mut connection)
    };
    insert("c").expect("c is granted");
    let refused = insert("d").expect_err("d is not granted");
    assert!(refused.to_string().contains("row-level security policy"), "{refused}");
}

#[test]
fn a_view_tells_an_outer_column_from_one_of_another_case() {
    diesel::table! { seen (key) { #[sql_name = "KEY"] key -> Text, } }
    for condition in [r#"g.key = "KEY""#, r#"g.label::text = menus."KEY"::text"#] {
        let sql = format!(
            r#"{TABLES} {MENUS} CREATE VIEW seen AS SELECT "KEY" FROM menus
               WHERE EXISTS (SELECT 1 FROM grants g WHERE {condition});"#
        );
        let mut connection = apply_rls_sql(&sql).expect("apply");
        let read: Vec<String> = seen::table.select(seen::key).load(&mut connection).expect("read");
        assert_eq!(read, ["a"], "{condition}");
    }
}

/// SQLite refuses a bare name two joined relations hold as ambiguous.
#[test]
fn a_policy_tells_joined_columns_of_another_case_apart() {
    let sql = format!(
        r#"{TABLES} {MENUS} CREATE TABLE notes (id TEXT PRIMARY KEY);
        ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY p ON notes FOR SELECT USING
            (EXISTS (SELECT 1 FROM grants g, menus m WHERE g.key = m."KEY" AND m."KEY" = id));
        CREATE POLICY seed ON notes FOR INSERT WITH CHECK (true);
        INSERT INTO notes VALUES ('a'), ('b');"#
    );
    diesel::table! { notes (id) { id -> Text, } }
    let mut connection = apply_rls_sql(&sql).expect("apply");
    let read: Vec<String> = notes::table.select(notes::id).load(&mut connection).expect("read");
    assert_eq!(read, ["a"]);
}

/// A name no column hides stays bare.
#[test]
fn a_name_no_other_case_hides_stays_bare() {
    let sql = format!(
        r#"{TABLES} CREATE TABLE owners (id TEXT PRIMARY KEY);
        ALTER TABLE menus ENABLE ROW LEVEL SECURITY;
        CREATE POLICY p ON menus FOR SELECT
            USING (EXISTS (SELECT 1 FROM owners o WHERE o.id = menus."KEY"));"#
    );
    let output = translate_rls_sql(&sql).expect("translate");
    assert!(output.contains(r#"WHERE id = "KEY""#), "{output}");
}

/// The subquery's alias takes the row's table name, so no qualifier reaches
/// the row.
#[test]
fn a_hidden_column_behind_a_taken_name_is_refused() {
    let sql = format!(
        r#"{TABLES} CREATE VIEW seen AS SELECT "KEY" FROM menus
           WHERE EXISTS (SELECT 1 FROM grants menus WHERE key = "KEY");"#
    );
    let refused = translate_rls_sql(&sql).expect_err("refused").to_string();
    assert!(refused.contains("differs only in case"), "{refused}");
}
