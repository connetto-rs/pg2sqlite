//! Parity for a `BEFORE` row trigger assigning `NEW` beside the table's other
//! triggers on its event. PostgreSQL fires each of them once per row, an
//! `AFTER` one with the row the assigning trigger returned as `NEW` and, on
//! `UPDATE`, the row before the write as `OLD`.

use diesel::{QueryResult, connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{Outcome, apply, fresh_database};

use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

mod schema {
    diesel::table! {
        items (id) {
            id -> Integer,
            tag -> Nullable<Text>,
            note -> Nullable<Text>,
            stamped -> Nullable<Text>,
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

const ITEMS: &str = "
CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT, stamped TEXT);
CREATE TABLE fired (seq SERIAL PRIMARY KEY, entry TEXT NOT NULL);
CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.stamped := coalesce(NEW.tag, '') || '*'; RETURN NEW; END $$;
";

/// `audit_<label>()`, which logs `label` with the `tag` and `stamped` of
/// `OLD` and `NEW`.
fn audit(label: &str) -> String {
    format!(
        "CREATE FUNCTION audit_{label}() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO fired (entry) VALUES ('{label} '
             || coalesce(OLD.tag, '-') || '>' || coalesce(NEW.tag, '-') || ' '
             || coalesce(OLD.stamped, '-') || '>' || coalesce(NEW.stamped, '-'));
           RETURN NEW;
         END $$;"
    )
}

const SEED: &str = "INSERT INTO items (id, tag, note) VALUES (1, 'a', 'n');";

/// Applies `batch` on both engines and answers the replica's statements to
/// run before each commit.
fn engines(batch: &str) -> (postgres_harness::ServerDatabase, SqliteConnection, Vec<String>) {
    let mut postgres = fresh_database();
    apply(postgres.connection(), batch)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the batch: {error}"));
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    let script = BothCatalogs::default()
        .sql(batch)
        .expect("parse")
        .translate_to_sql(&options)
        .expect("translate");
    let before_commit = script.before_commit.clone();
    let mut sqlite = crate::helpers::establish_connection();
    for statement in script.into_vec() {
        sqlite.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    (postgres, sqlite, before_commit)
}

/// Runs `writes` in one transaction and commits it, rolling back a failed
/// commit as PostgreSQL does.
fn transaction<C: SimpleConnection>(
    connection: &mut C,
    before_commit: &[String],
    writes: &str,
) -> QueryResult<()> {
    connection.batch_execute("BEGIN")?;
    let committed = connection.batch_execute(writes).and_then(|()| {
        before_commit.iter().try_for_each(|statement| connection.batch_execute(statement))?;
        connection.batch_execute("COMMIT")
    });
    if committed.is_err() {
        connection.batch_execute("ROLLBACK")?;
    }
    committed
}

/// Each transaction's outcome, then the log in firing order and the items.
macro_rules! observe {
    ($connection:expr, $before_commit:expr, $transactions:expr) => {{
        let mut outcomes: Vec<Outcome> = $transactions
            .iter()
            .map(|writes| Outcome::of(&transaction($connection, $before_commit, writes)))
            .collect();
        let entries: Vec<String> = fired::table
            .select(fired::entry)
            .order(fired::seq.asc())
            .load($connection)
            .expect("read fired");
        outcomes.push(Outcome::Rows(entries));
        let rows: Vec<(i32, Option<String>, Option<String>, Option<String>)> =
            items::table.order(items::id.asc()).load($connection).expect("read items");
        outcomes.push(Outcome::Rows(rows.into_iter().map(|row| format!("{row:?}")).collect()));
        outcomes
    }};
}

/// Asserts both engines agree on `transactions` after `batch`.
fn assert_agree(batch: &str, transactions: &[&str]) {
    let (mut postgres, mut sqlite, before_commit) = engines(batch);
    let expected = observe!(postgres.connection(), &[], transactions);
    let actual = observe!(&mut sqlite, &before_commit, transactions);
    assert_eq!(actual, expected, "the replica disagrees with PostgreSQL");
}

/// `ITEMS` with `audit_<label>()` for each of `labels`, then `triggers`.
fn schema(labels: &[&str], triggers: &str) -> String {
    let audits: String = labels.iter().map(|label| audit(label)).collect();
    format!("{ITEMS}{audits}{triggers}")
}

const STAMP: &str =
    "CREATE TRIGGER items_stamp BEFORE UPDATE ON items FOR EACH ROW EXECUTE FUNCTION stamp();";

const AUDIT_AFTER: &str =
    "CREATE TRIGGER items_audit AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION audit_after();";

#[test]
fn a_shadowed_rowid_preserves_trigger_frames() {
    let batch = schema(
        &["after"],
        &format!(
            "CREATE TRIGGER items_stamp BEFORE UPDATE OF tag ON items
                 FOR EACH ROW EXECUTE FUNCTION stamp();
             {AUDIT_AFTER}"
        ),
    )
    .replace("id INT PRIMARY KEY", "id INT PRIMARY KEY, rowid TEXT DEFAULT 'shadow'");
    assert_agree(
        &batch,
        &[
            "INSERT INTO items (id, tag) VALUES (1, 'a'), (2, 'b');",
            "UPDATE items SET tag = tag || '2';",
            "UPDATE items SET note = 'unchanged';",
        ],
    );
}

#[test]
fn named_column_triggers_follow_the_written_columns() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "a_stamp_on_named_columns_leaves_other_updates_alone",
            &schema(
                &["after"],
                &format!(
                    "CREATE TRIGGER items_stamp BEFORE UPDATE OF tag ON items
                     FOR EACH ROW EXECUTE FUNCTION stamp();
                 {AUDIT_AFTER}"
                ),
            ),
            &[
                SEED,
                "UPDATE items SET tag = 'b' WHERE id = 1;",
                "UPDATE items SET note = 'm' WHERE id = 1;",
                "UPDATE items SET tag = tag WHERE id = 1;",
            ],
        ),
        (
            "an_after_trigger_on_named_columns_fires_once_when_named",
            &schema(
                &["note"],
                &format!(
                    "{STAMP}
                 CREATE TRIGGER items_note AFTER UPDATE OF note ON items
                     FOR EACH ROW EXECUTE FUNCTION audit_note();"
                ),
            ),
            &[
                SEED,
                "UPDATE items SET tag = 'b' WHERE id = 1;",
                "UPDATE items SET note = 'm', tag = 'c' WHERE id = 1;",
            ],
        ),
        (
            "after_triggers_on_different_columns_share_their_event",
            &schema(
                &["tag", "note"],
                "CREATE TRIGGER items_tag AFTER UPDATE OF tag ON items
                 FOR EACH ROW EXECUTE FUNCTION audit_tag();
             CREATE TRIGGER items_note AFTER UPDATE OF note ON items
                 FOR EACH ROW EXECUTE FUNCTION audit_note();",
            ),
            &[
                SEED,
                "UPDATE items SET tag = 'b' WHERE id = 1;",
                "UPDATE items SET note = 'm' WHERE id = 1;",
                "UPDATE items SET tag = 'c', note = 'o' WHERE id = 1;",
            ],
        ),
    ];
    for (case_name, schema, transactions) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_agree(schema, transactions);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}

