//! Parity for the columns a PL/pgSQL loop reads, each handed to a typed
//! parameter of a check the body calls.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const FINISH_RUNS: [&str; 2] =
    ["UPDATE runs SET done = true WHERE id = 1", "UPDATE runs SET done = true WHERE id = 2"];

fn sqlite_trigger(source: &str) -> Result<SqliteConnection, String> {
    let options = Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob);
    let statements = BothCatalogs::default()
        .sql(source)
        .expect("parse the source")
        .translate_to_sql(&options)
        .map_err(|error| error.to_string())?
        .into_vec();
    let mut sqlite = establish_connection();
    for statement in &statements {
        // Translator output is a runtime string with no typed form.
        diesel::sql_query(statement.as_str())
            .execute(&mut sqlite)
            .map_err(|error| format!("{statement}: {error}"))?;
    }
    Ok(sqlite)
}

/// How the replica of `source` departs from PostgreSQL, whose trigger lets run
/// 1 finish and raises for run 2.
fn mismatch(source: &str) -> Option<String> {
    let mut pg = postgres_harness::fresh_database();
    postgres_harness::apply(pg.connection(), source).expect("apply the source to PostgreSQL");
    let expected =
        FINISH_RUNS.map(|finish| diesel::sql_query(finish).execute(pg.connection()).is_ok());
    assert_eq!(expected, [true, false], "{source}");

    let mut sqlite = match sqlite_trigger(source) {
        Ok(sqlite) => sqlite,
        Err(error) => return Some(error),
    };
    let actual = FINISH_RUNS.map(|finish| {
        diesel::sql_query(finish).execute(&mut sqlite).map_err(|error| error.to_string())
    });
    let raised = actual[1].as_ref().is_err_and(|error| error.contains("another value"));
    (actual[0].is_err() || !raised).then(|| format!("{actual:?}"))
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
            let found = mismatch(&format!("{TUBES}{}{RUNS}", checked("UUID", body)))?;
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
            if let Some(found) = mismatch(&source) {
                mismatches.push(format!("{read} {value} into {held}, {check}\n  {found}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}
