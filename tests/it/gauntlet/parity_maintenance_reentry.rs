//! Parity for row triggers assigning `NEW`, which the replica runs as `AFTER`
//! triggers whose `UPDATE` writes the assigned values over the row. That
//! `UPDATE` must not fire the table's maintenance triggers again, whatever the
//! trigger reads and whatever the caller wrote, must fire none of its
//! `UPDATE` triggers for an `INSERT`, and answers to the row-security
//! policies PostgreSQL holds the row the trigger returns to.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::Outcome;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, postgres as postgres_harness},
};

mod schema {
    diesel::table! {
        items (id) {
            id -> Integer,
            tag -> Nullable<Text>,
            note -> Nullable<Text>,
        }
    }
    diesel::table! {
        fired (id) {
            id -> Integer,
            kind -> Text,
        }
    }
}

use schema::{fired, items};

#[derive(Insertable)]
#[diesel(table_name = items)]
struct NewItem {
    id: i32,
    tag: Option<&'static str>,
    note: Option<&'static str>,
}

/// The columns an update sets, leaving out the ones that are `None`.
#[derive(AsChangeset, Debug)]
#[diesel(table_name = items)]
struct Change {
    tag: Option<&'static str>,
    note: Option<&'static str>,
}

#[derive(Debug)]
enum Step {
    Insert {
        id: i32,
        tag: &'static str,
        note: Option<&'static str>,
    },
    Update {
        id: i32,
        change: Change,
    },
    /// Moves row `id` to the key `to` and sets its `tag`.
    Read,
    /// Reads the labels the recording triggers logged, in firing order.
    Fired,
    /// Acts as `app` from here on, which the row-security policies hold where
    /// they spare the table owner. The replica has no roles, and its policies
    /// hold every caller.
    ActAsApp,
}

/// Sets `tag` on row `id`.
const fn set_tag(id: i32, tag: &'static str) -> Step {
    Step::Update { id, change: Change { tag: Some(tag), note: None } }
}

macro_rules! run_step {
    ($name:ident, $conn:ty, $act_as_app:expr) => {
        fn $name(connection: &mut $conn, step: &Step) -> Outcome {
            match step {
                Step::Insert { id, tag, note } => {
                    Outcome::of(
                        &diesel::insert_into(items::table)
                            .values(&NewItem { id: *id, tag: Some(tag), note: *note })
                            .execute(connection),
                    )
                }
                Step::Update { id, change } => {
                    Outcome::of(
                        &diesel::update(items::table.find(*id)).set(change).execute(connection),
                    )
                }

                Step::Read => {
                    let rows: Vec<(i32, Option<String>, Option<String>)> = items::table
                        .select((items::id, items::tag, items::note))
                        .order(items::id.asc())
                        .load(connection)
                        .expect("read items");
                    Outcome::Rows(rows.into_iter().map(|row| format!("{row:?}")).collect())
                }
                Step::Fired => {
                    let kinds: Vec<String> = fired::table
                        .select(fired::kind)
                        .order(fired::id.asc())
                        .load(connection)
                        .expect("read fired");
                    Outcome::Rows(kinds)
                }
                Step::ActAsApp => $act_as_app(connection),
            }
        }
    };
}

/// Grants `app` the writes the steps make and switches the session to it.
fn act_as_app_on_postgres(connection: &mut PgConnection) -> Outcome {
    postgres_harness::apply(connection, "GRANT SELECT, INSERT, UPDATE ON items TO app")
        .expect("grant to app");
    postgres_harness::apply(connection, "SET ROLE app").expect("act as app");
    Outcome::Accepted
}

run_step!(run_postgres, PgConnection, act_as_app_on_postgres);
run_step!(run_sqlite, SqliteConnection, |_: &mut SqliteConnection| Outcome::Accepted);

fn execute_ddl(connection: &mut SqliteConnection, statements: &[String]) {
    for statement in statements {
        // Translated DDL has no typed form.
        diesel::sql_query(statement.as_str())
            .execute(connection)
            .unwrap_or_else(|error| panic!("DDL failed: {error}\n{statement}"));
    }
}

/// Both engines with `batch` applied.
fn engines(batch: &str) -> (postgres_harness::ServerDatabase, SqliteConnection) {
    let mut postgres = postgres_harness::fresh_database();
    let mut sqlite = establish_connection();
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    postgres_harness::apply(postgres.connection(), batch)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the batch: {error}"));
    let translated = BothCatalogs::default().sql(batch).expect("parse").translate_to_sql(&options);
    execute_ddl(&mut sqlite, &translated.expect("translate").into_vec());
    (postgres, sqlite)
}

fn assert_agree(batch: &str, steps: &[Step]) {
    let (mut postgres, mut sqlite) = engines(batch);
    for step in steps {
        let expected = run_postgres(postgres.connection(), step);
        let actual = run_sqlite(&mut sqlite, step);
        assert_eq!(actual, expected, "the engines disagree on {step:?}");
    }
}

/// A `BEFORE UPDATE` trigger on `items` running `body`, a block of `NEW`
/// assignments.
fn update_trigger(key: &str, body: &str) -> String {
    format!(
        "CREATE TABLE items (id {key} PRIMARY KEY, tag TEXT, note TEXT);
         CREATE FUNCTION maintain() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {body} RETURN NEW; END $$;
         CREATE TRIGGER items_maintain BEFORE UPDATE ON items
             FOR EACH ROW EXECUTE FUNCTION maintain();"
    )
}

