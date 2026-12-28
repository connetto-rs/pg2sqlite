//! Parity for triggers, tables and keys whose declaration, replacement or drop
//! a rollback undoes. PostgreSQL goes back to what held where the transaction
//! or the savepoint started.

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
fn a_table_declared_in_a_block_rolled_back_alone_leaves_nothing() {
    let fired = agreed(
        "BEGIN;
         CREATE TABLE extra (id INT PRIMARY KEY, note TEXT);
         CREATE TRIGGER t_a AFTER INSERT ON extra FOR EACH ROW EXECUTE FUNCTION a();
         INSERT INTO extra VALUES (1, 'x');
         ROLLBACK;
         INSERT INTO fired (entry) VALUES ('after');",
    );
    assert_eq!(fired, ["after"]);
}

#[test]
fn a_table_declared_after_a_savepoint_rolled_back_to_leaves_the_earlier_one() {
    let fired = agreed(
        "BEGIN;
         CREATE TABLE kept (id INT PRIMARY KEY);
         SAVEPOINT s;
         CREATE TABLE undone (id INT PRIMARY KEY, kept INT REFERENCES kept (id));
         INSERT INTO kept VALUES (1);
         INSERT INTO undone VALUES (1, 1);
         ROLLBACK TO s;
         INSERT INTO fired (entry) SELECT 'kept ' || count(*) FROM kept;
         COMMIT;",
    );
    assert_eq!(fired, ["kept 0"]);
}

#[test]
fn a_block_rolled_back_around_a_savepoint_leaves_nothing() {
    let fired = agreed(
        "BEGIN;
         CREATE TABLE outside (id INT PRIMARY KEY);
         SAVEPOINT s;
         CREATE TABLE inside (id INT PRIMARY KEY);
         ROLLBACK TO s;
         INSERT INTO outside VALUES (1);
         ROLLBACK;
         INSERT INTO fired (entry) VALUES ('after');",
    );
    assert_eq!(fired, ["after"]);
}

#[test]
fn a_table_declared_again_with_other_columns_keeps_each_declaration() {
    let fired = agreed(
        "BEGIN;
         CREATE TABLE extra (id INT PRIMARY KEY, amount INT);
         INSERT INTO extra (id, amount) VALUES (1, 2);
         ROLLBACK;
         CREATE TABLE extra (id INT PRIMARY KEY, note TEXT);
         INSERT INTO extra (id, note) VALUES (1, 'second');
         INSERT INTO fired (entry) SELECT note FROM extra;",
    );
    assert_eq!(fired, ["second"]);
}

#[test]
fn a_key_declared_in_a_block_rolled_back_alone_binds_no_later_statement() {
    let fired = agreed(
        "CREATE TABLE orders (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY);
         CREATE FUNCTION remove_item() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN DELETE FROM items WHERE id = NEW.id; RETURN NEW; END $$;
         CREATE TRIGGER t_remove AFTER INSERT ON orders
             FOR EACH ROW EXECUTE FUNCTION remove_item();
         CREATE TRIGGER t_a AFTER DELETE ON items FOR EACH ROW EXECUTE FUNCTION a();
         BEGIN;
         ALTER TABLE children ADD COLUMN item INT REFERENCES items (id) ON DELETE CASCADE;
         INSERT INTO children VALUES (1, 1);
         ROLLBACK;
         CREATE TABLE extra (id INT PRIMARY KEY);
         INSERT INTO orders VALUES (1);",
    );
    assert_eq!(fired, ["a"]);
}

#[test]
fn an_assigning_trigger_on_a_table_rolled_back_with_it_leaves_nothing() {
    let fired = agreed(&format!(
        "BEGIN;
         CREATE TABLE extra (id INT PRIMARY KEY, amount INT);
         CREATE FUNCTION double() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.amount := NEW.amount * 2; RETURN NEW; END $$;
         CREATE TRIGGER t_double BEFORE INSERT OR UPDATE ON extra
             FOR EACH ROW EXECUTE FUNCTION double();
         CREATE TRIGGER t_a AFTER UPDATE ON extra FOR EACH ROW EXECUTE FUNCTION a();
         CREATE TRIGGER t_b AFTER UPDATE ON extra FOR EACH ROW EXECUTE FUNCTION b();
         INSERT INTO extra VALUES (1, 1);
         UPDATE extra SET amount = 3;
         ROLLBACK;
         {} {UPDATE}",
        trigger("c")
    ));
    assert_eq!(fired, ["c"]);
}

