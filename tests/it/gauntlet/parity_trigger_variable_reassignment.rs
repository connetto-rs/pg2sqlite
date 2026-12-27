//! Parity for PL/pgSQL variables a trigger body assigns again: a value
//! computed from a variable keeps what the variable held at the assignment.
//!
//! Each fixture fires its trigger with the same writes on both engines and
//! compares what it left in `log`.

use diesel::{prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::Outcome;

use super::harness::execute_ddl;
use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, postgres as postgres_harness},
};

mod schema {
    diesel::table! {
        items (id) {
            id -> Integer,
            val -> Nullable<Integer>,
        }
    }
    diesel::table! {
        log (seq) {
            seq -> Integer,
            id -> Integer,
            branch -> Text,
        }
    }
}

const TABLES: &str = "
CREATE TABLE items (id INT PRIMARY KEY, val INT);
CREATE TABLE log (seq SERIAL PRIMARY KEY, id INT NOT NULL, branch TEXT NOT NULL);
";

/// The trigger function `name` with `declarations` and `statements`, fired
/// after every update of `items`.
fn trigger(name: &str, declarations: &str, statements: &str) -> String {
    format!(
        "
CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
{declarations}
BEGIN
{statements}
    RETURN NEW;
END $$;
CREATE TRIGGER items_{name} AFTER UPDATE ON items
    FOR EACH ROW EXECUTE FUNCTION {name}();
"
    )
}

#[derive(Debug)]
enum Step {
    Insert { id: i32, val: i32 },
    Update { id: i32, val: i32 },
    ReadLog,
}

macro_rules! runner {
    ($name:ident, $connection:ty $(, $access:ident)?) => {
        struct $name {
            connection: $connection,
        }
        impl $name {
            fn step(&mut self, step: &Step) -> Outcome {
                use self::schema::{items, log};
                match step {
                    Step::Insert { id, val } => {
                        Outcome::of(
                            &diesel::insert_into(items::table)
                                .values((items::id.eq(*id), items::val.eq(*val)))
                                .execute((&mut self.connection)$(.$access())?),
                        )
                    }
                    Step::Update { id, val } => {
                        Outcome::of(
                            &diesel::update(items::table.filter(items::id.eq(*id)))
                                .set(items::val.eq(*val))
                                .execute((&mut self.connection)$(.$access())?),
                        )
                    }
                    Step::ReadLog => {
                        let rows: Vec<(i32, String)> = log::table
                            .select((log::id, log::branch))
                            .order(log::seq.asc())
                            .load((&mut self.connection)$(.$access())?)
                            .expect("read log");
                        Outcome::Rows(
                            rows.into_iter().map(|(id, branch)| format!("{id}:{branch}")).collect(),
                        )
                    }
                }
            }
        }
    };
}

runner!(PostgresRunner, postgres_harness::ServerDatabase, connection);
runner!(SqliteRunner, SqliteConnection);

/// Fires `triggers` with one row that grows and one that shrinks, and asserts
/// both engines accept the same writes and log the same rows.
fn assert_parity(triggers: &str) {
    let fixture = format!("{TABLES}{triggers}");
    let mut postgres = PostgresRunner {
        connection: {
            let mut connection = postgres_harness::fresh_database();
            postgres_harness::apply(connection.connection(), &fixture)
                .expect("apply fixture to PostgreSQL");
            connection
        },
    };
    let translated = BothCatalogs::default()
        .sql(&fixture)
        .expect("parse fixture")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate fixture")
        .into_vec();
    let mut sqlite = SqliteRunner {
        connection: {
            let mut connection = establish_connection();
            execute_ddl(&mut connection, &translated);
            connection
        },
    };
    for step in [
        Step::Insert { id: 1, val: 5 },
        Step::Insert { id: 2, val: 5 },
        Step::Update { id: 1, val: 9 },
        Step::Update { id: 2, val: 1 },
        Step::ReadLog,
    ] {
        let expected = postgres.step(&step);
        let actual = sqlite.step(&step);
        assert_eq!(actual, expected, "the engines disagree on {step:?}");
    }
}

