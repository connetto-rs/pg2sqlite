//! Parity for triggers whose creation, replacement or drop a rollback undoes.
//! PostgreSQL goes back to the triggers in force where the transaction or the
//! savepoint started.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{apply_each, fresh_database};
use sql_traits::structs::Deployment;

use super::parity_filled_policies::Engines;
use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs, postgres as postgres_harness};

mod schema {
    diesel::table! {
        items (id) {
            id -> Integer,
            amount -> Nullable<Integer>,
        }
    }
    diesel::table! {
        fired (seq) {
            seq -> Integer,
            entry -> Text,
        }
    }
}

use schema::{fired, items};

/// `items` with one row, `fired`, and `a()` to `d()` logging their names.
fn tables() -> String {
    let functions = ["a", "b", "c", "d"]
        .map(|name| {
            format!(
                "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN INSERT INTO fired (entry) VALUES ('{name}'); RETURN NULL; END $$;"
            )
        })
        .concat();
    format!(
        "CREATE TABLE items (id INT PRIMARY KEY, amount INT);
         CREATE TABLE fired (seq SERIAL PRIMARY KEY, entry TEXT NOT NULL);
         {functions}
         INSERT INTO items VALUES (1, 1);"
    )
}

/// An `AFTER UPDATE` row trigger `t_<name>` running `<name>()`.
fn trigger(name: &str) -> String {
    format!("CREATE TRIGGER t_{name} AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION {name}();")
}

type Observed = (Vec<String>, Vec<(i32, Option<i32>)>);

macro_rules! observe {
    ($connection:expr) => {{
        let entries: Vec<String> = fired::table
            .select(fired::entry)
            .order(fired::seq.asc())
            .load($connection)
            .expect("read fired");
        let rows: Vec<(i32, Option<i32>)> =
            items::table.order(items::id.asc()).load($connection).expect("read items");
        (entries, rows)
    }};
}

