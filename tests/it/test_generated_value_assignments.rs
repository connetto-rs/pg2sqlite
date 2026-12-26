use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{
    acting::ActingAs, catalogs::BothCatalogs, deployment::deployment, establish_connection,
};

diesel::table! {
    inputs (id) {
        id -> Integer,
    }
}

diesel::table! {
    audit (id) {
        id -> Integer,
    }
}

diesel::table! {
    observations (id) {
        id -> Integer,
        first_value -> Nullable<Binary>,
        second_value -> Nullable<Binary>,
        note -> Nullable<Text>,
    }
}

mod text_schema {
    diesel::table! {
        observations (id) {
            id -> Integer,
            first_value -> Nullable<Text>,
            second_value -> Nullable<Text>,
            note -> Nullable<Text>,
        }
    }
}

#[diesel::declare_sql_function]
extern "SQL" {
    fn counted_uuid_blob() -> diesel::sql_types::Binary;
    fn counted_uuid_text() -> diesel::sql_types::Text;
}

const SCHEMA: &str = "
    CREATE TABLE inputs (id INTEGER PRIMARY KEY);
    CREATE TABLE audit (id SERIAL PRIMARY KEY, note TEXT);
    CREATE TABLE entities (id UUID PRIMARY KEY);
    CREATE TABLE ownables (id UUID PRIMARY KEY REFERENCES entities(id));
    CREATE TABLE observations (
        id INTEGER PRIMARY KEY,
        first_value UUID,
        second_value UUID,
        note TEXT
    );
";

fn binary_value(sequence: usize) -> Vec<u8> {
    u128::try_from(sequence).unwrap().to_be_bytes().to_vec()
}

fn text_value(sequence: usize) -> String {
    format!("00000000-0000-0000-0000-{sequence:012x}")
}

fn options(representation: UuidRepresentation) -> Pg2SqliteOptions {
    let function = match representation {
        UuidRepresentation::Blob => "counted_uuid_blob",
        UuidRepresentation::Text => "counted_uuid_text",
    };
    Pg2SqliteOptions::default()
        .with_uuid_representation(representation)
        .with_uuid_function_name(function)
        .with_uuid_v7_function_name(function)
}

