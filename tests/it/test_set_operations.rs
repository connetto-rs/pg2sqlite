//! Tests for UNION / UNION ALL / INTERSECT / EXCEPT query translation.
//!
//! Set-operation queries are standard SQL and should pass through the
//! translator unchanged.  These tests verify that:
//! - Each set-operation keyword survives translation
//! - The translated SQL actually executes in SQLite (integration)

use diesel::{RunQueryDsl, connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

enum Expectation {
    Keyword(&'static str),
    Count(usize),
    Rows(&'static [i32]),
}

const SET_OPERATION_CASES: &[(&str, &str, &[&str], Expectation)] = &[
    (
        "intersection",
        "CREATE TABLE t1 (a INTEGER);
             CREATE TABLE t2 (a INTEGER);
             SELECT a FROM t1 INTERSECT SELECT a FROM t2;",
        &[],
        Expectation::Keyword("INTERSECT"),
    ),
    (
        "difference",
        "CREATE TABLE t1 (a INTEGER);
             CREATE TABLE t2 (a INTEGER);
             SELECT a FROM t1 EXCEPT SELECT a FROM t2;",
        &[],
        Expectation::Keyword("EXCEPT"),
    ),
    (
        "duplicate retention",
        "CREATE TABLE src1 (val INTEGER);
             CREATE TABLE src2 (val INTEGER);
             SELECT val FROM src1 UNION ALL SELECT val FROM src2;",
        &["INSERT INTO src1 VALUES (1), (2), (3)", "INSERT INTO src2 VALUES (2), (3), (4)"],
        Expectation::Count(6),
    ),
    (
        "duplicate elimination",
        "CREATE TABLE left_t (a INTEGER);
             CREATE TABLE right_t (a INTEGER);
             SELECT a FROM left_t UNION SELECT a FROM right_t;",
        &["INSERT INTO left_t VALUES (1), (2), (3)", "INSERT INTO right_t VALUES (2), (3), (4)"],
        Expectation::Rows(&[1, 2, 3, 4]),
    ),
];

#[test]
fn set_operations_preserve_duplicates_and_set_membership() {
    #[derive(QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = diesel::sql_types::Integer, column_name = val)]
        _value: i32,
    }

    #[derive(QueryableByName)]
    struct ValueRow {
        #[diesel(sql_type = diesel::sql_types::Integer, column_name = a)]
        value: i32,
    }

    for (name, source, seeds, expectation) in SET_OPERATION_CASES {
        let translated = BothCatalogs::default()
            .sql(source)
            .unwrap_or_else(|error| panic!("{name} {error}"))
            .translate(&Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{name} {error}"))
            .into_vec();
        let mut connection = SqliteConnection::establish(":memory:")
            .unwrap_or_else(|error| panic!("{name} {error}"));
        if let Expectation::Keyword(keyword) = expectation {
            let output = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
            assert!(output.contains(*keyword), "{name} {output}");
            for statement in &translated {
                connection
                    .batch_execute(&format!("{statement};"))
                    .unwrap_or_else(|error| panic!("{name} {error}"));
            }
            continue;
        }
        for statement in &translated {
            if !matches!(statement, sqlparser::ast::Statement::Query(_)) {
                connection
                    .batch_execute(&format!("{statement};"))
                    .unwrap_or_else(|error| panic!("{name} {error}"));
            }
        }
        for seed in *seeds {
            diesel::sql_query(*seed)
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
        }
        let query = translated
            .iter()
            .find(|statement| matches!(statement, sqlparser::ast::Statement::Query(_)))
            .unwrap_or_else(|| panic!("{name} missing query"))
            .to_string();
        match expectation {
            Expectation::Count(expected) => {
                let results = diesel::sql_query(&query)
                    .load::<CountRow>(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(results.len(), *expected, "{name}");
            }
            Expectation::Rows(expected) => {
                let mut results = diesel::sql_query(&query)
                    .load::<ValueRow>(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                results.sort_by_key(|row| row.value);
                assert_eq!(results.len(), expected.len(), "{name}");
                assert_eq!(
                    results.iter().map(|row| row.value).collect::<Vec<_>>(),
                    *expected,
                    "{name}"
                );
            }
            Expectation::Keyword(_) => unreachable!("{name}"),
        }
    }
}

diesel::table! {
    tags (tag) {
        tag -> Text,
    }
}

diesel::table! {
    labels (label) {
        label -> Text,
    }
}

/// An arm written as an untyped literal takes the type of the arms beside
/// it, as PostgreSQL's `select_common_type` settles a set operation's column,
/// so a cast of that column reads text whichever side the literal is on.
#[test]
fn an_untyped_literal_arm_takes_the_type_of_the_arms_beside_it() {
    for view in [
        "SELECT s.x::text AS label FROM (SELECT tag FROM tags UNION SELECT 'any') AS s (x)",
        "SELECT s.x::text AS label FROM (SELECT 'any' UNION SELECT tag FROM tags) AS s (x)",
        "WITH s (x) AS (SELECT tag FROM tags UNION ALL SELECT 'any') SELECT s.x::text AS label FROM s",
    ] {
        let script = BothCatalogs::default()
            .sql(&format!("CREATE TABLE tags (tag TEXT NOT NULL); CREATE VIEW labels AS {view};"))
            .expect("parse")
            .translate_to_sql(&Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{view}\nshould translate: {error}"));
        let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
        for statement in script.into_vec() {
            diesel::connection::SimpleConnection::batch_execute(&mut connection, &statement)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
        diesel::insert_into(tags::table)
            .values(tags::tag.eq("red"))
            .execute(&mut connection)
            .expect("seed tags");
        let found: Vec<String> = labels::table
            .select(labels::label)
            .order(labels::label)
            .load(&mut connection)
            .expect("read labels");
        assert_eq!(found, ["any", "red"], "{view}");
    }
}

/// [H5] SQLite has no multiset EXCEPT (EXCEPT ALL): its EXCEPT always
/// deduplicates. PostgreSQL accepts the ALL quantifier but SQLite refuses
/// it at parse time. A translation that succeeds but that SQLite then
/// refuses breaks the central guarantee that a successful translation is
/// always accepted by SQLite. The translator must refuse EXCEPT ALL.
#[test]
fn except_all_must_refuse_translation() {
    let result = BothCatalogs::default()
        .sql("SELECT 1 EXCEPT ALL SELECT 1")
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    match result {
        Ok(stmts) => {
            panic!(
                "EXCEPT ALL must not translate successfully; got {} statement(s): {}",
                stmts.len(),
                stmts.first().map_or_else(String::new, |s| s.to_string())
            )
        }
        Err(err) => {
            let msg = err.to_string().to_lowercase();
            assert!(
                msg.contains("except") || msg.contains("all"),
                "error must describe the unsupported operator; got: {err}"
            );
        }
    }
}
