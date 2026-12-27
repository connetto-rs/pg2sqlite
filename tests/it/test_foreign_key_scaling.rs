//! Translation time of a schema whose foreign keys reference tables a policy
//! hides rows of grows about linearly with the number of keys.

use std::{
    fmt::Write,
    time::{Duration, Instant},
};

use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_traits::structs::Deployment;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

/// Each child declares two keys into a parent hiding rows from `app`.
fn schema(children: usize, children_per_parent: usize) -> String {
    let mut sql = String::from(
        "CREATE ROLE app;\nCREATE ROLE authenticator LOGIN;\nGRANT app TO authenticator;\n",
    );
    for index in 0..children {
        let parent = index / children_per_parent;
        if index % children_per_parent == 0 {
            write!(
                sql,
                "CREATE TABLE parent_{parent} (id INTEGER PRIMARY KEY, owner TEXT NOT NULL);\n\
                 ALTER TABLE parent_{parent} ENABLE ROW LEVEL SECURITY;\n\
                 CREATE POLICY parent_{parent}_read ON parent_{parent} FOR SELECT TO app \
                 USING (owner = current_user);\n\
                 GRANT SELECT ON parent_{parent} TO app;\n"
            )
            .unwrap();
        }
        write!(
            sql,
            "CREATE TABLE child_{index} (id INTEGER PRIMARY KEY, \
             parent_id INTEGER NOT NULL REFERENCES parent_{parent} (id) ON DELETE CASCADE, \
             other_id INTEGER REFERENCES parent_{parent} (id) ON DELETE SET NULL);\n\
             REVOKE ALL ON child_{index} FROM PUBLIC;\n\
             GRANT SELECT, INSERT, UPDATE, DELETE ON child_{index} TO app;\n"
        )
        .unwrap();
    }
    sql
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("authenticator", ["app"], []).unwrap())
        .with_rls_audit_table_name("rls_audit")
        .acting_as("app")
}

#[test]
fn a_hub_emits_one_merged_trigger_per_event() {
    let children = 35;
    let sql = schema(children, children);
    let script = BothCatalogs::default().sql(&sql).unwrap().translate_to_sql(&options()).unwrap();
    for event in ["update", "delete"] {
        let prefix = format!("CREATE TRIGGER parent_0_pg2sqlite_after_{event} ");
        let mut triggers = script.iter().filter(|statement| statement.starts_with(&prefix));
        let trigger = triggers.next().expect("merged parent trigger");
        assert!(triggers.next().is_none(), "repeated {event} trigger");
        for index in 0..children {
            assert!(trigger.contains(&format!("child_{index} ")), "missing child {index}");
        }
    }
}

#[test]
fn a_savepoint_separates_parent_trigger_rebuilds() {
    let source =
        schema(2, 2).replace("CREATE TABLE child_1", "SAVEPOINT boundary; CREATE TABLE child_1");
    let sql = format!("BEGIN; {source}RELEASE SAVEPOINT boundary; COMMIT;");
    let script = BothCatalogs::default().sql(&sql).unwrap().translate_to_sql(&options()).unwrap();
    let statements = script.into_vec();
    let boundary =
        statements.iter().position(|statement| statement.starts_with("SAVEPOINT")).unwrap();
    let (before, after) = statements.split_at(boundary);
    let prefix = "CREATE TRIGGER parent_0_pg2sqlite_after_delete ";
    let first = before.iter().find(|statement| statement.starts_with(prefix)).unwrap();
    assert!(first.contains("child_0 ") && !first.contains("child_1 "));
    let second = after.iter().find(|statement| statement.starts_with(prefix)).unwrap();
    assert!(second.contains("child_0 ") && second.contains("child_1 "));
}

fn translation_time(children: usize) -> Duration {
    let sql = schema(children, 5);
    let options = options();
    let translator = BothCatalogs::default().sql(&sql).unwrap();
    let start = Instant::now();
    translator.translate(&options).unwrap();
    start.elapsed()
}

#[test]
fn translation_time_grows_about_linearly_with_foreign_keys() {
    let small = (0..3).map(|_| translation_time(25)).min().unwrap();
    let large = (0..3).map(|_| translation_time(100)).min().unwrap();
    let ratio = large.as_secs_f64() / small.as_secs_f64();
    eprintln!("25 children {small:?}, 100 children {large:?}, ratio {ratio:.1}");
    assert!(ratio < 12.0, "four times the keys took {ratio:.1} times as long");
}