#[test]
fn a_full_text_index_on_a_table_rolled_back_with_it_leaves_nothing() {
    let fired = agreed(
        "BEGIN;
         CREATE TABLE notes (id INT PRIMARY KEY, body TEXT);
         CREATE INDEX notes_body ON notes USING GIN (to_tsvector('simple', body));
         INSERT INTO notes VALUES (1, 'quick fox');
         INSERT INTO fired (entry) SELECT body FROM notes
             WHERE to_tsvector('simple', body) @@ to_tsquery('simple', 'fox');
         ROLLBACK;
         INSERT INTO fired (entry) VALUES ('after');",
    );
    assert_eq!(fired, ["after"]);
}

#[test]
fn a_view_declared_in_a_block_rolled_back_alone_leaves_nothing() {
    let fired = agreed(
        "BEGIN;
         CREATE VIEW doubled AS SELECT id, amount * 2 AS amount FROM items;
         INSERT INTO fired (entry) SELECT 'seen ' || count(*) FROM doubled WHERE amount = 2;
         ROLLBACK;
         INSERT INTO fired (entry) VALUES ('after');",
    );
    assert_eq!(fired, ["after"]);
}

#[test]
fn a_later_search_path_leaves_the_names_of_an_undone_block() {
    let fired = agreed(
        "BEGIN;
         CREATE TABLE extra (id INT PRIMARY KEY, amount INT);
         INSERT INTO extra (id, amount) VALUES (1, 2)
             ON CONFLICT (id) DO UPDATE SET amount = 3;
         INSERT INTO fired (entry) SELECT 'seen ' || count(*) FROM extra WHERE amount = 2;
         ROLLBACK;
         INSERT INTO fired (entry) VALUES ('after');
         CREATE SCHEMA side;
         SET search_path = side, public;
         CREATE TABLE extra (id INT PRIMARY KEY, note TEXT);
         INSERT INTO extra (id, note) VALUES (1, 'side');",
    );
    assert_eq!(fired, ["after"]);
}

/// Both engines once `batch` ran after a table `items` the role `app` writes.
fn guarded(batch: &str) -> Engines {
    let batch = format!(
        "CREATE ROLE web;
         GRANT app TO web;
         CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);
         GRANT SELECT, INSERT, UPDATE, DELETE ON items TO app;
         {batch}"
    );
    Engines::new(&batch, guarded_options())
}

fn guarded_options() -> Pg2SqliteOptions {
    let deployment = Deployment::new("web", ["app"], []).expect("a valid deployment");
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment)
        .acting_as("app")
}

const EXTRA: &str = "CREATE TABLE extra (id INT PRIMARY KEY, item INT REFERENCES items (id));
                     GRANT SELECT, INSERT, UPDATE, DELETE ON extra TO app;";
const REFERENCE: &str = "INSERT INTO items VALUES (1, 'a', NULL);
                         INSERT INTO extra VALUES (1, 1);";
const GUARD: &str = "ALTER TABLE items ENABLE ROW LEVEL SECURITY;
                     CREATE POLICY items_shown ON items TO app USING (tag <> 'hidden');";
const ROWS: &str = "INSERT INTO items VALUES (1, 'a', NULL), (2, 'b', NULL)";

#[test]
fn a_table_guarded_after_the_rollback_is_referenced_before_it() {
    let mut engines = guarded(&format!("BEGIN; {EXTRA} {REFERENCE} ROLLBACK; {GUARD}"));
    engines.agree(ROWS, None);
}

