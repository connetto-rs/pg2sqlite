//! Reconnect preserves temporary state and transaction outcomes.

use diesel::{
    prelude::*,
    result::{DatabaseErrorKind, Error as DatabaseError},
};

use super::{create_and_reopen, open, run, script};

diesel::table! {
    scratch (id) { id -> Integer, value -> Integer, }
}
diesel::table! {
    mirror (id) { id -> Integer, value -> Integer, }
}
diesel::table! {
    docs (id) { id -> Integer, body -> Text, }
}
diesel::table! {
    selected (id) { id -> Integer, }
}
diesel::table! {
    docs_fts (rowid) { rowid -> BigInt, body -> Text, }
}
diesel::infix_operator!(Matches, " MATCH ", backend: diesel::sqlite::Sqlite);

fn reopened(source: &str) -> (tempfile::TempDir, SqliteConnection) {
    let files = tempfile::TempDir::new().expect("files");
    let connection = create_and_reopen(&files, &script(source));
    (files, connection)
}

fn rows(connection: &mut SqliteConnection) -> Vec<(i32, i32)> {
    scratch::table.order(scratch::id).load(connection).expect("temporary rows")
}

#[test]
fn update_from_and_aliased_delete_replay_temporary_rows() {
    let (_files, mut connection) = reopened(
        "CREATE TABLE rates(id INT PRIMARY KEY, amount INT NOT NULL);
         INSERT INTO rates VALUES(1,10);
         CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         INSERT INTO scratch VALUES(1,1),(2,2),(3,3);
         UPDATE scratch AS s SET value=s.value+r.amount FROM rates AS r WHERE s.id=r.id;
         DELETE FROM scratch AS s WHERE s.id=2;",
    );
    assert_eq!(rows(&mut connection), [(1, 11), (3, 3)]);
}

#[test]
fn tuple_assignment_replays_temporary_rows() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         INSERT INTO scratch VALUES(1,2);
         UPDATE scratch SET (id,value)=(id+10,value+20);",
    );
    assert_eq!(rows(&mut connection), [(11, 22)]);
}

