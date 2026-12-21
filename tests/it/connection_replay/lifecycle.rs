//! Reconnect preserves temporary state and transaction outcomes.

use diesel::prelude::*;

use super::{create_and_reopen, open, run, script};

diesel::table! {
    scratch (id) { id -> Integer, value -> Integer, }
}
diesel::table! {
    mirror (id) { id -> Integer, value -> Integer, }
}

fn reopened(source: &str) -> (tempfile::TempDir, SqliteConnection) {
    let files = tempfile::TempDir::new().expect("files");
    let connection = create_and_reopen(&files, &script(source));
    (files, connection)
}

fn rows(connection: &mut SqliteConnection) -> Vec<(i32, i32)> {
    scratch::table.order(scratch::id).load(connection).expect("temporary rows")
}

#[test]
fn replayed_temporary_trigger_updates_and_deletes_its_dependencies() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE TEMP TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION synchronize() RETURNS trigger AS $$
         BEGIN
             UPDATE mirror SET value=NEW.value WHERE id=NEW.id;
             DELETE FROM mirror WHERE value<0;
             RETURN NEW;
         END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER synchronize AFTER INSERT ON scratch FOR EACH ROW EXECUTE FUNCTION synchronize();
         INSERT INTO mirror VALUES(1,0),(2,-2);
         INSERT INTO scratch VALUES(1,7);",
    );
    let initial = mirror::table
        .order(mirror::id)
        .load::<(i32, i32)>(&mut connection)
        .expect("trigger seed effects");
    assert_eq!(initial, [(1, 7)]);
    diesel::insert_into(mirror::table)
        .values((mirror::id.eq(3), mirror::value.eq(0)))
        .execute(&mut connection)
        .expect("new mirror row");
    diesel::insert_into(scratch::table)
        .values((scratch::id.eq(3), scratch::value.eq(9)))
        .execute(&mut connection)
        .expect("application insert");
    let after = mirror::table
        .order(mirror::id)
        .load::<(i32, i32)>(&mut connection)
        .expect("live trigger effects");
    assert_eq!(after, [(1, 7), (3, 9)]);
}

#[test]
fn savepoint_rollback_and_separate_commits_preserve_only_retained_writes() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         BEGIN;
         INSERT INTO scratch VALUES(1,1);
         SAVEPOINT discard;
         UPDATE scratch SET value=100 WHERE id=1;
         INSERT INTO scratch VALUES(2,2);
         ROLLBACK TO SAVEPOINT discard;
         RELEASE SAVEPOINT discard;
         INSERT INTO scratch VALUES(3,3);
         COMMIT;
         BEGIN;
         INSERT INTO scratch VALUES(4,4);
         COMMIT;",
    );
    assert_eq!(rows(&mut connection), [(1, 1), (3, 3), (4, 4)]);
}

#[test]
fn reconnect_refuses_to_repeat_persistent_trigger_effects() {
    let script = script(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION remember() RETURNS trigger AS $$
         BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER remember AFTER INSERT ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
         INSERT INTO scratch VALUES(1,40);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = open(&files);
    run(&mut connection, script.iter());
    assert_eq!(
        mirror::table.load::<(i32, i32)>(&mut connection).expect("persistent initialization"),
        [(1, 40)]
    );
    assert!(matches!(
        script.connect(),
        Err(pg2sqlite::prelude::Error::Connection(
            pg2sqlite::script::ConnectionError::Translation(_)
        ))
    ));
}

#[test]
fn unrelated_trigger_events_do_not_refuse_temporary_writes() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION remember() RETURNS trigger AS $$
         BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER remember AFTER UPDATE ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
         INSERT INTO scratch VALUES(1,7);",
    );
    assert_eq!(rows(&mut connection), [(1, 7)]);
    assert_eq!(mirror::table.load::<(i32, i32)>(&mut connection).expect("persistent rows"), []);
}