#[test]
fn a_shadowed_rowid_preserves_maintenance_identity() {
    for columns in ["rowid TEXT DEFAULT 'shadow'", "rowid TEXT, _rowid_ TEXT"] {
        assert_agree(
            &format!(
                "CREATE TABLE items (id INT PRIMARY KEY, {columns}, tag TEXT, note TEXT);
                 CREATE FUNCTION maintain() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN NEW.tag := NEW.tag || '!'; RETURN NEW; END $$;
                 CREATE TRIGGER items_maintain BEFORE INSERT OR UPDATE ON items
                     FOR EACH ROW EXECUTE FUNCTION maintain();"
            ),
            &[
                Step::Insert { id: 1, tag: "a", note: None },
                Step::Read,
                set_tag(1, "b"),
                Step::Read,
            ],
        );
    }
}

#[test]
fn maintenance_without_an_accessible_row_identity_is_refused() {
    let batch = "CREATE TABLE items (rowid TEXT, _rowid_ TEXT, oid TEXT, tag TEXT);
                 CREATE FUNCTION maintain() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN NEW.tag := NEW.tag || '!'; RETURN NEW; END $$;
                 CREATE TRIGGER items_maintain BEFORE INSERT ON items
                     FOR EACH ROW EXECUTE FUNCTION maintain();";
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), batch).expect("PostgreSQL accepts the table");
    let error = BothCatalogs::default()
        .sql(batch)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("maintenance requires a row identity");
    assert!(error.to_string().contains("unshadowed SQLite row identity"), "{error}");
}

#[test]
fn assignments_run_once_on_the_callers_row() {
    let cases: &[(&str, &str, &[Step])] = &[
        (
            "a_value_read_from_old_is_kept",
            &update_trigger("INT", "NEW.tag := OLD.tag;"),
            &[Step::Insert { id: 1, tag: "A", note: None }, set_tag(1, "B"), Step::Read],
        ),
        (
            "a_value_computed_from_new_runs_on_the_written_value",
            &update_trigger("INT", "NEW.tag := NEW.tag || '!';"),
            &[
                Step::Insert { id: 1, tag: "x", note: None },
                set_tag(1, "x!"),
                Step::Read,
                set_tag(1, "y"),
                Step::Read,
            ],
        ),
        (
            "an_assignment_the_write_already_equals_runs",
            &update_trigger("INT", "NEW.tag := 'fixed'; NEW.note := NEW.note || '!';"),
            &[
                Step::Insert { id: 1, tag: "fixed", note: Some("a") },
                Step::Update { id: 1, change: Change { tag: Some("fixed"), note: Some("b") } },
                Step::Read,
            ],
        ),
    ];
    for (case_name, schema, steps) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_agree(schema, steps);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}

/// `items` under the `UPDATE` policy `clauses`, with a trigger firing
/// `BEFORE` `events` that appends `*` to `tag`.
fn policed_trigger(clauses: &str, events: &str) -> String {
    format!(
        "CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         CREATE POLICY items_select ON items FOR SELECT USING (true);
         CREATE POLICY items_insert ON items FOR INSERT WITH CHECK (true);
         CREATE POLICY items_update ON items FOR UPDATE {clauses};
         CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.tag := NEW.tag || '*'; RETURN NEW; END $$;
         CREATE TRIGGER items_stamp BEFORE {events} ON items
             FOR EACH ROW EXECUTE FUNCTION stamp();"
    )
}

/// The row a `BEFORE UPDATE` trigger returns answers to `WITH CHECK`, which
/// refuses what the trigger appends although it admits what the caller wrote.
#[test]
fn the_row_an_update_trigger_returns_answers_to_with_check() {
    assert_agree(
        &policed_trigger("USING (true) WITH CHECK (tag NOT LIKE '%*')", "INSERT OR UPDATE"),
        &[
            Step::ActAsApp,
            Step::Insert { id: 1, tag: "a", note: None },
            Step::Read,
            set_tag(1, "b"),
            Step::Read,
        ],
    );
}

const RECORDERS: &str = "
CREATE TABLE fired (id SERIAL PRIMARY KEY, kind TEXT NOT NULL);
CREATE FUNCTION record_one() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN INSERT INTO fired (kind) VALUES ('one'); RETURN NEW; END $$;
CREATE FUNCTION record_two() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN INSERT INTO fired (kind) VALUES ('two'); RETURN NULL; END $$;
";

const ITEMS: &str = "CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);";

const STAMP_ON_INSERT: &str = "
CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.tag := NEW.tag || '*'; RETURN NEW; END $$;
CREATE TRIGGER items_stamp BEFORE INSERT ON items FOR EACH ROW EXECUTE FUNCTION stamp();
";

const RECORD_ON_UPDATE: &str = "
CREATE TRIGGER items_one BEFORE UPDATE ON items FOR EACH ROW EXECUTE FUNCTION record_one();
CREATE TRIGGER items_two AFTER UPDATE ON items FOR EACH ROW EXECUTE FUNCTION record_two();
";

/// An insert, then the caller's own update of the same row, which fires the
/// `UPDATE` triggers once.
fn insert_then_update() -> [Step; 5] {
    [
        Step::Insert { id: 1, tag: "a", note: None },
        Step::Fired,
        set_tag(1, "b"),
        Step::Fired,
        Step::Read,
    ]
}

/// The write of what a `BEFORE INSERT` trigger assigned fires neither the
/// `BEFORE` nor the `AFTER UPDATE` triggers of the table.
#[test]
fn an_insert_fires_no_update_trigger() {
    assert_agree(
        &format!("{RECORDERS}{ITEMS}{STAMP_ON_INSERT}{RECORD_ON_UPDATE}"),
        &insert_then_update(),
    );
}
