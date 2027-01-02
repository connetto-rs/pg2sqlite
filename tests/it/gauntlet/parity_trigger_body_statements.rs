//! Parity for `FOUND`, `PERFORM` and locking `SELECT ... INTO` in trigger
//! bodies.
//!
//! Each fixture runs the same writes on both engines and compares what the
//! trigger left in storage, which is where `FOUND` and the locked read show.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::Outcome;
use sql_traits::structs::Deployment;

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs, postgres as postgres_harness},
};

/// Translates `fixture` and applies it to a fresh SQLite connection.
fn apply_to_sqlite(fixture: &str) -> SqliteConnection {
    apply_to_sqlite_with(fixture, &Pg2SqliteOptions::default())
}

/// [`apply_to_sqlite`] under `options`.
fn apply_to_sqlite_with(fixture: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    let translated = BothCatalogs::default()
        .sql(fixture)
        .expect("parse fixture")
        .translate_to_sql(options)
        .expect("translate fixture");
    let mut connection = establish_connection();
    translated.register_functions(&mut connection).expect("register helper functions");
    for statement in translated.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// Applies `fixture` to a fresh PostgreSQL database.
fn apply_to_postgres(fixture: &str) -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database();
    postgres_harness::apply(connection.connection(), fixture).expect("apply fixture to PostgreSQL");
    connection
}

