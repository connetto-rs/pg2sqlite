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
