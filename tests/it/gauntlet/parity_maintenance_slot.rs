//! Parity for a row trigger assigning `NEW` that shares its table, timing
//! and event with other row triggers. The replica runs it as an `AFTER`
//! trigger updating the row, after the others whatever their names, which
//! keeps PostgreSQL's outcome when none of the others reads what it assigns
//! or writes what it reads.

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
        labels (id) {
            id -> Integer,
            label -> Text,
            shout -> Nullable<Text>,
        }
    }
    diesel::table! {
        fired (seq) {
            seq -> Integer,
            marker -> Text,
        }
    }
}

use schema::{fired, labels};

const LABELS: &str = "
CREATE TABLE labels (id INT PRIMARY KEY, label TEXT NOT NULL, shout TEXT);
CREATE TABLE fired (seq SERIAL PRIMARY KEY, marker TEXT NOT NULL);
CREATE FUNCTION shout_label() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN NEW.shout := NEW.label || '!'; RETURN NEW; END
$$;
CREATE FUNCTION log_label() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO fired (marker) VALUES (TG_OP || ' ' || NEW.id || ' ' || NEW.label);
  IF NEW.label = 'skip' THEN RETURN NULL; END IF;
  RETURN NEW;
END
$$;
CREATE FUNCTION peek_shout() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN INSERT INTO fired (marker) VALUES ('peek ' || coalesce(NEW.shout, 'none')); RETURN NEW; END
$$;
CREATE TRIGGER labels_b_log BEFORE INSERT ON labels FOR EACH ROW EXECUTE FUNCTION log_label();
CREATE TRIGGER labels_a_shout BEFORE INSERT ON labels FOR EACH ROW EXECUTE FUNCTION shout_label();
CREATE TRIGGER labels_0_peek BEFORE INSERT ON labels FOR EACH ROW EXECUTE FUNCTION peek_shout();
";

#[derive(Debug)]
enum Step {
    Label { id: i32, label: &'static str },
    Relabel { id: i32, label: &'static str },
    Remove { id: i32 },
    ReadLabels,
}

macro_rules! run_step {
    ($name:ident, $conn:ty) => {
        fn $name(connection: &mut $conn, step: &Step) -> Outcome {
            match *step {
                Step::Label { id, label } => {
                    Outcome::of(
                        &diesel::insert_into(labels::table)
                            .values((labels::id.eq(id), labels::label.eq(label)))
                            .execute(connection),
                    )
                }
                Step::Relabel { id, label } => {
                    Outcome::of(
                        &diesel::update(labels::table.find(id))
                            .set(labels::label.eq(label))
                            .execute(connection),
                    )
                }
                Step::Remove { id } => {
                    Outcome::of(&diesel::delete(labels::table.find(id)).execute(connection))
                }
                Step::ReadLabels => {
                    let rows: Vec<(i32, String, Option<String>)> = labels::table
                        .select((labels::id, labels::label, labels::shout))
                        .order(labels::id.asc())
                        .load(connection)
                        .expect("read labels");
                    let markers: Vec<String> = fired::table
                        .select(fired::marker)
                        .order(fired::seq.asc())
                        .load(connection)
                        .expect("read fired");
                    Outcome::Rows(
                        rows.into_iter().map(|row| format!("{row:?}")).chain(markers).collect(),
                    )
                }
            }
        }
    };
}

run_step!(run_postgres, PgConnection);
run_step!(run_sqlite, SqliteConnection);

fn assert_agree(source: &str, steps: &[Step]) {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), source)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
    let mut sqlite = establish_connection();
    let translated = BothCatalogs::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    for statement in &translated {
        // Translated DDL has no typed form.
        diesel::sql_query(statement.as_str())
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("DDL failed: {error}\n{statement}"));
    }
    for step in steps {
        let expected = run_postgres(postgres.connection(), step);
        let actual = run_sqlite(&mut sqlite, step);
        assert_eq!(actual, expected, "the engines disagree on {step:?}");
    }
}

/// One function logging each event in a branch of its own, the branches
/// assigning what the statement after them reads.
const BY_EVENT: &str = "
CREATE TABLE labels (id INT PRIMARY KEY, label TEXT NOT NULL, shout TEXT);
CREATE TABLE fired (seq SERIAL PRIMARY KEY, marker TEXT NOT NULL);
CREATE FUNCTION log_event() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
  kind TEXT := 'none';
BEGIN
  IF TG_OP = 'INSERT' THEN
    INSERT INTO fired (marker) VALUES ('added ' || NEW.label);
    kind := 'new';
  ELSIF TG_OP = 'UPDATE' AND NEW.label IS DISTINCT FROM OLD.label THEN
    INSERT INTO fired (marker) VALUES ('renamed ' || OLD.label);
    kind := 'moved';
  ELSIF TG_OP = 'UPDATE' THEN
    INSERT INTO fired (marker) VALUES ('kept ' || OLD.label);
    kind := 'same';
  ELSE
    INSERT INTO fired (marker) VALUES ('removed ' || OLD.label);
    kind := 'gone';
  END IF;
  INSERT INTO fired (marker) VALUES ('kind ' || kind);
  RETURN NULL;
END
$$;
CREATE TRIGGER labels_log AFTER INSERT OR UPDATE OR DELETE ON labels
  FOR EACH ROW EXECUTE FUNCTION log_event();
";

#[test]
fn each_event_runs_its_own_branch() {
    assert_agree(
        BY_EVENT,
        &[
            Step::Label { id: 1, label: "one" },
            Step::Relabel { id: 1, label: "uno" },
            Step::Relabel { id: 1, label: "uno" },
            Step::Remove { id: 1 },
            Step::ReadLabels,
        ],
    );
}

#[test]
fn a_trigger_holds_no_branch_of_another_event() {
    let translated = BothCatalogs::default()
        .sql(BY_EVENT)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let markers = ["added ", "renamed ", "kept ", "removed "];
    for (event, held) in [
        ("AFTER INSERT", &["added "][..]),
        ("AFTER UPDATE", &["renamed ", "kept "]),
        ("AFTER DELETE", &["removed "]),
    ] {
        let trigger = translated
            .iter()
            .find(|statement| statement.starts_with("CREATE TRIGGER") && statement.contains(event))
            .unwrap_or_else(|| panic!("no {event} trigger"));
        let found: Vec<&str> =
            markers.into_iter().filter(|marker| trigger.contains(marker)).collect();
        assert_eq!(found, held, "{trigger}");
    }
}

#[test]
fn a_maintenance_trigger_reading_no_table_shares_with_a_writer() {
    assert_agree(
        LABELS,
        &[
            Step::Label { id: 1, label: "one" },
            Step::Label { id: 2, label: "skip" },
            Step::Relabel { id: 1, label: "uno" },
            Step::Relabel { id: 1, label: "skip" },
            Step::ReadLabels,
        ],
    );
}