#[test]
fn trigger_conditions_observe_the_row_at_firing_time() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "a_when_reading_the_stamped_field_sees_the_stamp",
            &schema(
                &["changed"],
                &format!(
                    "{STAMP}
                 CREATE TRIGGER items_changed AFTER UPDATE ON items FOR EACH ROW
                     WHEN (OLD.stamped IS DISTINCT FROM NEW.stamped)
                     EXECUTE FUNCTION audit_changed();"
                ),
            ),
            &[
                SEED,
                "UPDATE items SET tag = 'b' WHERE id = 1;",
                "UPDATE items SET note = 'm' WHERE id = 1;",
            ],
        ),
        (
            "a_stamp_its_when_skips_leaves_the_caller_row",
            &schema(
                &["after"],
                &format!(
                    "CREATE TRIGGER items_stamp BEFORE UPDATE ON items FOR EACH ROW
                     WHEN (NEW.tag IS DISTINCT FROM 'plain') EXECUTE FUNCTION stamp();
                 {AUDIT_AFTER}"
                ),
            ),
            &[
                SEED,
                "UPDATE items SET tag = 'plain' WHERE id = 1;",
                "UPDATE items SET tag = 'b' WHERE id = 1;",
            ],
        ),
    ];
    for (case_name, schema, transactions) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_agree(schema, transactions);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}

/// Several `AFTER` triggers fire once each, in name order.
#[test]
fn several_after_triggers_fire_once_each_in_name_order() {
    assert_agree(
        &schema(
            &["one", "two"],
            &format!(
                "{STAMP}
                 CREATE TRIGGER items_two AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION audit_two();
                 CREATE TRIGGER items_one AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION audit_one();"
            ),
        ),
        &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
    );
}

