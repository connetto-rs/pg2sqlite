//! Connection replay preserves temporary state without repeating file
//! initialization.

use diesel::{connection::SimpleConnection, prelude::*};

use crate::helpers::replay::{create_and_reopen, open, run, script};

mod schema {
    diesel::table! {
        scratch (id) { id -> Integer, }
    }
    diesel::table! {
        orders (id) { id -> Integer, amount -> Integer, }
    }
    diesel::table! {
        t (id) { id -> Integer, }
    }
    diesel::table! {
        #[sql_name = "v"]
        lineage (x) { x -> Text, }
    }
    diesel::table! {
        #[sql_name = "a"]
        ctas_source (id) { id -> Integer, }
    }
}

#[test]
fn native_temp_table_and_seed_replay_on_reopen() {
    let script = script(
        "CREATE TABLE orders(id INT PRIMARY KEY, amount INT NOT NULL);
         CREATE TEMP TABLE scratch(id INT PRIMARY KEY);
         INSERT INTO scratch VALUES(1), (2);
         WITH seed AS (SELECT 3 AS id) INSERT INTO scratch SELECT id FROM seed;
         INSERT INTO orders VALUES(1, 10);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let scratch = schema::scratch::table
        .select(schema::scratch::id)
        .order(schema::scratch::id)
        .load::<i32>(&mut reopened)
        .expect("temporary rows");
    let orders = schema::orders::table.load::<(i32, i32)>(&mut reopened).expect("file rows");
    assert_eq!(scratch, [1, 2, 3]);
    assert_eq!(orders, [(1, 10)]);
}

#[test]
fn connection_replay_excludes_rolled_back_rows() {
    let script = script(
        "CREATE TEMP TABLE t(id INT PRIMARY KEY);
         BEGIN;
         INSERT INTO t VALUES(1), (2);
         COMMIT;
         BEGIN;
         INSERT INTO t VALUES(3);
         ROLLBACK;
         INSERT INTO t VALUES(4);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let rows = schema::t::table
        .select(schema::t::id)
        .order(schema::t::id)
        .load::<i32>(&mut reopened)
        .expect("replayed rows");
    assert_eq!(rows, [1, 2, 4]);
}

#[test]
fn replay_commits_a_group_before_a_later_statement_fails() {
    let script = script(
        "CREATE TEMP TABLE t(id INT PRIMARY KEY);
         BEGIN;
         INSERT INTO t VALUES(1);
         COMMIT;
         INSERT INTO t VALUES(1);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = open(&files);
    let error = script
        .connect()
        .expect("connection program")
        .find_map(|statement| reopened.batch_execute(statement).err())
        .expect("the duplicate insert fails");
    assert!(error.to_string().contains("UNIQUE constraint failed"), "{error}");
    let rollback = reopened.batch_execute("ROLLBACK");
    let rows = schema::t::table
        .select(schema::t::id)
        .load::<i32>(&mut reopened)
        .expect("the committed row");
    assert_eq!(rows, [1]);
    assert!(rollback.is_err(), "the committed transaction is already closed");
}

/// Asserts the view `v` that `definition` creates over `a` reads `x` on the
/// connection creating the file and on a later one running the connection
/// program.
fn assert_replayed_view(definition: &str) {
    let script = script(&format!(
        "CREATE TABLE a(id INT PRIMARY KEY, x TEXT NOT NULL);
         INSERT INTO a VALUES(1, 'lineage');
         {definition};"
    ));
    let files = tempfile::TempDir::new().expect("files");
    {
        let mut creating = open(&files);
        run(&mut creating, script.iter());
        let row = schema::lineage::table
            .select(schema::lineage::x)
            .first::<String>(&mut creating)
            .expect("the initialized output name");
        assert_eq!(row, "lineage");
    }
    let mut reopened = open(&files);
    run(&mut reopened, script.connect().expect("connection program"));
    let row = schema::lineage::table
        .select(schema::lineage::x)
        .first::<String>(&mut reopened)
        .expect("the replayed output name");
    assert_eq!(row, "lineage");
}

#[test]
fn a_temporary_view_over_a_temporary_view_replays() {
    assert_replayed_view(
        "CREATE TEMP VIEW base AS SELECT x AS x FROM a;
         CREATE TEMP VIEW v AS SELECT x FROM base",
    );
}

#[test]
fn a_temporary_view_over_a_persistent_view_replays() {
    assert_replayed_view(
        "CREATE VIEW base AS SELECT x AS x FROM a;
         CREATE TEMP VIEW v AS SELECT x FROM base",
    );
}

/// Asserts the view `scratch` that `create` begins keeps reading the outer
/// `a.id` through a subquery over `b` after `b` gains a column `id`, on the
/// connection creating the file and on a later one running the connection
/// program.
fn assert_view_keeps_outer_reference(create: &str) {
    let script = script(&format!(
        "CREATE TABLE a(id INT PRIMARY KEY);
         CREATE TABLE b(dummy INT NOT NULL);
         INSERT INTO a VALUES(1);
         INSERT INTO b VALUES(0);
         {create} scratch AS SELECT (SELECT id FROM b) AS id FROM a;
         ALTER TABLE b ADD COLUMN id INT NOT NULL DEFAULT 99;"
    ));
    let files = tempfile::TempDir::new().expect("files");
    {
        let mut creating = open(&files);
        run(&mut creating, script.iter());
        let row = schema::scratch::table
            .select(schema::scratch::id)
            .first::<i32>(&mut creating)
            .expect("the created view");
        assert_eq!(row, 1);
    }
    let mut reopened = open(&files);
    run(&mut reopened, script.connect().expect("connection program"));
    let row = schema::scratch::table
        .select(schema::scratch::id)
        .first::<i32>(&mut reopened)
        .expect("the reopened view");
    assert_eq!(row, 1);
}

#[test]
fn a_view_keeps_its_outer_reference_after_a_later_column_addition() {
    assert_view_keeps_outer_reference("CREATE VIEW");
}

#[test]
fn a_temporary_view_keeps_its_outer_reference_after_a_later_column_addition() {
    assert_view_keeps_outer_reference("CREATE TEMP VIEW");
}

/// A subquery whose own relation is named like the outer one keeps reading
/// the outer column, which no qualifier reaches from inside it.
#[test]
fn a_view_keeps_an_outer_reference_a_nearer_alias_shadows() {
    let script = script(
        "CREATE TABLE a(id INT PRIMARY KEY);
         CREATE TABLE b(dummy INT NOT NULL);
         INSERT INTO a VALUES(1);
         INSERT INTO b VALUES(0);
         CREATE VIEW scratch AS SELECT (SELECT id FROM b AS a) AS id FROM a;",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let row = schema::scratch::table
        .select(schema::scratch::id)
        .first::<i32>(&mut reopened)
        .expect("the outer column");
    assert_eq!(row, 1);
}

#[test]
fn replayed_ctas_consumes_the_current_persistent_rows() {
    let script = script(
        "CREATE TABLE a(id INT PRIMARY KEY);
         INSERT INTO a VALUES(1);
         CREATE TEMP TABLE scratch AS SELECT id FROM a;",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    let rows = schema::scratch::table
        .select(schema::scratch::id)
        .order(schema::scratch::id)
        .load::<i32>(&mut reopened)
        .expect("the replayed seed");
    assert_eq!(rows, [1]);
    {
        let mut mutator = open(&files);
        diesel::insert_into(schema::ctas_source::table)
            .values(schema::ctas_source::id.eq(7))
            .execute(&mut mutator)
            .expect("the persistent row");
    }
    let mut reseeded = open(&files);
    run(&mut reseeded, script.connect().expect("connection program"));
    let rows = schema::scratch::table
        .select(schema::scratch::id)
        .order(schema::scratch::id)
        .load::<i32>(&mut reseeded)
        .expect("the current seed");
    assert_eq!(rows, [1, 7]);
}

#[test]
fn replayed_ctas_wildcard_preserves_merged_outer_join_values() {
    for (join, expected) in [("RIGHT JOIN", vec![2]), ("FULL JOIN", vec![1, 2])] {
        let script = script(&format!(
            "CREATE TABLE a(id INT PRIMARY KEY);
             CREATE TABLE b(id INT PRIMARY KEY);
             INSERT INTO a VALUES(1);
             INSERT INTO b VALUES(2);
             CREATE TEMP TABLE scratch AS SELECT * FROM a {join} b USING(id);"
        ));
        let files = tempfile::TempDir::new().expect("files");
        let mut reopened = create_and_reopen(&files, &script);
        let rows = schema::scratch::table
            .select(schema::scratch::id)
            .order(schema::scratch::id)
            .load::<i32>(&mut reopened)
            .expect("merged keys");
        assert_eq!(rows, expected);
    }
}
/// A replayed `TEMP` table created from `SELECT *` keeps the columns its
/// source had before a later column addition.
#[test]
fn replayed_ctas_wildcard_retains_its_source_column_shape() {
    let script = script(
        "CREATE TABLE a(id INT PRIMARY KEY);
         INSERT INTO a VALUES(1);
         CREATE TEMP TABLE scratch AS SELECT * FROM a;
         ALTER TABLE a ADD COLUMN future INT NOT NULL DEFAULT 99;",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    reopened.batch_execute("INSERT INTO scratch VALUES(7)").expect("source column count");
    let rows = schema::scratch::table
        .select(schema::scratch::id)
        .order(schema::scratch::id)
        .load::<i32>(&mut reopened)
        .expect("source columns");
    assert_eq!(rows, [1, 7]);
}

#[path = "connection_replay/headers.rs"]
mod header_coverage;

#[path = "connection_replay/lifecycle.rs"]
mod lifecycle_coverage;

#[path = "connection_replay/transactions.rs"]
mod transactions;

#[path = "connection_replay/dml.rs"]
mod dml;