#[test]
fn partial_expression_index_replays_its_uniqueness_boundary() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE UNIQUE INDEX positive_value ON scratch((abs(value))) WHERE value>0;
         INSERT INTO scratch VALUES(1,4),(2,-4);",
    );
    let duplicate = diesel::insert_into(scratch::table)
        .values((scratch::id.eq(3), scratch::value.eq(4)))
        .execute(&mut connection);
    assert!(matches!(
        duplicate,
        Err(DatabaseError::DatabaseError(DatabaseErrorKind::UniqueViolation, _))
    ));
    diesel::insert_into(scratch::table)
        .values((scratch::id.eq(4), scratch::value.eq(-4)))
        .execute(&mut connection)
        .expect("the excluded row remains admissible");
    assert_eq!(rows(&mut connection), [(1, 4), (2, -4), (4, -4)]);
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
fn full_text_storage_and_maintenance_survive_connection_replay() {
    use diesel::expression::IntoSql;
    let (_files, mut connection) = reopened(
        "CREATE TABLE docs(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE INDEX docs_fts ON docs USING GIN(to_tsvector('english',body));
         INSERT INTO docs VALUES(1,'needle one');
         CREATE TEMP VIEW selected AS SELECT id FROM docs WHERE body LIKE 'needle%';",
    );
    let selected = selected::table
        .select(selected::id)
        .load::<i32>(&mut connection)
        .expect("deferred predicate");
    assert_eq!(selected, [1]);
    diesel::insert_into(docs::table)
        .values((docs::id.eq(2), docs::body.eq("needle two")))
        .execute(&mut connection)
        .expect("persistent maintenance");
    let indexed = docs_fts::table
        .filter(Matches::new(docs_fts::body, "needle".into_sql::<diesel::sql_types::Text>()))
        .select(docs_fts::rowid)
        .order(docs_fts::rowid)
        .load::<i64>(&mut connection)
        .expect("indexed rows");
    assert_eq!(indexed, [1, 2]);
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
fn reconnect_refuses_persistent_writes_needed_by_a_temporary_trigger() {
    let script = script(
        "CREATE TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE TEMP TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION remember() RETURNS trigger AS $$
         BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TEMP TRIGGER remember AFTER INSERT ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
         INSERT INTO scratch VALUES(1,40);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = open(&files);
    run(&mut connection, script.iter());
    assert_eq!(
        mirror::table.load::<(i32, i32)>(&mut connection).expect("temporary initialization"),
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
fn dropped_and_rolled_back_triggers_do_not_add_persistent_effects() {
    for removal in [
        "DROP TRIGGER remember ON scratch;",
        "ROLLBACK;",
        "BEGIN; DROP TRIGGER remember ON scratch; ROLLBACK; DROP TRIGGER remember ON scratch;",
    ] {
        let begin = if removal == "ROLLBACK;" { "BEGIN;" } else { "" };
        let source = format!(
            "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
             CREATE TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
             CREATE FUNCTION remember() RETURNS trigger AS $$
             BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
             {begin}
             CREATE TRIGGER remember AFTER INSERT ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
             {removal}
             INSERT INTO scratch VALUES(1,7);"
        );
        let (_files, mut connection) = reopened(&source);
        assert_eq!(rows(&mut connection), [(1, 7)], "{removal}");
        assert_eq!(mirror::table.load::<(i32, i32)>(&mut connection).expect("persistent rows"), []);
    }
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

#[test]
fn conflict_updates_include_update_trigger_effects_in_reconnect_safety() {
    let script = script(
        "CREATE TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         INSERT INTO scratch VALUES(1,0);
         CREATE TEMP TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION remember() RETURNS trigger AS $$
         BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TEMP TRIGGER remember AFTER UPDATE ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
         INSERT INTO scratch VALUES(1,40) ON CONFLICT(id) DO UPDATE SET value=excluded.value;",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = open(&files);
    run(&mut connection, script.iter());
    assert_eq!(
        mirror::table.load::<(i32, i32)>(&mut connection).expect("conflict update effect"),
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
fn rolled_back_trigger_drop_preserves_reconnect_safety() {
    let script = script(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION remember() RETURNS trigger AS $$
         BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER remember AFTER INSERT ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
         BEGIN;
         DROP TRIGGER remember ON scratch;
         ROLLBACK;
         INSERT INTO scratch VALUES(1,40);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = open(&files);
    run(&mut connection, script.iter());
    assert_eq!(
        mirror::table.load::<(i32, i32)>(&mut connection).expect("restored trigger effect"),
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
fn a_trigger_destination_created_after_its_trigger_is_replayed() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION remember() RETURNS trigger AS $$
         BEGIN INSERT INTO mirror VALUES(NEW.id,NEW.value); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER remember AFTER INSERT ON scratch FOR EACH ROW EXECUTE FUNCTION remember();
         CREATE TEMP TABLE mirror(id INT PRIMARY KEY, value INT NOT NULL);
         INSERT INTO scratch VALUES(1,40);",
    );
    assert_eq!(
        mirror::table.load::<(i32, i32)>(&mut connection).expect("late destination replay"),
        [(1, 40)]
    );
}

/// A replayed stamp on `INSERT OR UPDATE` of a temporary table fires on both.
#[test]
fn a_replayed_insert_or_update_stamp_fires_on_both_events() {
    let (_files, mut connection) = reopened(
        "CREATE TEMP TABLE scratch(id INT PRIMARY KEY, value INT NOT NULL);
         CREATE FUNCTION stamp() RETURNS trigger AS $$
         BEGIN NEW.value := NEW.value * 10; RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER stamp BEFORE INSERT OR UPDATE ON scratch FOR EACH ROW EXECUTE FUNCTION stamp();",
    );
    diesel::insert_into(scratch::table)
        .values((scratch::id.eq(1), scratch::value.eq(7)))
        .execute(&mut connection)
        .expect("insert");
    assert_eq!(rows(&mut connection), [(1, 70)]);
    diesel::update(scratch::table)
        .set(scratch::value.eq(8))
        .execute(&mut connection)
        .expect("update");
    assert_eq!(rows(&mut connection), [(1, 80)]);
}
