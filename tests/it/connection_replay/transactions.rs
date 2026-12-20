//! Transaction outcomes preserve connection-local objects and rows.

use diesel::prelude::*;

use super::{create_and_reopen, open, run, script};

diesel::table! { t (id) { id -> Integer, } }

fn assert_replayed_rows(source: &str, expected: &[i32]) {
    let script = script(source);
    let files = tempfile::tempdir().expect("files");
    {
        let mut creating = open(&files);
        run(&mut creating, script.iter());
        let rows =
            t::table.select(t::id).order(t::id).load::<i32>(&mut creating).expect("initial rows");
        assert_eq!(rows, expected);
    }
    let mut reopened = open(&files);
    run(&mut reopened, script.connect().expect("connection program"));
    let rows =
        t::table.select(t::id).order(t::id).load::<i32>(&mut reopened).expect("replayed rows");
    assert_eq!(rows, expected);
}

#[test]
fn releasing_a_shadowed_savepoint_preserves_the_outer_binding() {
    assert_replayed_rows(
        "CREATE TEMP TABLE t(id INT);
         BEGIN;
         SAVEPOINT seed;
         INSERT INTO t VALUES(1);
         SAVEPOINT seed;
         INSERT INTO t VALUES(2);
         RELEASE SAVEPOINT seed;
         ROLLBACK TO SAVEPOINT seed;
         INSERT INTO t VALUES(3);
         COMMIT;",
        &[3],
    );
}

#[test]
fn a_rollback_target_remains_available_for_another_rollback() {
    assert_replayed_rows(
        "CREATE TEMP TABLE t(id INT);
         BEGIN;
         SAVEPOINT seed;
         INSERT INTO t VALUES(1);
         SAVEPOINT child;
         INSERT INTO t VALUES(2);
         ROLLBACK TO SAVEPOINT seed;
         INSERT INTO t VALUES(3);
         ROLLBACK TO SAVEPOINT seed;
         INSERT INTO t VALUES(4);
         RELEASE SAVEPOINT seed;
         COMMIT;",
        &[4],
    );
}

/// A column a released savepoint adds goes with the enclosing `ROLLBACK`, so
/// the later insert leaving it `NULL` succeeds.
#[test]
fn released_catalog_changes_remain_owned_by_the_transaction() {
    assert_replayed_rows(
        "CREATE TEMP TABLE t(id INT);
         BEGIN;
         SAVEPOINT seed;
         ALTER TABLE t ADD COLUMN extra INT NOT NULL;
         RELEASE SAVEPOINT seed;
         ROLLBACK;
         INSERT INTO t VALUES(40);",
        &[40],
    );
}

/// A column an uncommitted transaction adds is absent from the replayed
/// connection, so an insert leaving it `NULL` succeeds there.
#[test]
fn disconnect_discards_uncommitted_catalog_changes() {
    let script =
        script("CREATE TEMP TABLE t(id INT); BEGIN; ALTER TABLE t ADD COLUMN extra INT NOT NULL;");
    let files = tempfile::tempdir().expect("files");
    let mut reopened = create_and_reopen(&files, &script);
    diesel::insert_into(t::table)
        .values(t::id.eq(1))
        .execute(&mut reopened)
        .expect("the uncommitted column is absent");
    assert_eq!(t::table.select(t::id).load::<i32>(&mut reopened).expect("surviving table"), [1]);
}