#[test]
fn a_table_guarded_in_the_undone_block_alone_stays_unguarded() {
    let mut engines = guarded(&format!(
        "BEGIN; {EXTRA} {GUARD} {REFERENCE}
         INSERT INTO items VALUES (1, 'a', NULL) ON CONFLICT (id) DO UPDATE SET tag = 'b';
         ROLLBACK;"
    ));
    engines.agree(ROWS, None);
    engines.agree("INSERT INTO items VALUES (3, 'hidden', NULL)", None);
}

#[test]
fn a_table_guarded_after_a_savepoint_rolled_back_to_is_referenced_in_it() {
    let mut engines = guarded(&format!(
        "BEGIN; SAVEPOINT s; {EXTRA} {REFERENCE} ROLLBACK TO s; {GUARD}
         INSERT INTO items VALUES (3, 'c', NULL); COMMIT;"
    ));
    engines.agree(ROWS, None);
}

#[test]
fn a_policy_calling_a_later_function_guards_the_undone_block() {
    let mut engines = guarded(&format!(
        "BEGIN; {EXTRA} {REFERENCE} ROLLBACK;
         CREATE FUNCTION shown(tag TEXT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE
             AS $$ SELECT tag <> 'hidden' $$;
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         CREATE POLICY items_shown ON items TO app USING (shown(tag));"
    ));
    engines.agree(ROWS, None);
}

#[test]
fn a_table_with_a_withheld_column_after_the_rollback_is_referenced_before_it() {
    let mut engines = guarded(
        "CREATE TABLE partial (id INT PRIMARY KEY, secret TEXT);
         BEGIN;
         CREATE TABLE extra (id INT PRIMARY KEY, partial INT REFERENCES partial (id));
         INSERT INTO partial VALUES (1, 'a');
         INSERT INTO extra VALUES (1, 1);
         ROLLBACK;
         GRANT SELECT (id), INSERT ON partial TO app;",
    );
    engines.agree(ROWS, None);
}

#[test]
fn a_table_guarded_by_its_own_undone_block_leaves_nothing() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN;
         {EXTRA}
         CREATE FUNCTION own(item INT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE
             AS $$ SELECT item > 0 $$;
         ALTER TABLE extra ENABLE ROW LEVEL SECURITY;
         CREATE POLICY extra_shown ON extra TO app USING (own(item));
         {REFERENCE}
         DELETE FROM items WHERE id = 2;
         ROLLBACK;"
    ));
    engines.agree(ROWS, None);
}

#[test]
fn a_column_withheld_in_an_undone_block_stays_readable() {
    for tables in ["items", "items, extra"] {
        let mut engines = guarded(&format!(
            "BEGIN; {EXTRA}
             REVOKE SELECT ON {tables} FROM app;
             GRANT SELECT (id) ON items TO app;
             ALTER TABLE items ADD COLUMN size INT;
             INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
             INSERT INTO extra VALUES (1, 1);
             ROLLBACK;"
        ));
        engines.agree(ROWS, None);
    }
}

#[test]
fn a_column_granted_in_an_undone_block_stays_withheld() {
    for tables in ["partial", "partial, extra", "ALL TABLES IN SCHEMA public"] {
        let mut engines = guarded(&format!(
            "CREATE TABLE partial (id INT PRIMARY KEY, secret TEXT);
             GRANT SELECT (id), INSERT ON partial TO app;
             BEGIN; {EXTRA}
             GRANT SELECT ON {tables} TO app;
             ALTER TABLE partial ADD COLUMN size INT;
             INSERT INTO partial (id, secret) VALUES (1, 'a');
             {REFERENCE} ROLLBACK;"
        ));
        engines.agree(ROWS, None);
    }
}

#[test]
fn a_policy_altered_or_dropped_in_an_undone_block_still_guards() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN; {EXTRA}
         ALTER POLICY items_shown ON items USING (tag = 'other');
         DROP POLICY items_shown ON items;
         {REFERENCE} ROLLBACK;"
    ));
    engines.agree(ROWS, None);
}

