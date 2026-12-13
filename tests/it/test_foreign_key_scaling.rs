//! Translation time of a schema whose foreign keys reference tables a policy
//! hides rows of grows about linearly with the number of keys.

use std::{
    fmt::Write,
    time::{Duration, Instant},
};

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::Deployment;

/// A schema of `children` tables with two keys each into a parent hiding rows
/// from `app`, five children per parent.
fn schema(children: usize) -> String {
    let mut sql = String::from(
        "CREATE ROLE app;\nCREATE ROLE authenticator LOGIN;\nGRANT app TO authenticator;\n",
    );
    for index in 0..children {
        let parent = index / 5;
        if index % 5 == 0 {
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

fn translation_time(children: usize) -> Duration {
    let sql = schema(children);
    let options = Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("authenticator", ["app"], []).unwrap())
        .with_rls_audit_table_name("rls_audit")
        .with_acting_role("app");
    let translator = Pg2Sqlite::default().sql(&sql).unwrap();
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
