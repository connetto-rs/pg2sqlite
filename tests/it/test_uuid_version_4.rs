//! `gen_random_uuid()` with no UUID function named stores version 4 values
//! SQLite's own functions build.

use std::collections::HashSet;

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, Script, UuidRepresentation};

use crate::helpers::{
    applied_script,
    catalogs::{BothCatalogs, translate_on_server},
    translate_pg, translate_script,
};

diesel::table! {
    drawn (n) {
        n -> Integer,
        id -> Binary,
        twin -> Nullable<Binary>,
    }
}

mod text_schema {
    diesel::table! {
        drawn (n) {
            n -> Integer,
            id -> Text,
            twin -> Nullable<Text>,
        }
    }
}

fn blob() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

fn text() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Text)
}

/// The sixteen bytes of a lowercase hyphenated UUID.
fn bytes_of(text: &str) -> Vec<u8> {
    let groups: Vec<&str> = text.split('-').collect();
    assert_eq!(groups.iter().map(|group| group.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
    let digits = groups.concat();
    assert_eq!(digits, digits.to_lowercase(), "PostgreSQL prints lowercase digits");
    (0..32)
        .step_by(2)
        .map(|start| u8::from_str_radix(&digits[start..start + 2], 16).expect("hex digits"))
        .collect()
}

fn assert_version_4(id: &[u8]) {
    assert_eq!(id.len(), 16, "{id:02x?}");
    assert_eq!(id[6] >> 4, 4, "version nibble of {id:02x?}");
    assert_eq!(id[8] >> 6, 0b10, "variant bits of {id:02x?}");
}

/// The rows of `drawn` after the translation of `script` under `options`
/// ran on SQLite, each identifier as its bytes.
fn drawn_rows(script: &str, options: &Pg2SqliteOptions) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    stored_rows(&translate_script(script, options).expect("translate"), options)
}

/// The rows of `drawn` after `translated` ran on SQLite, each identifier as
/// its bytes.
fn stored_rows(
    translated: &Script<String>,
    options: &Pg2SqliteOptions,
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let mut connection = applied_script(translated, None);
    if options.get_uuid_representation() == Some(UuidRepresentation::Blob) {
        return drawn::table
            .order(drawn::n)
            .select((drawn::id, drawn::twin))
            .load(&mut connection)
            .expect("read the rows");
    }
    text_schema::drawn::table
        .order(text_schema::drawn::n)
        .select((text_schema::drawn::id, text_schema::drawn::twin))
        .load::<(String, Option<String>)>(&mut connection)
        .expect("read the rows")
        .into_iter()
        .map(|(id, twin)| (bytes_of(&id), twin.as_deref().map(bytes_of)))
        .collect()
}

const DRAWN: &str =
    "CREATE TABLE drawn (n INT PRIMARY KEY, id UUID NOT NULL DEFAULT gen_random_uuid(), twin UUID);
     CREATE TABLE numbers (n INT PRIMARY KEY);";

/// Four hundred rows leave each of the four variant digits and every free
/// bit seen both ways, short of odds no run meets.
#[test]
fn a_default_with_no_function_named_stores_distinct_version_4_values() {
    let numbers = (1..=400).map(|n| format!("({n})")).collect::<Vec<_>>().join(", ");
    for options in [blob(), text()] {
        let rows = drawn_rows(
            &format!(
                "{DRAWN} INSERT INTO numbers VALUES {numbers};
                 INSERT INTO drawn (n) SELECT n FROM numbers;"
            ),
            &options,
        );
        assert_eq!(rows.len(), 400);
        let mut set = [0u8; 16];
        let mut unset = [0u8; 16];
        for (id, _) in &rows {
            assert_version_4(id);
            for (index, byte) in id.iter().enumerate() {
                set[index] |= byte;
                unset[index] |= !byte;
            }
        }
        let mut free = [0xff; 16];
        free[6] = 0x0f;
        free[8] = 0x3f;
        for index in 0..16 {
            assert_eq!(set[index] & unset[index], free[index], "random bits of byte {index}");
        }
        assert_eq!(rows.iter().map(|(id, _)| id).collect::<HashSet<_>>().len(), 400);
    }
}

#[test]
fn every_version_4_spelling_and_statement_stores_one() {
    for options in [blob(), text()] {
        for spelling in ["gen_random_uuid", "uuidv4", "uuid_generate_v4"] {
            let translated = translate_on_server(
                &format!(
                    "CREATE EXTENSION \"uuid-ossp\";
                     {DRAWN} INSERT INTO numbers VALUES (3), (4);
                     INSERT INTO drawn (n, id, twin) VALUES (1, {spelling}(), {spelling}());
                     INSERT INTO drawn (n) VALUES (2);
                     UPDATE drawn SET twin = {spelling}() WHERE n = 2;
                     INSERT INTO drawn (n, id, twin) SELECT n, {spelling}(), {spelling}() FROM numbers;"
                ),
                &options,
            )
            .expect("translate")
            .map(|statement| statement.to_string());
            let rows = stored_rows(&translated, &options);
            assert_eq!(rows.len(), 4);
            let mut seen = HashSet::new();
            for (id, twin) in &rows {
                let twin = twin.as_ref().expect("a stored twin");
                assert_version_4(id);
                assert_version_4(twin);
                seen.extend([id, twin]);
            }
            assert_eq!(seen.len(), 8, "{spelling} answers each call afresh");
        }
    }
}

/// The rows a trigger with `declarations` and `body` stores for two inserts
/// into `numbers`.
fn trigger_rows(
    declarations: &str,
    body: &str,
    options: &Pg2SqliteOptions,
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    drawn_rows(
        &format!(
            "{DRAWN}
             CREATE FUNCTION draw() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE {declarations}
             BEGIN
                 {body}
                 RETURN NEW;
             END $$;
             CREATE TRIGGER draw AFTER INSERT ON numbers FOR EACH ROW EXECUTE FUNCTION draw();
             INSERT INTO numbers VALUES (1), (2);"
        ),
        options,
    )
}

#[test]
fn a_trigger_variable_holds_one_version_4_value() {
    for options in [blob(), text()] {
        for (declarations, body) in [
            ("v UUID := gen_random_uuid();", "INSERT INTO drawn VALUES (NEW.n, v, v);"),
            (
                "v UUID;",
                "v := pg_catalog.gen_random_uuid(); INSERT INTO drawn VALUES (NEW.n, v, v);",
            ),
            ("v UUID;", "SELECT gen_random_uuid() INTO v; INSERT INTO drawn VALUES (NEW.n, v, v);"),
            (
                "v UUID;",
                "IF gen_random_uuid() IS NOT NULL THEN v := uuidv4(); END IF;
                 INSERT INTO drawn VALUES (NEW.n, v, v);",
            ),
        ] {
            let rows = trigger_rows(declarations, body, &options);
            assert_eq!(rows.len(), 2, "{body}");
            for (id, twin) in &rows {
                assert_version_4(id);
                assert_eq!(twin.as_ref(), Some(id), "{body}");
            }
            assert_ne!(rows[0].0, rows[1].0, "{body}");
        }
    }
}

#[test]
fn a_trigger_statement_draws_a_version_4_value_per_call() {
    for options in [blob(), text()] {
        for body in [
            "INSERT INTO drawn VALUES (NEW.n, gen_random_uuid(), gen_random_uuid());",
            "INSERT INTO drawn SELECT NEW.n, gen_random_uuid(), uuidv4();",
            "INSERT INTO drawn (n) VALUES (NEW.n);
             UPDATE drawn SET twin = gen_random_uuid() WHERE n = NEW.n;",
            "INSERT INTO drawn (n) VALUES (NEW.n);
             WITH fresh AS (SELECT gen_random_uuid() AS id)
             UPDATE drawn SET twin = (SELECT id FROM fresh) WHERE n = NEW.n;",
        ] {
            let rows = trigger_rows("unused INT;", body, &options);
            assert_eq!(rows.len(), 2, "{body}");
            let mut seen = HashSet::new();
            for (id, twin) in &rows {
                let twin = twin.as_ref().expect("a stored twin");
                assert_version_4(id);
                assert_version_4(twin);
                seen.extend([id, twin]);
            }
            assert_eq!(seen.len(), 4, "{body}");
        }
    }
}

/// SQLite takes no `WITH` before an `UPDATE` in a trigger, so each read of
/// the CTE would draw a value of its own.
#[test]
fn a_generated_cte_read_twice_before_a_trigger_update_is_refused() {
    let error = translate_pg(
        &format!(
            "{DRAWN}
             CREATE FUNCTION draw() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 WITH fresh AS (SELECT gen_random_uuid() AS id)
                 UPDATE drawn SET id = (SELECT id FROM fresh), twin = (SELECT id FROM fresh);
                 RETURN NEW;
             END $$;
             CREATE TRIGGER draw AFTER INSERT ON numbers FOR EACH ROW EXECUTE FUNCTION draw();"
        ),
        &blob(),
    )
    .expect_err("two reads would answer two values")
    .to_string();
    assert!(error.contains("not deterministic"), "{error}");
}

#[test]
fn a_generated_value_reverses_to_gen_random_uuid() {
    for options in [blob(), text()] {
        let translator = BothCatalogs::default().sql(DRAWN).unwrap();
        let emitted = translate_pg(
            &format!("{DRAWN} INSERT INTO drawn (n, id) VALUES (1, gen_random_uuid());"),
            &options,
        )
        .unwrap();
        let reversed = translator.reverse_sql(emitted.last().unwrap(), &options).unwrap();
        let written = reversed.last().expect("a statement").to_string();
        assert!(written.contains("(1, gen_random_uuid())"), "{written}");
    }
}