#[test]
fn a_membership_revoked_in_an_undone_block_still_holds() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN; {EXTRA}
         REVOKE app FROM web;
         {REFERENCE} ROLLBACK;"
    ));
    engines.agree(ROWS, None);
}

#[test]
fn a_column_added_beside_an_undone_guard_is_written_in_the_block() {
    let mut engines = guarded(
        "BEGIN;
         ALTER TABLE items ADD COLUMN size INT, ENABLE ROW LEVEL SECURITY;
         INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
         ROLLBACK;",
    );
    engines.agree(ROWS, None);
}

const HIDDEN_ROW: &str = "INSERT INTO items VALUES (3, 'hidden', NULL)";
const VIOLATION: Option<&str> = Some("new row violates row-level security policy");

#[test]
fn a_column_added_in_an_undone_block_leaves_the_guard_in_force() {
    let mut engines =
        guarded(&format!("{GUARD} BEGIN; ALTER TABLE items ADD COLUMN size INT; ROLLBACK;"));
    engines.agree(ROWS, None);
    engines.agree(HIDDEN_ROW, VIOLATION);
}

#[test]
fn a_row_hidden_before_an_undone_column_stays_hidden() {
    let mut engines = guarded(
        "ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         CREATE POLICY items_written ON items FOR INSERT TO app WITH CHECK (true);
         CREATE POLICY items_shown ON items FOR SELECT TO app USING (tag <> 'hidden');
         INSERT INTO items VALUES (4, 'hidden', NULL);
         BEGIN; ALTER TABLE items ADD COLUMN size INT; ROLLBACK;",
    );
    engines.agree(ROWS, None);
}

#[test]
fn a_column_added_in_an_undone_block_is_written_in_it() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN;
         ALTER TABLE items ADD COLUMN size INT;
         INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
         UPDATE items SET size = size + 1 WHERE size = 3;
         DELETE FROM items WHERE size = 4;
         ROLLBACK;"
    ));
    engines.agree(ROWS, None);
    engines.agree(HIDDEN_ROW, VIOLATION);
}

#[test]
fn two_columns_added_in_an_undone_block_are_written_in_it() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN;
         ALTER TABLE items ADD COLUMN size INT;
         SAVEPOINT s;
         ALTER TABLE items ADD COLUMN weight INT;
         INSERT INTO items (id, tag, size, weight) VALUES (1, 'a', 3, 4);
         ROLLBACK TO s;
         INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
         ROLLBACK;"
    ));
    engines.agree(ROWS, None);
    engines.agree(HIDDEN_ROW, VIOLATION);
}

#[test]
fn a_column_added_after_a_savepoint_to_a_table_of_the_block_is_undone_alone() {
    let mut engines = guarded(&format!(
        "BEGIN;
         {EXTRA}
         ALTER TABLE extra ENABLE ROW LEVEL SECURITY;
         CREATE POLICY extra_shown ON extra TO app USING (item > 0);
         SAVEPOINT s;
         ALTER TABLE extra ADD COLUMN size INT;
         {REFERENCE}
         UPDATE extra SET size = 3;
         ROLLBACK TO s;
         {REFERENCE}
         COMMIT;"
    ));
    engines.agree("INSERT INTO items VALUES (2, 'b', NULL)", None);
    engines.agree("INSERT INTO extra VALUES (2, 2)", None);
    engines.agree("INSERT INTO extra VALUES (3, -1)", VIOLATION);
}

const NOTING: &str = "CREATE FUNCTION annotate() RETURNS trigger LANGUAGE plpgsql AS $$
                      BEGIN NEW.note := 'annotated'; RETURN NEW; END $$;
                      CREATE TRIGGER items_annotate BEFORE INSERT ON items
                          FOR EACH ROW EXECUTE FUNCTION annotate();";

#[test]
fn a_trigger_dropped_beside_an_undone_column_fires_after_it() {
    let mut engines = guarded(&format!(
        "{GUARD} {NOTING}
         BEGIN;
         ALTER TABLE items ADD COLUMN size INT;
         DROP TRIGGER items_annotate ON items;
         INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
         ROLLBACK;"
    ));
    engines.agree(ROWS, None);
    engines.agree(HIDDEN_ROW, VIOLATION);
}