mod found_schema {
    diesel::table! {
        parents (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        children (id) {
            id -> Integer,
            parent -> Integer,
        }
    }
    diesel::table! {
        audit (child) {
            child -> Integer,
            outcome -> Text,
        }
    }
}

const FOUND_TABLES: &str = "
CREATE TABLE parents (id INTEGER PRIMARY KEY);
CREATE TABLE children (id INTEGER PRIMARY KEY, parent INTEGER NOT NULL);
CREATE TABLE audit (child INTEGER PRIMARY KEY, outcome TEXT NOT NULL);
";

#[derive(Debug)]
enum FoundStep {
    InsertParent(i32),
    InsertChild { id: i32, parent: i32 },
    ReadAudit,
    ReadChildren,
    ReadParents,
}

macro_rules! found_runner {
    ($name:ident, $connection:ty $(, $access:ident)?) => {
        struct $name {
            connection: $connection,
        }
        impl $name {
            fn step(&mut self, step: &FoundStep) -> Outcome {
                use self::found_schema::{audit, children, parents};
                match step {
                    FoundStep::InsertParent(id) => {
                        Outcome::of(
                            &diesel::insert_into(parents::table)
                                .values(parents::id.eq(*id))
                                .execute((&mut self.connection)$(.$access())?),
                        )
                    }
                    FoundStep::InsertChild { id, parent } => {
                        Outcome::of(
                            &diesel::insert_into(children::table)
                                .values((children::id.eq(*id), children::parent.eq(*parent)))
                                .execute((&mut self.connection)$(.$access())?),
                        )
                    }
                    FoundStep::ReadAudit => {
                        let rows: Vec<(i32, String)> = audit::table
                            .select((audit::child, audit::outcome))
                            .order(audit::child.asc())
                            .load((&mut self.connection)$(.$access())?)
                            .expect("read audit");
                        Outcome::Rows(
                            rows.into_iter()
                                .map(|(child, outcome)| format!("{child}:{outcome}"))
                                .collect(),
                        )
                    }
                    FoundStep::ReadChildren => {
                        let rows: Vec<i32> = children::table
                            .select(children::id)
                            .order(children::id.asc())
                            .load((&mut self.connection)$(.$access())?)
                            .expect("read children");
                        Outcome::Rows(rows.into_iter().map(|id| id.to_string()).collect())
                    }
                    FoundStep::ReadParents => {
                        let rows: Vec<i32> = parents::table
                            .select(parents::id)
                            .order(parents::id.asc())
                            .load((&mut self.connection)$(.$access())?)
                            .expect("read parents");
                        Outcome::Rows(rows.into_iter().map(|id| id.to_string()).collect())
                    }
                }
            }
        }
    };
}

found_runner!(FoundPostgresRunner, postgres_harness::ServerDatabase, connection);
found_runner!(FoundSqliteRunner, SqliteConnection);

fn found_scenario() -> Vec<FoundStep> {
    vec![
        FoundStep::InsertParent(1),
        FoundStep::InsertChild { id: 10, parent: 1 },
        FoundStep::InsertChild { id: 11, parent: 2 },
        FoundStep::InsertChild { id: 12, parent: 1 },
        FoundStep::ReadAudit,
        FoundStep::ReadChildren,
        FoundStep::ReadParents,
    ]
}

fn run_found(triggers: &str) {
    let fixture = format!("{FOUND_TABLES}{triggers}");
    compare_found(apply_to_postgres(&fixture), apply_to_sqlite(&fixture));
}

/// Runs the scenario on both connections, comparing each step.
fn compare_found(postgres: postgres_harness::ServerDatabase, sqlite: SqliteConnection) {
    let mut postgres = FoundPostgresRunner { connection: postgres };
    let mut sqlite = FoundSqliteRunner { connection: sqlite };
    for step in found_scenario() {
        let expected = postgres.step(&step);
        let actual = sqlite.step(&step);
        assert_eq!(actual, expected, "the engines disagree on {step:?}");
    }
}

const FOUND_WRITES: &str = "
CREATE FUNCTION note_writes() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    deleted BOOLEAN;
    kept BOOLEAN;
BEGIN
    DELETE FROM parents WHERE id = NEW.parent;
    deleted := FOUND;
    IF NEW.id = 11 THEN
        INSERT INTO parents (id) VALUES (NEW.parent);
    END IF;
    kept := FOUND;
    INSERT INTO audit (child, outcome) VALUES (NEW.id, 'pending') ON CONFLICT DO NOTHING;
    INSERT INTO audit (child, outcome) VALUES (NEW.id, 'again') ON CONFLICT DO NOTHING;
    IF NOT FOUND THEN
        UPDATE audit
            SET outcome = CASE WHEN deleted THEN 'deleted' ELSE 'missing' END
                || CASE WHEN kept THEN ' kept' ELSE ' lost' END
            WHERE child = NEW.id;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER children_note_writes AFTER INSERT ON children
    FOR EACH ROW EXECUTE FUNCTION note_writes();
";

/// `FOUND` after a `DELETE`, after an `INSERT` an `IF` skips, and after an
/// `INSERT` its conflict turns into nothing, notes each child as PostgreSQL
/// notes it.
#[test]
fn found_after_writes_notes_the_same_rows() {
    run_found(FOUND_WRITES);
}

const FOUND_AROUND_KEY_CHECKS: &str = "
CREATE TABLE notes (child INTEGER PRIMARY KEY REFERENCES children (id));
CREATE FUNCTION note_keyed_writes() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    written BOOLEAN;
    removed BOOLEAN;
BEGIN
    IF NEW.parent = 2 THEN
        INSERT INTO notes (child) VALUES (NEW.id) ON CONFLICT DO NOTHING;
    END IF;
    written := FOUND;
    DELETE FROM children WHERE id = NEW.id - 1;
    removed := FOUND;
    INSERT INTO audit (child, outcome) VALUES (
        NEW.id,
        CASE WHEN written THEN 'written' ELSE 'kept' END
            || CASE WHEN removed THEN ' removed' ELSE ' none' END
    );
    RETURN NULL;
END $$;
CREATE TRIGGER children_note_keyed AFTER INSERT ON children
    FOR EACH ROW EXECUTE FUNCTION note_keyed_writes();
";

/// `FOUND` after writes whose foreign key the body checks reads the rows the
/// write touched, and a write orphaning a note is refused on both engines.
#[test]
fn found_after_key_checked_writes_notes_the_same_rows() {
    run_found(FOUND_AROUND_KEY_CHECKS);
}

const FOUND_AFTER_CALLS: &str = "
CREATE FUNCTION same_id(value INTEGER) RETURNS INTEGER LANGUAGE sql STABLE AS $$ SELECT value + 0 $$;
CREATE FUNCTION note_reads() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    selected INTEGER;
    shared BOOLEAN;
    counted BOOLEAN;
    summed BOOLEAN;
    declared BOOLEAN;
BEGIN
    SELECT parents.id INTO selected FROM parents
        WHERE parents.id = NEW.parent
          AND (SELECT count(*) FROM children WHERE children.parent = parents.id) <> 1
        LIMIT 1;
    shared := FOUND;
    PERFORM count(*) FROM parents WHERE id = NEW.parent HAVING count(*) > 0;
    counted := FOUND;
    PERFORM sum(id) FROM parents WHERE id = NEW.parent;
    summed := FOUND;
    PERFORM 1 FROM parents WHERE same_id(id) = NEW.parent;
    declared := FOUND;
    INSERT INTO audit (child, outcome) VALUES (
        NEW.id,
        CASE WHEN shared THEN 'shared' ELSE 'alone' END
            || CASE WHEN counted THEN ' counted' ELSE ' none' END
            || CASE WHEN summed THEN ' summed' ELSE ' none' END
            || CASE WHEN declared THEN ' declared' ELSE ' none' END
    );
    RETURN NULL;
END $$;
CREATE TRIGGER children_note_reads AFTER INSERT ON children
    FOR EACH ROW EXECUTE FUNCTION note_reads();
";

/// `FOUND` after reads calling an aggregate or a `STABLE` function tells
/// whether the read returned a row, an aggregate over no rows included.
#[test]
fn found_after_reads_calling_functions_notes_the_same_rows() {
    run_found(FOUND_AFTER_CALLS);
}

const FOUND_AFTER_SET_CALLS: &str = "
CREATE FUNCTION known_ids() RETURNS SETOF INTEGER LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, pg_temp AS $$ SELECT id FROM public.parents $$;
GRANT SELECT, INSERT ON parents, children, audit TO app;
CREATE FUNCTION note_reads() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    counted INTEGER;
BEGIN
    SELECT count(*) INTO counted FROM children WHERE parent IN (SELECT known_ids());
    PERFORM 1 FROM children WHERE id = NEW.id AND parent IN (SELECT known_ids());
    INSERT INTO audit (child, outcome) VALUES (
        NEW.id,
        counted::TEXT || CASE WHEN FOUND THEN ' known' ELSE ' unknown' END
    );
    RETURN NULL;
END $$;
CREATE TRIGGER children_note_reads AFTER INSERT ON children
    FOR EACH ROW EXECUTE FUNCTION note_reads();
";

/// Reads testing membership in the set a `STABLE` function returns bind the
/// same value and the same `FOUND`.
#[test]
fn reads_testing_a_returned_set_note_the_same_rows() {
    let fixture = format!("{FOUND_TABLES}{FOUND_AFTER_SET_CALLS}");
    let options = Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("postgres", ["app"], []).expect("a valid deployment"))
        .acting_as("app");
    let sqlite = apply_to_sqlite_with(&format!("CREATE ROLE app; {fixture}"), &options);
    compare_found(apply_to_postgres(&fixture), sqlite);
}

