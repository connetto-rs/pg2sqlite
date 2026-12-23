//! Transaction outcomes preserve connection-local objects and rows.

use diesel::prelude::*;

use super::{create_and_reopen, open, run, script};

diesel::table! { t (id) { id -> Integer, } }

fn assert_replayed_rows(case: &str, source: &str, expected: &[i32]) {
    let script = script(source);
    let files = tempfile::tempdir().expect(case);
    {
        let mut creating = open(&files);
        run(&mut creating, script.iter());
        let rows = t::table.select(t::id).order(t::id).load::<i32>(&mut creating).expect(case);
        assert_eq!(rows, expected, "{case}");
    }
    let mut reopened = open(&files);
    run(&mut reopened, script.connect().expect(case));
    let rows = t::table.select(t::id).order(t::id).load::<i32>(&mut reopened).expect(case);
    assert_eq!(rows, expected, "{case}");
}

#[test]
fn replay_preserves_savepoint_bindings_and_discards_uncommitted_catalog_changes() {
    let cases: &[(&str, &str, &[i32], bool)] = &[
        (
            "releasing_a_shadowed_savepoint_preserves_the_outer_binding",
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
            false,
        ),
        (
            "a_rollback_target_remains_available_for_another_rollback",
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
            false,
        ),
        (
            "released_catalog_changes_remain_owned_by_the_transaction",
            "BEGIN; CREATE TEMP TABLE t(id INT); COMMIT;
         BEGIN;
         SAVEPOINT seed;
         ALTER TABLE t ADD COLUMN extra INT NOT NULL;
         RELEASE SAVEPOINT seed;
         ROLLBACK;
         INSERT INTO t VALUES(40);",
            &[40],
            false,
        ),
        (
            "disconnect_discards_uncommitted_catalog_changes",
            "CREATE TEMP TABLE t(id INT); BEGIN; ALTER TABLE t ADD COLUMN extra INT NOT NULL;",
            &[1],
            true,
        ),
    ];
    for &(case, source, expected, insert_after_reconnect) in cases {
        if insert_after_reconnect {
            let script = script(source);
            let files = tempfile::tempdir().expect(case);
            let mut reopened = create_and_reopen(&files, &script);
            diesel::insert_into(t::table)
                .values(t::id.eq(1))
                .execute(&mut reopened)
                .unwrap_or_else(|error| panic!("{case} {error}"));
            assert_eq!(
                t::table.select(t::id).load::<i32>(&mut reopened).expect(case),
                expected,
                "{case}"
            );
        } else {
            assert_replayed_rows(case, source, expected);
        }
    }
}