#[test]
fn a_trigger_whose_drop_is_undone_fires_after_a_later_column() {
    let mut engines = guarded(&format!(
        "{GUARD} {NOTING}
         BEGIN;
         DROP TRIGGER items_annotate ON items;
         INSERT INTO items VALUES (1, 'a', NULL);
         ROLLBACK;
         ALTER TABLE items ADD COLUMN size INT;"
    ));
    engines.agree("INSERT INTO items VALUES (1, 'a', NULL, 3)", None);
    engines.agree("INSERT INTO items VALUES (3, 'hidden', NULL, 3)", VIOLATION);
}

#[test]
fn a_policy_reading_a_table_declared_again_after_the_rollback_is_in_force() {
    let shown = "CREATE TABLE shown (tag TEXT PRIMARY KEY);
                 GRANT SELECT, INSERT ON shown TO app;";
    let mut engines = guarded(&format!(
        "BEGIN; {shown} INSERT INTO shown VALUES ('a'); ROLLBACK;
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         {shown}
         INSERT INTO shown VALUES ('a'), ('b');
         CREATE POLICY items_shown ON items TO app USING (tag IN (SELECT tag FROM shown));"
    ));
    engines.agree(ROWS, None);
    engines.agree(HIDDEN_ROW, VIOLATION);
}

#[test]
fn a_column_added_after_a_savepoint_rolled_back_to_is_written_in_it() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN;
         SAVEPOINT s;
         ALTER TABLE items ADD COLUMN size INT;
         INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
         ROLLBACK TO s;
         INSERT INTO items VALUES (4, 'd', NULL);
         COMMIT;"
    ));
    engines.agree(ROWS, None);
    engines.agree(HIDDEN_ROW, VIOLATION);
}

#[test]
fn a_column_added_again_after_the_rollback_is_guarded() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN;
         ALTER TABLE items ADD COLUMN size INT;
         INSERT INTO items (id, tag, size) VALUES (1, 'a', 3);
         ROLLBACK;
         INSERT INTO items VALUES (4, 'd', NULL);
         ALTER TABLE items ADD COLUMN size INT;
         INSERT INTO items (id, tag, size) VALUES (5, 'e', 3);"
    ));
    engines.agree("INSERT INTO items VALUES (1, 'a', NULL, 7)", None);
    engines.agree("INSERT INTO items VALUES (3, 'hidden', NULL, 7)", VIOLATION);
}

#[test]
fn a_column_added_in_an_undone_block_beside_a_withheld_one_is_written_in_it() {
    let mut engines = guarded(
        "CREATE TABLE partial (id INT PRIMARY KEY, secret TEXT);
         GRANT SELECT (id), INSERT ON partial TO app;
         BEGIN;
         ALTER TABLE partial ADD COLUMN size INT;
         INSERT INTO partial (id, secret, size) VALUES (1, 'a', 3);
         ROLLBACK;",
    );
    engines.agree(ROWS, None);
    engines.agree("INSERT INTO partial (id, secret) VALUES (1, 'a')", None);
}

#[test]
fn a_table_declared_after_a_nested_rollback_leaves_nothing() {
    let fired = agreed(
        "CREATE SCHEMA \"Side\";
         SET search_path = public, \"Side\";
         BEGIN;
         CREATE TABLE outside (id INT PRIMARY KEY);
         SAVEPOINT s;
         CREATE TABLE inside (id INT PRIMARY KEY, outside INT REFERENCES outside (id));
         INSERT INTO inside VALUES (1, NULL);
         ROLLBACK TO s;
         CREATE TABLE later (id INT PRIMARY KEY, outside INT REFERENCES outside (id));
         INSERT INTO outside VALUES (1);
         INSERT INTO later VALUES (1, 1);
         ROLLBACK;
         CREATE TABLE last (id INT PRIMARY KEY);
         INSERT INTO last VALUES (1);
         INSERT INTO fired (entry) VALUES ('after');",
    );
    assert_eq!(fired, ["after"]);
}