/// A deferred constraint trigger queues one firing, with the stamped row.
#[test]
fn a_deferred_trigger_queues_the_stamped_row_once() {
    assert_agree(
        &schema(
            &["deferred"],
            &format!(
                "{STAMP}
                 CREATE CONSTRAINT TRIGGER items_deferred AFTER UPDATE ON items
                     DEFERRABLE INITIALLY DEFERRED
                     FOR EACH ROW EXECUTE FUNCTION audit_deferred();"
            ),
        ),
        &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
    );
}

#[test]
fn dropping_a_trigger_keeps_its_companion_active() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "dropping_the_after_trigger_keeps_the_stamp",
            &schema(&["after"], &format!("{STAMP}{AUDIT_AFTER}DROP TRIGGER items_audit ON items;")),
            &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
        ),
        (
            "dropping_an_insert_or_update_stamp_beside_an_audit",
            &schema(
                &["after"],
                &format!("{STAMP_BOTH}{AUDIT_BOTH}DROP TRIGGER items_stamp ON items;"),
            ),
            &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
        ),
    ];
    for (case_name, schema, transactions) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_agree(schema, transactions);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}

/// A stamp replaced onto another function is the one the `AFTER` trigger
/// sees.
#[test]
fn a_replaced_stamp_is_the_one_the_after_trigger_sees() {
    assert_agree(
        &schema(
            &["after"],
            &format!(
                "{STAMP}{AUDIT_AFTER}
                 CREATE FUNCTION stamp_twice() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN NEW.stamped := coalesce(NEW.tag, '') || '**'; RETURN NEW; END $$;
                 CREATE OR REPLACE TRIGGER items_stamp BEFORE UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION stamp_twice();"
            ),
        ),
        &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
    );
}

/// A row a `BEFORE` trigger skips leaves no trace on the next update.
#[test]
fn a_skipped_row_leaves_nothing_for_the_next_update() {
    assert_agree(
        &schema(
            &["note"],
            &format!(
                "CREATE FUNCTION skip_marked() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN IF NEW.tag = 'skip' THEN RETURN NULL; END IF; RETURN NEW; END $$;
                 CREATE TRIGGER items_skip BEFORE UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION skip_marked();
                 {STAMP}
                 CREATE TRIGGER items_note AFTER UPDATE OF note ON items
                     FOR EACH ROW EXECUTE FUNCTION audit_note();"
            ),
        ),
        &[
            SEED,
            "UPDATE items SET tag = 'skip', note = 'm' WHERE id = 1;",
            "UPDATE items SET tag = 'b' WHERE id = 1;",
        ],
    );
}

/// An `AFTER` trigger updating its own row runs the nested update's triggers
/// inside it, and the triggers after it still see the outer write.
#[test]
fn an_after_trigger_updating_its_own_row_nests() {
    assert_agree(
        &schema(
            &["a", "z"],
            &format!(
                "{STAMP}
                 CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN UPDATE items SET note = 'bumped', tag = NEW.tag || '+' WHERE id = NEW.id;
                 RETURN NULL; END $$;
                 CREATE TRIGGER items_a AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION audit_a();
                 CREATE TRIGGER items_m AFTER UPDATE OF note ON items FOR EACH ROW
                     WHEN (NEW.note = 'bump') EXECUTE FUNCTION bump();
                 CREATE TRIGGER items_z AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION audit_z();"
            ),
        ),
        &[SEED, "UPDATE items SET note = 'bump', tag = 'b' WHERE id = 1;"],
    );
}

/// A stamp and an audit firing on `INSERT OR UPDATE` each fire once per
/// write, the audit with the stamped row.
#[test]
fn an_insert_or_update_audit_sees_every_stamped_write_once() {
    assert_agree(
        &schema(
            &["after"],
            "CREATE TRIGGER items_stamp BEFORE INSERT OR UPDATE ON items
                 FOR EACH ROW EXECUTE FUNCTION stamp();
             CREATE TRIGGER items_audit AFTER INSERT OR UPDATE ON items
                 FOR EACH ROW EXECUTE FUNCTION audit_after();",
        ),
        &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
    );
}

/// An upsert taking its update branch fires the update triggers with the
/// stamped row, and its insert branch fires the insert triggers.
#[test]
fn an_upsert_fires_the_triggers_of_the_branch_it_takes() {
    assert_agree(
        &schema(
            &["inserted", "updated"],
            "CREATE TRIGGER items_stamp BEFORE INSERT OR UPDATE ON items
                 FOR EACH ROW EXECUTE FUNCTION stamp();
             CREATE TRIGGER items_inserted AFTER INSERT ON items
                 FOR EACH ROW EXECUTE FUNCTION audit_inserted();
             CREATE TRIGGER items_updated AFTER UPDATE ON items
                 FOR EACH ROW EXECUTE FUNCTION audit_updated();",
        ),
        &[
            SEED,
            "INSERT INTO items (id, tag) VALUES (1, 'c') ON CONFLICT (id) DO UPDATE SET tag = 'd';",
            "INSERT INTO items (id, tag) VALUES (2, 'e') ON CONFLICT (id) DO UPDATE SET tag = 'f';",
        ],
    );
}