fn replica(
    declarations: &str,
    body: &str,
    helpers: &str,
    representation: UuidRepresentation,
) -> (SqliteConnection, Arc<AtomicUsize>) {
    let source = format!(
        "{SCHEMA}
        {helpers}
        CREATE FUNCTION capture_values() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE {declarations}
        BEGIN
            {body}
            RETURN NEW;
        END $$;
        CREATE TRIGGER capture_values AFTER INSERT ON inputs
        FOR EACH ROW EXECUTE FUNCTION capture_values();"
    );
    let translated = BothCatalogs::default()
        .sql(&source)
        .unwrap()
        .translate_to_sql(&options(representation))
        .unwrap();
    let mut connection = establish_connection();
    translated.register_functions(&mut connection).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let blob_calls = Arc::clone(&calls);
    counted_uuid_blob_utils::register_nondeterministic_impl(&mut connection, move || {
        binary_value(blob_calls.fetch_add(1, Ordering::Relaxed) + 1)
    })
    .unwrap();
    let text_calls = Arc::clone(&calls);
    counted_uuid_text_utils::register_nondeterministic_impl(&mut connection, move || {
        text_value(text_calls.fetch_add(1, Ordering::Relaxed) + 1)
    })
    .unwrap();
    for statement in translated.into_vec() {
        connection.batch_execute(&statement).unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    (connection, calls)
}

fn insert_input(connection: &mut SqliteConnection, identifier: i32) {
    diesel::insert_into(inputs::table)
        .values(inputs::id.eq(identifier))
        .execute(connection)
        .unwrap();
}

type ObservedPair = (Option<Vec<u8>>, Option<Vec<u8>>);

fn observed_values(connection: &mut SqliteConnection) -> Vec<ObservedPair> {
    observations::table
        .order(observations::id)
        .select((observations::first_value, observations::second_value))
        .load(connection)
        .unwrap()
}

#[test]
fn declaration_defaults_execute_once_in_declaration_order() {
    let (mut connection, calls) = replica(
        "first_id UUID DEFAULT uuidv7(); second_id UUID := uuidv7(); unused_id UUID DEFAULT uuidv7();",
        "
        INSERT INTO observations (id, first_value, second_value)
        VALUES (NEW.id, first_id, second_id);
        INSERT INTO observations (id, first_value, second_value)
        VALUES (NEW.id + 1, first_id, second_id);
    ",
        "",
        UuidRepresentation::Blob,
    );
    insert_input(&mut connection, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(
        observed_values(&mut connection),
        vec![
            (Some(binary_value(1)), Some(binary_value(2))),
            (Some(binary_value(1)), Some(binary_value(2))),
        ]
    );
}

#[test]
fn select_into_captures_all_targets_from_one_source_evaluation() {
    let (mut connection, calls) = replica(
        "first_id UUID; second_id UUID;",
        "
        SELECT uuidv7(), uuidv7() INTO first_id, second_id FROM audit
        WHERE id = NEW.id AND uuidv7() IS NOT NULL;
        INSERT INTO observations (id, first_value, second_value)
        VALUES (NEW.id, first_id, second_id);
        INSERT INTO observations (id, first_value, second_value)
        VALUES (NEW.id + 1, first_id, second_id);
    ",
        "",
        UuidRepresentation::Blob,
    );
    diesel::insert_into(audit::table).values(audit::id.eq(1)).execute(&mut connection).unwrap();
    insert_input(&mut connection, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(
        observed_values(&mut connection),
        vec![
            (Some(binary_value(2)), Some(binary_value(3))),
            (Some(binary_value(2)), Some(binary_value(3))),
        ]
    );
}

#[test]
fn conditional_generated_select_preserves_found_and_skips_untaken_reads() {
    let (mut connection, calls) = replica(
        "first_id UUID; second_id UUID;",
        "
        IF NEW.id > 1 THEN
            SELECT uuidv7() AS generated, uuidv7() INTO first_id, second_id
            FROM audit WHERE id = NEW.id ORDER BY id LIMIT 1;
            IF FOUND THEN
                INSERT INTO observations VALUES (NEW.id, first_id, second_id, 'found');
            ELSE
                INSERT INTO observations VALUES (NEW.id, first_id, second_id, 'missing');
            END IF;
        END IF;
        ",
        "",
        UuidRepresentation::Blob,
    );
    diesel::insert_into(audit::table).values(audit::id.eq(2)).execute(&mut connection).unwrap();
    for identifier in [1, 2, 3] {
        insert_input(&mut connection, identifier);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(
        observed_values(&mut connection),
        [(Some(binary_value(1)), Some(binary_value(2))), (None, None)]
    );
    let notes: Vec<Option<String>> = observations::table
        .order(observations::id)
        .select(observations::note)
        .load(&mut connection)
        .unwrap();
    assert_eq!(notes, [Some("found".to_owned()), Some("missing".to_owned())]);
}

#[test]
fn update_set_and_where_read_the_captured_value() {
    let (mut connection, calls) = replica(
        "generated_id UUID;",
        "
        generated_id := uuidv7();
        INSERT INTO observations (id, first_value) VALUES (NEW.id, generated_id);
        INSERT INTO audit (id) VALUES (NEW.id);
        UPDATE observations SET second_value = generated_id, note = 'matched'
        WHERE first_value = generated_id;
    ",
        "",
        UuidRepresentation::Blob,
    );
    diesel::insert_into(observations::table)
        .values((observations::id.eq(99), observations::first_value.eq(binary_value(99))))
        .execute(&mut connection)
        .unwrap();
    insert_input(&mut connection, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        observed_values(&mut connection),
        vec![(Some(binary_value(1)), Some(binary_value(1))), (Some(binary_value(99)), None),]
    );
    let notes = observations::table
        .order(observations::id)
        .select(observations::note)
        .load::<Option<String>>(&mut connection)
        .unwrap();
    assert_eq!(notes, vec![Some("matched".into()), None]);
}

const STANDALONE_FUNCTION: &str = "
    CREATE FUNCTION generated_pair() RETURNS TEXT LANGUAGE plpgsql AS $$
    DECLARE generated_id UUID;
    BEGIN
        generated_id := uuidv7();
        RETURN generated_id::text || generated_id::text;
    END $$;
";

#[test]
fn standalone_generated_scalar_function_is_refused() {
    let source = format!("{STANDALONE_FUNCTION} SELECT generated_pair();");
    let error = BothCatalogs::default()
        .sql(&source)
        .unwrap()
        .translate(&options(UuidRepresentation::Text))
        .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("generated_pair"), "{message}");
    assert!(message.contains("not a SQLite function"), "{message}");
}

#[test]
fn deployed_standalone_generated_table_function_is_refused() {
    let source = format!("{STANDALONE_FUNCTION} SELECT * FROM generated_pair();");
    let configured = options(UuidRepresentation::Text)
        .with_deployment(deployment(["postgres"], []))
        .acting_as("postgres");
    let error = BothCatalogs::default().sql(&source).unwrap().translate(&configured).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("generated_pair"), "{message}");
    assert!(message.contains("cannot be translated as the set it returns"), "{message}");
}

#[test]
fn local_generated_variable_assigned_to_new_remains_refused() {
    let source = "
        CREATE TABLE items (id UUID PRIMARY KEY);
        CREATE FUNCTION assign_generated_id() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE generated_id UUID;
        BEGIN
            generated_id := uuidv7();
            NEW.id := generated_id;
            RETURN NEW;
        END $$;
        CREATE TRIGGER assign_generated_id BEFORE INSERT ON items
        FOR EACH ROW EXECUTE FUNCTION assign_generated_id();
    ";
    assert!(
        BothCatalogs::default()
            .sql(source)
            .unwrap()
            .translate(&options(UuidRepresentation::Blob))
            .is_err()
    );
}

#[test]
fn transformed_copy_captures_its_complete_assignment_time_value() {
    let (mut connection, calls) = replica(
        "generated_id UUID; copied_text TEXT;",
        "
        generated_id := uuidv7();
        copied_text := generated_id::text || (SELECT count(*)::text FROM audit);
        INSERT INTO audit (id) VALUES (NEW.id);
        generated_id := uuidv7();
        INSERT INTO observations (id, first_value, second_value, note)
        VALUES (NEW.id, generated_id, generated_id, copied_text);
    ",
        "",
        UuidRepresentation::Text,
    );
    insert_input(&mut connection, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let values = text_schema::observations::table
        .select((text_schema::observations::first_value, text_schema::observations::note))
        .load::<(Option<String>, Option<String>)>(&mut connection)
        .unwrap();
    assert_eq!(values, vec![(Some(text_value(2)), Some(format!("{}0", text_value(1))))]);
}

#[test]
fn generated_expression_preserves_short_circuit_evaluation() {
    let (mut connection, calls) = replica(
        "generated_id UUID;",
        "
        generated_id := CASE WHEN NEW.id > 0 THEN uuidv7() ELSE NULL END;
        INSERT INTO observations (id, first_value, second_value)
        VALUES (NEW.id, generated_id, generated_id);
    ",
        "",
        UuidRepresentation::Blob,
    );
    insert_input(&mut connection, -1);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    insert_input(&mut connection, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        observed_values(&mut connection),
        vec![(None, None), (Some(binary_value(1)), Some(binary_value(1))),]
    );
}

#[test]
fn maintenance_captures_follow_source_branches_and_reassignments() {
    for statements in [
        "IF NEW.id > 0 THEN NEW.first_value := uuidv7(); END IF;
         NEW.second_value := NEW.first_value;",
        "IF NEW.id < 0 THEN NEW.first_value := NULL; ELSIF NEW.id > 0 THEN NEW.first_value := uuidv7(); END IF;
         NEW.second_value := NEW.first_value;",
        "IF NEW.id > 0 THEN
             NEW.first_value := uuidv7();
             NEW.first_value := uuidv7();
         END IF;
         NEW.second_value := NEW.first_value;",
    ] {
        let helpers = format!("
            CREATE FUNCTION maintain_values() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN {statements} RETURN NEW; END $$;
            CREATE TRIGGER maintain_values BEFORE INSERT ON observations
            FOR EACH ROW EXECUTE FUNCTION maintain_values();
        ");
        let (mut connection, calls) = replica(
            "", "INSERT INTO observations (id) VALUES (NEW.id);",
            &helpers, UuidRepresentation::Blob,
        );
        insert_input(&mut connection, -1);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{statements}");
        insert_input(&mut connection, 1);
        let expected = statements.matches("uuidv7()").count();
        assert_eq!(calls.load(Ordering::Relaxed), expected, "{statements}");
        let last_value = binary_value(expected);
        assert_eq!(observed_values(&mut connection), vec![
            (None, None), (Some(last_value.clone()), Some(last_value)),
        ], "{statements}");
    }
}

fn assert_stale_generated_guard_refused(body: &str) {
    let source = format!(
        "{SCHEMA}
        CREATE TABLE seen (k INTEGER PRIMARY KEY);
        CREATE FUNCTION identity_uuid(value UUID) RETURNS UUID LANGUAGE plpgsql AS $$
        BEGIN RETURN value; END $$;
        CREATE FUNCTION stale_guard() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE duplicate_id UUID;
        BEGIN {body} RETURN NEW; END $$;
        CREATE TRIGGER stale_guard AFTER INSERT ON inputs
        FOR EACH ROW EXECUTE FUNCTION stale_guard();
    "
    );
    let parsed = BothCatalogs::default().sql(&source).unwrap();
    let error = parsed
        .translate_to_sql(&options(UuidRepresentation::Blob))
        .expect_err("a generated capture under a rewritten guard must be refused");
    assert!(error.to_string().contains("an IF condition reads `seen`"), "{error}");
}

#[test]
fn stale_guard_refuses_generated_assignment_after_guarded_write() {
    assert_stale_generated_guard_refused(
        "
        IF NOT EXISTS (SELECT 1 FROM seen WHERE k = NEW.id) THEN
            INSERT INTO seen (k) VALUES (NEW.id);
            duplicate_id := uuidv7();
        END IF;
    ",
    );
}