/// What fired, in order, once both engines ran `batch` after [`tables`] and
/// agreed.
fn agreed(batch: &str) -> Vec<String> {
    let batch = format!("{}{batch}", tables());
    let mut postgres = fresh_database();
    apply_each(postgres.connection(), &batch)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the batch: {error}"));
    let script = BothCatalogs::default()
        .sql(&batch)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate");
    let mut sqlite = crate::helpers::establish_connection();
    for statement in script.into_vec() {
        sqlite.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let expected: Observed = observe!(postgres.connection());
    let actual: Observed = observe!(&mut sqlite);
    assert_eq!(actual, expected, "the replica disagrees with PostgreSQL");
    expected.0
}

/// [`agreed`] with the triggers `t_a`, `t_b` and `t_c` in force.
fn agreed_with_three(batch: &str) -> Vec<String> {
    agreed(&format!("{}{}{}{batch}", trigger("a"), trigger("b"), trigger("c")))
}

const DROP_A: &str = "DROP TRIGGER t_a ON items;";
const DROP_B: &str = "DROP TRIGGER t_b ON items;";
const UPDATE: &str = "UPDATE items SET amount = 2;";

#[test]
fn a_drop_rolled_back_keeps_the_trigger() {
    let fired = agreed_with_three(&format!("BEGIN; {DROP_A} ROLLBACK; {DROP_B} {UPDATE}"));
    assert_eq!(fired, ["a", "c"]);
}

#[test]
fn a_committed_drop_takes_the_trigger() {
    let fired = agreed_with_three(&format!("BEGIN; {DROP_A} COMMIT; {DROP_B} {UPDATE}"));
    assert_eq!(fired, ["c"]);
}

#[test]
fn a_drop_rolled_back_to_a_savepoint_keeps_the_trigger() {
    let fired = agreed_with_three(&format!(
        "BEGIN; SAVEPOINT s; {DROP_A} ROLLBACK TO SAVEPOINT s; {DROP_B} {UPDATE} COMMIT;"
    ));
    assert_eq!(fired, ["a", "c"]);
}

#[test]
fn a_savepoint_outlives_the_rollback_to_it() {
    let fired = agreed_with_three(&format!(
        "BEGIN; SAVEPOINT s; {DROP_A} ROLLBACK TO SAVEPOINT s; {DROP_B}
         ROLLBACK TO SAVEPOINT s; DROP TRIGGER t_c ON items; {UPDATE} COMMIT;"
    ));
    assert_eq!(fired, ["a", "b"]);
}

#[test]
fn a_released_savepoint_uncovers_the_one_it_hid() {
    let fired = agreed_with_three(&format!(
        "BEGIN; SAVEPOINT s; {DROP_A} SAVEPOINT s; RELEASE SAVEPOINT s;
         ROLLBACK TO SAVEPOINT s; {DROP_B} {UPDATE} COMMIT;"
    ));
    assert_eq!(fired, ["a", "c"]);
}

#[test]
fn a_chained_rollback_starts_from_the_restored_triggers() {
    let fired = agreed_with_three(&format!(
        "BEGIN; {DROP_A} ROLLBACK AND CHAIN; {DROP_B} ROLLBACK;
         DROP TRIGGER t_c ON items; {UPDATE}"
    ));
    assert_eq!(fired, ["a", "b"]);
}

#[test]
fn a_chained_commit_starts_from_the_committed_triggers() {
    let fired = agreed_with_three(&format!(
        "BEGIN; {DROP_A} COMMIT AND CHAIN; {DROP_B} ROLLBACK;
         {} {UPDATE}",
        trigger("d")
    ));
    assert_eq!(fired, ["b", "c", "d"]);
}

#[test]
fn a_creation_rolled_back_leaves_no_trigger() {
    let fired = agreed_with_three(&format!("BEGIN; {} ROLLBACK; {DROP_B} {UPDATE}", trigger("d")));
    assert_eq!(fired, ["a", "c"]);
}

#[test]
fn a_replacement_rolled_back_keeps_the_replaced_trigger() {
    let fired = agreed_with_three(&format!(
        "BEGIN;
         CREATE OR REPLACE TRIGGER t_a AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION d();
         ROLLBACK; {DROP_B} {UPDATE}"
    ));
    assert_eq!(fired, ["a", "c"]);
}

#[test]
fn a_brought_back_trigger_follows_its_function() {
    let fired = agreed_with_three(&format!(
        "BEGIN; {DROP_A} ROLLBACK;
         CREATE OR REPLACE FUNCTION a() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO fired (entry) VALUES ('replaced'); RETURN NULL; END $$;
         {UPDATE}"
    ));
    assert_eq!(fired, ["replaced", "b", "c"]);
}

#[test]
fn a_brought_back_trigger_keeps_its_condition_beside_a_later_one() {
    let fired = agreed(&format!(
        "CREATE TRIGGER t_a AFTER UPDATE ON items FOR EACH ROW WHEN (NEW.amount > 5)
             EXECUTE FUNCTION a();
         BEGIN; {DROP_A} ROLLBACK; {} {UPDATE} UPDATE items SET amount = 9;",
        trigger("b")
    ));
    assert_eq!(fired, ["b", "a", "b"]);
}

#[test]
fn an_object_made_again_after_a_rollback_is_no_collision() {
    let fired = agreed_with_three(&format!(
        "BEGIN; CREATE TABLE extra (id INT PRIMARY KEY); {} ROLLBACK;
         CREATE TABLE extra (id INT PRIMARY KEY); {} {UPDATE}",
        trigger("d"),
        trigger("d")
    ));
    assert_eq!(fired, ["a", "b", "c", "d"]);
}

#[test]
fn an_assigning_trigger_is_created_again_after_a_rollback() {
    let assigning = "CREATE TRIGGER t_double BEFORE UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION double();";
    let fired = agreed(&format!(
        "CREATE FUNCTION double() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.amount := NEW.amount * 2; RETURN NEW; END $$;
         BEGIN; {assigning} ROLLBACK; {assigning} {} {UPDATE}",
        trigger("a")
    ));
    assert_eq!(fired, ["a"]);
}

#[test]
fn a_key_declared_again_after_a_rollback_keeps_its_place_among_the_triggers() {
    let key = "ALTER TABLE children ADD COLUMN item INT REFERENCES items (id) ON DELETE CASCADE;";
    let fired = agreed(&format!(
        "CREATE FUNCTION tally() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO fired (entry) SELECT 'left ' || count(*) FROM children;
         RETURN NULL; END $$;
         CREATE TABLE children (id INT PRIMARY KEY);
         CREATE TRIGGER \"Before\" AFTER DELETE ON items FOR EACH ROW EXECUTE FUNCTION tally();
         CREATE TRIGGER t_after AFTER DELETE ON items FOR EACH ROW EXECUTE FUNCTION tally();
         BEGIN; {key} ROLLBACK; {key}
         INSERT INTO children VALUES (1, 1);
         DELETE FROM items;"
    ));
    assert_eq!(fired, ["left 1", "left 0"]);
}

#[test]
fn a_key_into_hidden_rows_declared_again_after_a_rollback_cascades() {
    let key = "ALTER TABLE children ADD COLUMN item INT REFERENCES items (id) ON DELETE CASCADE;";
    let batch = format!(
        "CREATE ROLE web;
         GRANT app TO web;
         CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);
         CREATE TABLE children (id INT PRIMARY KEY);
         GRANT SELECT, INSERT, UPDATE, DELETE ON items, children TO app;
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         CREATE POLICY items_shown ON items TO app USING (tag <> 'hidden');
         BEGIN; {key} ROLLBACK; {key}"
    );
    let deployment = Deployment::new("web", ["app"], []).expect("a valid deployment");
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment)
        .acting_as("app");
    let mut engines = Engines::new(&batch, options);
    engines.agree("INSERT INTO items VALUES (1, 'a', NULL), (2, 'b', NULL)", None);
    engines.agree("INSERT INTO children VALUES (1, 1), (2, 2)", None);
    engines.agree("DELETE FROM items WHERE id = 1", None);
    engines.agree("UPDATE items SET note = (SELECT CAST(count(*) AS TEXT) FROM children)", None);
}

#[test]
fn a_full_text_index_whose_drop_is_rolled_back_is_searched() {
    let fired = agreed(
        "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT);
         CREATE INDEX notes_body ON notes USING GIN (to_tsvector('simple', body));
         INSERT INTO notes VALUES (1, 'quick fox'), (2, 'slow hen');
         BEGIN; DROP INDEX notes_body; ROLLBACK;
         INSERT INTO fired (entry) SELECT body FROM notes
             WHERE to_tsvector('simple', body) @@ to_tsquery('simple', 'fox');",
    );
    assert_eq!(fired, ["quick fox"]);
}

#[test]
fn a_view_trigger_whose_drop_is_rolled_back_takes_the_write() {
    let fired = agreed(
        "CREATE VIEW doubled AS SELECT id, amount * 2 AS amount FROM items;
         CREATE FUNCTION halve() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO items VALUES (NEW.id, NEW.amount / 2); RETURN NEW; END $$;
         CREATE TRIGGER t_halve INSTEAD OF INSERT ON doubled
             FOR EACH ROW EXECUTE FUNCTION halve();
         BEGIN; DROP TRIGGER t_halve ON doubled; ROLLBACK;
         INSERT INTO doubled VALUES (2, 8);",
    );
    assert_eq!(fired, Vec::<String>::new());
}
