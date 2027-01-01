//! Parity for the columns a PL/pgSQL loop reads, each handed to a typed
//! parameter of a check the body calls.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};
use sql_traits::structs::ParserDB;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const FINISH_RUNS: [&str; 2] =
    ["UPDATE runs SET done = true WHERE id = 1", "UPDATE runs SET done = true WHERE id = 2"];

#[derive(Debug, thiserror::Error)]
enum ReplicaError {
    #[error(transparent)]
    Translation(#[from] pg2sqlite::errors::Error),
    #[error("{statement}: {source}")]
    Execution {
        statement: String,
        #[source]
        source: diesel::result::Error,
    },
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

fn run(sqlite: &mut SqliteConnection, statements: Vec<String>) -> Result<(), ReplicaError> {
    for statement in statements {
        // Translator output is a runtime string with no typed form.
        if let Err(source) = diesel::sql_query(statement.as_str()).execute(sqlite) {
            return Err(ReplicaError::Execution { statement, source });
        }
    }
    Ok(())
}

/// The replica of `source`, and the schema its later writes translate against.
fn replica(source: &str) -> Result<(SqliteConnection, ParserDB), ReplicaError> {
    let catalogs = BothCatalogs::default().sql(source)?;
    let statements = catalogs.translate_to_sql(&options())?.into_vec();
    let mut sqlite = establish_connection();
    run(&mut sqlite, statements)?;
    Ok((sqlite, catalogs.batch().build_schema()?))
}

fn write_to(
    sqlite: &mut SqliteConnection,
    schema: &ParserDB,
    write: &str,
) -> Result<(), ReplicaError> {
    let translated = Pg2Sqlite::default().sql(write)?.translate_with_schema(schema, &options())?;
    run(sqlite, translated.into_vec().iter().map(ToString::to_string).collect())
}

/// How the replica of `source` departs from PostgreSQL over `writes`, each of
/// which runs on PostgreSQL or is raised on as `runs` tells.
fn mismatch(source: &str, writes: &[&str], runs: &[bool]) -> Option<String> {
    let mut pg = postgres_harness::fresh_database();
    postgres_harness::apply(pg.connection(), source).expect("apply the source to PostgreSQL");
    let expected: Vec<bool> = writes
        .iter()
        .map(|write| diesel::sql_query(*write).execute(pg.connection()).is_ok())
        .collect();
    assert_eq!(expected, runs, "{source}");

    let (mut sqlite, schema) = match replica(source) {
        Ok(replica) => replica,
        Err(error) => return Some(error.to_string()),
    };
    let actual: Vec<Result<(), ReplicaError>> =
        writes.iter().map(|write| write_to(&mut sqlite, &schema, write)).collect();
    let agrees = actual.iter().zip(runs).all(|(answer, runs)| {
        match answer {
            Ok(()) => *runs,
            Err(error) => !runs && error.to_string().contains("another value"),
        }
    });
    (!agrees).then(|| format!("{actual:?}"))
}

/// A trigger on `runs` running `body`, and a check of two values of
/// `data_type`.
fn checked(data_type: &str, body: &str) -> String {
    format!(
        "CREATE TABLE runs (id INTEGER PRIMARY KEY, expected {data_type}, done BOOLEAN NOT NULL);
         CREATE FUNCTION require_same(held {data_type}, expected {data_type}) RETURNS VOID LANGUAGE plpgsql AS $$
         BEGIN IF held IS DISTINCT FROM expected THEN RAISE EXCEPTION 'another value'; END IF; END $$;
         CREATE FUNCTION check_run() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         DECLARE held {data_type}; kept {data_type};
         BEGIN {body} RETURN NULL; END $$;
         CREATE TRIGGER runs_rules AFTER UPDATE OF done ON runs
         FOR EACH ROW EXECUTE FUNCTION check_run();"
    )
}

const TUBES: &str = "
CREATE TABLE tubes (id UUID PRIMARY KEY, other UUID, label TEXT);
INSERT INTO tubes VALUES ('00112233-4455-6677-8899-aabbccddeeff', NULL, '{00112233-4455-6677-8899-AABBCCDDEEFF}');
";

const RUNS: &str = "
INSERT INTO runs VALUES (1, '00112233-4455-6677-8899-aabbccddeeff', false);
INSERT INTO runs VALUES (2, 'ffffffff-ffff-ffff-ffff-ffffffffffff', false);
";

const UUID_BODIES: [&str; 11] = [
    "FOR held IN SELECT t.id FROM public.tubes t LOOP PERFORM public.require_same(held, NEW.expected); END LOOP;",
    "FOR held IN SELECT coalesce(t.other, t.id) FROM tubes t LOOP PERFORM require_same(held, NEW.expected); END LOOP;",
    "FOR held IN SELECT t.label FROM tubes t LOOP PERFORM require_same(held, NEW.expected); END LOOP;",
    "FOR held IN SELECT t.id FROM tubes t UNION SELECT t.id FROM tubes t LOOP PERFORM require_same(held, NEW.expected); END LOOP;",
    "FOR held IN SELECT NEW.expected FROM tubes t LOOP PERFORM require_same(held, '00112233-4455-6677-8899-aabbccddeeff'); END LOOP;",
    "kept := NEW.expected; FOR held IN SELECT kept FROM tubes t LOOP PERFORM require_same(held, '00112233-4455-6677-8899-aabbccddeeff'); END LOOP;",
    "FOR held IN SELECT t.id FROM tubes t LOOP DECLARE either UUID := coalesce(held, NEW.expected); BEGIN PERFORM require_same(either, NEW.expected); END; END LOOP;",
    "FOR held IN SELECT t.id FROM tubes t LOOP DECLARE fresh UUID := gen_random_uuid(); BEGIN PERFORM require_same(held, NEW.expected); IF fresh IS NULL THEN RAISE EXCEPTION 'no uuid'; END IF; END; END LOOP;",
    "PERFORM require_same(t.id, NEW.expected) FROM tubes t;",
    "PERFORM require_same(coalesce(t.other, t.id), NEW.expected) FROM tubes t;",
    "PERFORM require_same(t.label::uuid, NEW.expected) FROM tubes t;",
];

#[test]
fn a_uuid_of_each_row_reaches_a_uuid_parameter_as_on_postgresql() {
    let mismatches: Vec<String> = UUID_BODIES
        .iter()
        .filter_map(|body| {
            let found = mismatch(
                &format!("{TUBES}{}{RUNS}", checked("UUID", body)),
                &FINISH_RUNS,
                &[true, false],
            )?;
            Some(format!("{body}\n  {found}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

/// The type of the column read, its value, the type of the variable, and the
/// values of it the check accepts and refuses.
const TYPED: [[&str; 5]; 10] = [
    ["INTEGER", "3", "INTEGER", "3", "4"],
    ["INTEGER", "3", "NUMERIC(10,2)", "3", "300"],
    ["NUMERIC(10,2)", "1.50", "NUMERIC(10,2)", "1.5", "150"],
    ["NUMERIC(10,3)", "1.505", "NUMERIC(10,2)", "1.51", "1.5"],
    ["TEXT", "'a'", "TEXT", "'a'", "'b'"],
    ["BOOLEAN", "true", "BOOLEAN", "true", "false"],
    ["BYTEA", "'\\x00ff'", "BYTEA", "'\\x00ff'", "'\\x00'"],
    ["INTERVAL", "'24 hours'", "INTERVAL", "'1 day'", "'2 days'"],
    [
        "TIMESTAMPTZ",
        "'2026-01-02 03:04:05+00'",
        "TIMESTAMPTZ",
        "'2026-01-02 04:04:05+01'",
        "'2026-01-02 03:04:06+00'",
    ],
    ["JSONB", "'{\"a\": 1, \"b\": 2}'", "JSONB", "'{\"b\":2,\"a\":1}'", "'{\"a\": 1}'"],
];

#[test]
fn a_column_of_each_row_is_held_as_the_declared_type_as_on_postgresql() {
    let mut mismatches = Vec::new();
    for [read, value, held, accepted, refused] in TYPED {
        let compared =
            "IF held IS DISTINCT FROM NEW.expected THEN RAISE EXCEPTION 'another value'; END IF;";
        let passed = "PERFORM require_same(held, NEW.expected);";
        for check in [compared, passed] {
            // PostgreSQL keeps no scale for a parameter.
            if check == passed && held.starts_with("NUMERIC") {
                continue;
            }
            let body = format!("FOR held IN SELECT i.v FROM items i LOOP {check} END LOOP;");
            let source = format!(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, v {read});
                 INSERT INTO items VALUES (1, {value});
                 {}
                 INSERT INTO runs VALUES (1, {accepted}, false);
                 INSERT INTO runs VALUES (2, {refused}, false);",
                checked(held, &body)
            );
            if let Some(found) = mismatch(&source, &FINISH_RUNS, &[true, false]) {
                mismatches.push(format!("{read} {value} into {held}, {check}\n  {found}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

const EVENT_ROWS: [&str; 3] = [
    "SELECT c.id FROM (VALUES (CASE WHEN TG_OP <> 'INSERT' THEN OLD.id END), (CASE WHEN TG_OP <> 'DELETE' THEN NEW.id END)) c(id) WHERE c.id IS NOT NULL",
    "SELECT c.id FROM (SELECT CASE WHEN TG_OP <> 'INSERT' THEN OLD.id END AS id UNION SELECT CASE WHEN TG_OP <> 'DELETE' THEN NEW.id END) c WHERE c.id IS NOT NULL",
    "SELECT c.id FROM (VALUES (coalesce(CASE WHEN TG_OP <> 'INSERT' THEN OLD.id END, CASE WHEN TG_OP = 'DELETE' THEN OLD.id END)), (CASE WHEN TG_OP <> 'DELETE' THEN NEW.id END)) c(id) WHERE c.id IS NOT NULL",
];

const EVENT_WRITES: [&str; 6] = [
    "INSERT INTO steps VALUES ('11112233-4455-6677-8899-aabbccddeeff', false)",
    "INSERT INTO steps VALUES ('ffff2233-4455-6677-8899-aabbccddeeff', false)",
    "UPDATE steps SET done = true WHERE id = '11112233-4455-6677-8899-aabbccddeeff'",
    "UPDATE steps SET done = true WHERE id = 'eeee2233-4455-6677-8899-aabbccddeeff'",
    "DELETE FROM steps WHERE id = '11112233-4455-6677-8899-aabbccddeeff'",
    "DELETE FROM steps WHERE id = 'eeee2233-4455-6677-8899-aabbccddeeff'",
];

#[test]
fn a_record_the_event_lacks_leaves_its_row_the_type_of_the_others() {
    let mismatches: Vec<String> = EVENT_ROWS
        .iter()
        .filter_map(|rows| {
            let source = format!(
                "CREATE TABLE steps (id UUID PRIMARY KEY, done BOOLEAN NOT NULL);
                 CREATE TABLE allowed (id UUID PRIMARY KEY);
                 INSERT INTO allowed VALUES ('11112233-4455-6677-8899-aabbccddeeff');
                 INSERT INTO steps VALUES ('eeee2233-4455-6677-8899-aabbccddeeff', false);
                 CREATE FUNCTION require_allowed(step UUID) RETURNS VOID LANGUAGE plpgsql AS $$
                 BEGIN IF NOT EXISTS (SELECT 1 FROM allowed a WHERE a.id = step) THEN RAISE EXCEPTION 'another value'; END IF; END $$;
                 CREATE FUNCTION check_step() RETURNS TRIGGER LANGUAGE plpgsql AS $$
                 DECLARE held UUID;
                 BEGIN FOR held IN {rows} LOOP PERFORM require_allowed(held); END LOOP; RETURN NULL; END $$;
                 CREATE TRIGGER step_rules AFTER INSERT OR UPDATE OR DELETE ON steps
                 FOR EACH ROW EXECUTE FUNCTION check_step();"
            );
            let found =
                mismatch(&source, &EVENT_WRITES, &[true, false, true, false, true, false])?;
            Some(format!("{rows}\n  {found}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}