const STAMP_BOTH: &str = "CREATE TRIGGER items_stamp BEFORE INSERT OR UPDATE ON items
                              FOR EACH ROW EXECUTE FUNCTION stamp();";

const AUDIT_BOTH: &str = "CREATE TRIGGER items_audit AFTER INSERT OR UPDATE ON items
                              FOR EACH ROW EXECUTE FUNCTION audit_after();";

/// A stamp beside an audit replaced to fire on `UPDATE` alone leaves the
/// audit reading the caller's inserted row.
#[test]
fn a_stamp_beside_an_audit_replaced_onto_update_alone() {
    assert_agree(
        &schema(
            &["after"],
            &format!(
                "{STAMP_BOTH}{AUDIT_BOTH}
                 CREATE OR REPLACE TRIGGER items_stamp BEFORE UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION stamp();"
            ),
        ),
        &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
    );
}

/// An audit replaced to fire on `UPDATE` alone leaves the stamp and another
/// audit sharing the insert.
#[test]
fn an_audit_replaced_onto_update_alone_beside_a_stamp_and_another_audit() {
    assert_agree(
        &schema(
            &["after"],
            &format!(
                "{STAMP_BOTH}{AUDIT_BOTH}
                 CREATE TRIGGER items_audit_again AFTER INSERT OR UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION audit_after();
                 CREATE OR REPLACE TRIGGER items_audit_again AFTER UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION audit_after();"
            ),
        ),
        &[SEED, "UPDATE items SET tag = 'b' WHERE id = 1;"],
    );
}

/// The keys into one table share the decision that the row moved. A trigger
/// updating the row before they run decides for its own write alone.
#[test]
fn cascades_beside_a_trigger_updating_its_own_row_follow_each_write() {
    let referencing = ["one", "two"]
        .iter()
        .map(|table| {
            format!(
                "CREATE TABLE {table} (id INT PRIMARY KEY, item INT REFERENCES items (id)
                     ON UPDATE CASCADE);
                 CREATE TRIGGER {table}_moved AFTER UPDATE ON {table}
                     FOR EACH ROW EXECUTE FUNCTION moved();"
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let batch = schema(
        &[],
        &format!(
            "CREATE FUNCTION moved() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO fired (entry) VALUES (
                 TG_TABLE_NAME || ' ' || OLD.item || '>' || NEW.item);
             RETURN NULL; END $$;
             {referencing}
             CREATE TABLE unit_marks (id INT PRIMARY KEY, item INT, mark TEXT,
                 FOREIGN KEY (item, mark) REFERENCES items (id, stamped) ON UPDATE CASCADE);
             CREATE FUNCTION marked() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO fired (entry) VALUES ('mark ' || NEW.item || NEW.mark);
             RETURN NULL; END $$;
             CREATE TRIGGER marks_moved AFTER UPDATE ON unit_marks
                 FOR EACH ROW EXECUTE FUNCTION marked();
             {STAMP}
             CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN UPDATE items SET note = 'bumped' WHERE id = NEW.id; RETURN NULL; END $$;
             CREATE TRIGGER \"Bump\" AFTER UPDATE ON items FOR EACH ROW
                 WHEN (NEW.note = 'bump') EXECUTE FUNCTION bump();"
        ),
    )
    .replace("stamped TEXT);", "stamped TEXT, UNIQUE (id, stamped));");
    assert_agree(
        &batch,
        &[
            "INSERT INTO items (id, tag, stamped) VALUES (1, 'a', 'a*'), (2, 'b', 'b*');
             INSERT INTO one VALUES (1, 1), (2, 2); INSERT INTO two VALUES (1, 1);
             INSERT INTO unit_marks VALUES (1, 1, 'a*'), (2, 2, 'b*');",
            "UPDATE items SET id = 3, note = 'bump' WHERE id = 1;",
            "UPDATE items SET tag = 'c', note = 'bump' WHERE id = 3;",
            "UPDATE items SET note = 'still';",
            "UPDATE items SET id = id + 10, tag = 'd';",
        ],
    );
}
