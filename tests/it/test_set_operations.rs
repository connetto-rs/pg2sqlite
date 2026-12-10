//! Tests for UNION / UNION ALL / INTERSECT / EXCEPT query translation.
//!
//! Set-operation queries are standard SQL and should pass through the
//! translator unchanged.  These tests verify that:
//! - Each set-operation keyword survives translation
//! - The translated SQL actually executes in SQLite (integration)

use diesel::{RunQueryDsl, connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

/// UNION (with implicit deduplication) must survive translation.
#[test]
fn test_union_query_translation() {
    let sql = "
        CREATE TABLE t1 (a INTEGER, b TEXT);
        CREATE TABLE t2 (a INTEGER, b TEXT);
        SELECT a, b FROM t1 UNION SELECT a, b FROM t2;
    ";
    let options = Pg2SqliteOptions::default();
    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let output = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");

    assert!(output.contains("UNION"), "Output should contain UNION keyword, got:\n{output}");
    {
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        for stmt in &translated {
            conn.batch_execute(&format!("{stmt};")).unwrap();
        }
    }
}

/// UNION ALL (no deduplication) must survive translation.
#[test]
fn test_union_all_translation() {
    let sql = "
        CREATE TABLE t1 (a INTEGER);
        CREATE TABLE t2 (a INTEGER);
        SELECT a FROM t1 UNION ALL SELECT a FROM t2;
    ";
    let options = Pg2SqliteOptions::default();
    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let output = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");

    assert!(
        output.contains("UNION ALL"),
        "Output should contain UNION ALL keyword, got:\n{output}"
    );
    {
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        for stmt in &translated {
            conn.batch_execute(&format!("{stmt};")).unwrap();
        }
    }
}

/// INTERSECT must survive translation.
#[test]
fn test_intersect_translation() {
    let sql = "
        CREATE TABLE t1 (a INTEGER);
        CREATE TABLE t2 (a INTEGER);
        SELECT a FROM t1 INTERSECT SELECT a FROM t2;
    ";
    let options = Pg2SqliteOptions::default();
    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let output = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");

    assert!(
        output.contains("INTERSECT"),
        "Output should contain INTERSECT keyword, got:\n{output}"
    );
    {
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        for stmt in &translated {
            conn.batch_execute(&format!("{stmt};")).unwrap();
        }
    }
}

/// EXCEPT must survive translation.
#[test]
fn test_except_translation() {
    let sql = "
        CREATE TABLE t1 (a INTEGER);
        CREATE TABLE t2 (a INTEGER);
        SELECT a FROM t1 EXCEPT SELECT a FROM t2;
    ";
    let options = Pg2SqliteOptions::default();
    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let output = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");

    assert!(output.contains("EXCEPT"), "Output should contain EXCEPT keyword, got:\n{output}");
    {
        let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        for stmt in &translated {
            conn.batch_execute(&format!("{stmt};")).unwrap();
        }
    }
}

/// UNION ALL translated SQL executes correctly in an in-memory SQLite DB
/// and preserves duplicate rows.
#[test]
fn test_union_all_executes_in_sqlite() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE src1 (val INTEGER);
        CREATE TABLE src2 (val INTEGER);
        SELECT val FROM src1 UNION ALL SELECT val FROM src2;
    ";
    let (translated, union_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    let mut conn = helpers::apply_ddl(&translated);

    // Populate the tables
    diesel::sql_query("INSERT INTO src1 VALUES (1), (2), (3)").execute(&mut conn)?;
    diesel::sql_query("INSERT INTO src2 VALUES (2), (3), (4)").execute(&mut conn)?;

    #[derive(QueryableByName, Debug)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        #[allow(dead_code)]
        val: i32,
    }

    let results = diesel::sql_query(&union_stmt).load::<Row>(&mut conn)?;
    // UNION ALL keeps all rows including duplicates: 1, 2, 3, 2, 3, 4 → 6 rows
    assert_eq!(
        results.len(),
        6,
        "UNION ALL should keep duplicate rows (expected 6), got {}",
        results.len()
    );
    Ok(())
}

/// UNION (deduplicating) translated SQL returns the correct distinct rows.
#[test]
fn test_union_deduplicates_in_sqlite() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE left_t (a INTEGER);
        CREATE TABLE right_t (a INTEGER);
        SELECT a FROM left_t UNION SELECT a FROM right_t;
    ";
    let (translated, union_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    let mut conn = helpers::apply_ddl(&translated);

    diesel::sql_query("INSERT INTO left_t VALUES (1), (2), (3)").execute(&mut conn)?;
    diesel::sql_query("INSERT INTO right_t VALUES (2), (3), (4)").execute(&mut conn)?;

    #[derive(QueryableByName, Debug)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        a: i32,
    }

    let mut results = diesel::sql_query(&union_stmt).load::<Row>(&mut conn)?;
    results.sort_by_key(|r| r.a);
    // UNION deduplicates: {1, 2, 3, 4} → 4 distinct rows
    assert_eq!(
        results.len(),
        4,
        "UNION should deduplicate (expected 4 rows), got {}",
        results.len()
    );
    assert_eq!(results.iter().map(|r| r.a).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    Ok(())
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
        let script = Pg2Sqlite::default()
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
    let result = Pg2Sqlite::default()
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

/// [H5] SQLite has no multiset INTERSECT (INTERSECT ALL): its INTERSECT
/// always deduplicates. Same central-guarantee violation as EXCEPT ALL.
/// The translator must refuse INTERSECT ALL.
#[test]
fn intersect_all_must_refuse_translation() {
    let result = Pg2Sqlite::default()
        .sql("SELECT 1 INTERSECT ALL SELECT 1")
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    match result {
        Ok(stmts) => {
            panic!(
                "INTERSECT ALL must not translate successfully; got {} statement(s): {}",
                stmts.len(),
                stmts.first().map_or_else(String::new, |s| s.to_string())
            )
        }
        Err(err) => {
            let msg = err.to_string().to_lowercase();
            assert!(
                msg.contains("intersect") || msg.contains("all"),
                "error must describe the unsupported operator; got: {err}"
            );
        }
    }
}