/// What an `IF` chose by a variable its branch assigns is chosen by the
/// value the variable held when the `IF` tested it, and an `ELSIF` reads a
/// value computed from the variable before the earlier branch assigned it.
#[test]
fn a_branch_assigning_its_condition_variable_keeps_its_choice() {
    assert_parity(&trigger(
        "clamped",
        "x INT := NEW.val; doubled INT := x * 2; tag TEXT := 'small';",
        "    IF x > 6 THEN
        x := 6;
        tag := 'clamped';
    ELSIF doubled > 1 THEN
        x := x - 1;
        tag := 'trimmed';
    END IF;
    INSERT INTO log (id, branch) VALUES (x, tag);
    INSERT INTO log (id, branch) VALUES (doubled, 'doubled');",
    ));
}

/// A branch assigning nothing leaves a variable the `ELSE` assigns as it was
/// before the `IF`.
#[test]
fn a_branch_assigning_nothing_keeps_what_the_else_replaces() {
    assert_parity(&trigger(
        "sized",
        "kind TEXT := 'none';",
        "    IF NEW.val < 0 THEN
        kind := 'negative';
    ELSIF NEW.val > 6 THEN
        INSERT INTO log (id, branch) VALUES (NEW.id, 'untouched');
    ELSE
        kind := 'small';
    END IF;
    INSERT INTO log (id, branch) VALUES (NEW.id, kind);",
    ));
}

/// The branch that runs is the first whose condition holds, so an `ELSIF`
/// that holds as well assigns nothing, whether the branch that ran leaves the
/// variable alone or assigns the value it already held.
#[test]
fn a_later_branch_that_holds_too_assigns_nothing() {
    assert_parity(&trigger(
        "ranked",
        "kind TEXT := 'none'; again TEXT := 'none';",
        "    IF NEW.val > 6 THEN
        again := 'none';
    ELSIF NEW.val > 0 THEN
        kind := 'positive';
        again := 'positive';
    END IF;
    INSERT INTO log (id, branch) VALUES (NEW.id, kind);
    INSERT INTO log (id, branch) VALUES (NEW.id, again);",
    ));
}

/// A row variable keeps its row, or its lack of one, through a branch
/// assigning it nothing.
#[test]
fn a_branch_assigning_nothing_keeps_a_row() {
    assert_parity(&trigger(
        "picked",
        "chosen items%ROWTYPE; unset items%ROWTYPE;",
        "    chosen := OLD;
    IF NEW.val > 6 THEN
        INSERT INTO log (id, branch) VALUES (NEW.id, 'untouched');
    ELSE
        chosen := NEW;
        unset := NEW;
    END IF;
    INSERT INTO log (id, branch) VALUES (chosen.val, 'chosen');
    INSERT INTO log (id, branch) VALUES (COALESCE(unset.val, -1), 'unset');",
    ));
}

/// Nothing after the `IF` runs once a branch raises, so a record every other
/// branch assigns is assigned wherever it is read.
#[test]
fn a_raising_branch_leaves_no_record_unassigned() {
    assert_parity(&trigger(
        "guarded",
        "either RECORD; sole RECORD;",
        "    IF NEW.val < 0 THEN
        RAISE EXCEPTION 'negative';
    ELSIF NEW.val > 6 THEN
        either := NEW;
    ELSE
        either := OLD;
    END IF;
    IF NEW.val < 0 THEN
        BEGIN
            RAISE EXCEPTION 'negative';
        END;
    ELSE
        sole := NEW;
    END IF;
    INSERT INTO log (id, branch) VALUES (either.val, 'either');
    INSERT INTO log (id, branch) VALUES (sole.val, 'sole');",
    ));
}