mod drawn_schema {
    diesel::table! {
        draws (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        notes (id) {
            id -> Integer,
            first -> Nullable<Double>,
            second -> Nullable<Double>,
        }
    }
}

/// A variable bound to a volatile value holds the one PostgreSQL drew, however
/// often the body reads it.
#[test]
fn a_variable_read_twice_holds_one_drawn_value() {
    use drawn_schema::{draws, notes};
    for binding in [
        "SELECT max(v) INTO x FROM drawn() AS d(v);",
        "SELECT max(v) INTO x FROM through_drawn() AS d(v);",
        "SELECT max(v) INTO x FROM drawn_rows;",
        "SELECT max(v) INTO x FROM over_drawn_rows;",
        "x := (SELECT max(v) FROM drawn() AS d(v));",
        "x := (SELECT max(v) FROM drawn_rows);",
    ] {
        let fixture = format!(
            "CREATE TABLE draws (id INTEGER PRIMARY KEY);
             CREATE TABLE notes (id INTEGER PRIMARY KEY, first FLOAT8, second FLOAT8);
             CREATE FUNCTION drawn() RETURNS SETOF FLOAT8 LANGUAGE sql STABLE
               AS $$ SELECT random() FROM draws $$;
             CREATE FUNCTION through_drawn() RETURNS SETOF FLOAT8 LANGUAGE sql STABLE
               AS $$ SELECT v FROM drawn() AS d(v) $$;
             CREATE VIEW drawn_rows AS SELECT random() AS v FROM draws;
             CREATE VIEW over_drawn_rows AS SELECT v FROM drawn_rows;
             CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE x FLOAT8;
             BEGIN
               {binding}
               INSERT INTO notes VALUES (NEW.id, x, NULL);
               UPDATE notes SET second = x WHERE id = NEW.id;
               RETURN NULL;
             END $$;
             CREATE TRIGGER draws_note AFTER INSERT ON draws
               FOR EACH ROW EXECUTE FUNCTION note();"
        );
        let mut postgres = apply_to_postgres(&fixture);
        let mut sqlite = apply_to_sqlite(&fixture);
        for id in 1..=3 {
            let insert = diesel::insert_into(draws::table).values(draws::id.eq(id));
            insert.execute(postgres.connection()).expect("insert on PostgreSQL");
            insert.execute(&mut sqlite).expect("insert on SQLite");
        }
        let kept = notes::table
            .filter(notes::first.is_not_null().and(notes::first.eq(notes::second)))
            .count();
        assert_eq!(kept.get_result(postgres.connection()), Ok(3), "PostgreSQL: {binding}");
        assert_eq!(kept.get_result(&mut sqlite), Ok(3), "SQLite: {binding}");
    }
}

mod lock_schema {
    diesel::table! {
        organizations (id) {
            id -> Integer,
            name -> Text,
        }
    }
    diesel::table! {
        members (id) {
            id -> Integer,
            organization -> Integer,
            organization_name -> Nullable<Text>,
        }
    }
}

/// A `PERFORM` and a `SELECT ... INTO` taking `LOCK` on the organization row,
/// as an authorization check locks the row it reads.
fn lock_fixture(lock: &str) -> String {
    format!(
        "
CREATE TABLE organizations (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE members (id INTEGER PRIMARY KEY, organization INTEGER NOT NULL, organization_name TEXT);
CREATE FUNCTION stamp_member() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    found_name TEXT;
BEGIN
    PERFORM 1 FROM organizations WHERE id = NEW.organization {lock};
    IF NOT FOUND THEN
        RAISE EXCEPTION 'no organization';
    END IF;
    SELECT name INTO found_name FROM organizations WHERE id = NEW.organization {lock};
    UPDATE members SET organization_name = found_name WHERE id = NEW.id;
    RETURN NULL;
END $$;
CREATE TRIGGER members_stamp AFTER INSERT ON members
    FOR EACH ROW EXECUTE FUNCTION stamp_member();
"
    )
}

#[derive(Debug)]
enum LockStep {
    InsertOrganization { id: i32, name: &'static str },
    InsertMember { id: i32, organization: i32 },
    ReadMembers,
}

macro_rules! lock_runner {
    ($name:ident, $connection:ty $(, $access:ident)?) => {
        struct $name {
            connection: $connection,
        }
        impl $name {
            fn step(&mut self, step: &LockStep) -> Outcome {
                use self::lock_schema::{members, organizations};
                match step {
                    LockStep::InsertOrganization { id, name } => {
                        Outcome::of(
                            &diesel::insert_into(organizations::table)
                                .values((organizations::id.eq(*id), organizations::name.eq(*name)))
                                .execute((&mut self.connection)$(.$access())?),
                        )
                    }
                    LockStep::InsertMember { id, organization } => {
                        Outcome::of(
                            &diesel::insert_into(members::table)
                                .values((
                                    members::id.eq(*id),
                                    members::organization.eq(*organization),
                                ))
                                .execute((&mut self.connection)$(.$access())?),
                        )
                    }
                    LockStep::ReadMembers => {
                        let rows: Vec<(i32, Option<String>)> = members::table
                            .select((members::id, members::organization_name))
                            .order(members::id.asc())
                            .load((&mut self.connection)$(.$access())?)
                            .expect("read members");
                        Outcome::Rows(
                            rows.into_iter()
                                .map(|(id, name)| format!("{id}:{}", name.unwrap_or_default()))
                                .collect(),
                        )
                    }
                }
            }
        }
    };
}

lock_runner!(LockPostgresRunner, postgres_harness::ServerDatabase, connection);
lock_runner!(LockSqliteRunner, SqliteConnection);

/// Every row-locking clause reads the same rows on both engines, `SKIP
/// LOCKED` included, and a missing row is refused on both.
#[test]
fn locking_reads_answer_the_same_rows() {
    for lock in [
        "FOR UPDATE",
        "FOR NO KEY UPDATE",
        "FOR SHARE",
        "FOR KEY SHARE",
        "FOR UPDATE NOWAIT",
        "FOR UPDATE SKIP LOCKED",
        "FOR NO KEY UPDATE OF organizations",
    ] {
        let fixture = lock_fixture(lock);
        let mut postgres = LockPostgresRunner { connection: apply_to_postgres(&fixture) };
        let mut sqlite = LockSqliteRunner { connection: apply_to_sqlite(&fixture) };
        for step in [
            LockStep::InsertOrganization { id: 1, name: "acme" },
            LockStep::InsertMember { id: 10, organization: 1 },
            LockStep::InsertMember { id: 11, organization: 2 },
            LockStep::ReadMembers,
        ] {
            let expected = postgres.step(&step);
            let actual = sqlite.step(&step);
            assert_eq!(actual, expected, "the engines disagree on {step:?} under {lock}");
        }
    }
}