#[test]
fn an_empty_search_path_is_restored_after_an_undone_block() {
    let fired = agreed(
        "SET search_path = '';
         BEGIN;
         CREATE TABLE public.extra (id INT PRIMARY KEY, amount INT);
         INSERT INTO public.extra (id, amount) VALUES (1, 2);
         ROLLBACK;
         CREATE TABLE public.extra (id INT PRIMARY KEY, note TEXT);
         INSERT INTO public.extra (id, note) VALUES (1, 'second');
         SET search_path = public;
         INSERT INTO fired (entry) SELECT note FROM extra;",
    );
    assert_eq!(fired, ["second"]);
}

#[test]
fn a_deferred_key_declared_in_an_undone_block_leaves_nothing() {
    let mut engines = guarded(&format!(
        "{GUARD}
         BEGIN;
         CREATE TABLE extra (id INT PRIMARY KEY,
             item INT REFERENCES items (id) DEFERRABLE INITIALLY DEFERRED);
         GRANT SELECT, INSERT, UPDATE, DELETE ON extra TO app;
         {REFERENCE}
         ROLLBACK;"
    ));
    engines.agree(ROWS, None);
}

#[test]
fn a_filling_trigger_undone_beside_a_stamp_leaves_the_stamp() {
    let batch = format!(
        "CREATE ROLE web;
         GRANT app TO web;
         CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);
         GRANT SELECT, INSERT, UPDATE, DELETE ON items TO app;
         {GUARD}
         CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.tag := 'stamped'; RETURN NEW; END $$;
         CREATE TRIGGER items_stamp BEFORE INSERT ON items
             FOR EACH ROW EXECUTE FUNCTION stamp();
         BEGIN;
         CREATE FUNCTION annotate() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.note := 'annotated'; RETURN NEW; END $$;
         CREATE TRIGGER items_annotate BEFORE INSERT ON items
             FOR EACH ROW EXECUTE FUNCTION annotate();
         ROLLBACK;"
    );
    let options = guarded_options().with_delivery_function("delivery_exempt");
    let mut engines = Engines::new(&batch, options);
    engines.deliver(false);
    engines.agree(ROWS, None);
}

#[test]
fn a_key_declared_in_an_undone_block_acts_in_it() {
    let fired = agreed(
        "CREATE TABLE orders (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY);
         CREATE FUNCTION remove_item() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN DELETE FROM items WHERE id = NEW.id; RETURN NEW; END $$;
         CREATE TRIGGER t_remove AFTER INSERT ON orders
             FOR EACH ROW EXECUTE FUNCTION remove_item();
         CREATE TRIGGER t_a AFTER DELETE ON items FOR EACH ROW EXECUTE FUNCTION a();
         CREATE TRIGGER t_b AFTER DELETE ON children FOR EACH ROW EXECUTE FUNCTION b();
         BEGIN;
         ALTER TABLE children ADD COLUMN item INT REFERENCES items (id) ON DELETE CASCADE;
         INSERT INTO children VALUES (1, 1);
         INSERT INTO orders VALUES (1);
         ROLLBACK;
         INSERT INTO orders VALUES (1);",
    );
    assert_eq!(fired, ["a"]);
}

#[test]
fn a_view_trigger_declared_in_an_undone_block_takes_its_write() {
    let fired = agreed(
        "BEGIN;
         CREATE VIEW doubled AS SELECT id, amount * 2 AS amount FROM items;
         CREATE FUNCTION halve() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO items VALUES (NEW.id, NEW.amount / 2); RETURN NEW; END $$;
         CREATE TRIGGER t_halve INSTEAD OF INSERT ON doubled
             FOR EACH ROW EXECUTE FUNCTION halve();
         INSERT INTO doubled VALUES (2, 8);
         ROLLBACK;
         INSERT INTO fired (entry) VALUES ('after');",
    );
    assert_eq!(fired, ["after"]);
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
