use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{catalogs::BothCatalogs, establish_connection};

diesel::table! {
    inputs (id) {
        id -> Integer,
    }
}

diesel::table! {
    children (id) {
        id -> Integer,
    }
}

diesel::table! {
    observations (event, phase) {
        event -> Integer,
        phase -> Integer,
        token -> Binary,
    }
}

diesel::table! {
    candidates (id) {
        id -> Integer,
    }
}

diesel::table! {
    pg2sqlite_definer_frames (id) {
        id -> BigInt,
        owner -> Text,
    }
}

diesel::table! {
    pg2sqlite_body_values (frame, iteration_site, iteration, slot) {
        frame -> BigInt,
        iteration_site -> BigInt,
        iteration -> BigInt,
        slot -> BigInt,
        value -> Nullable<Binary>,
    }
}

const TABLES: &str = "
CREATE TABLE inputs (id INTEGER PRIMARY KEY, tag INTEGER NOT NULL DEFAULT 0);
CREATE TABLE children (id INTEGER PRIMARY KEY);
CREATE TABLE observations (
    event INTEGER NOT NULL,
    phase INTEGER NOT NULL,
    token UUID NOT NULL,
    PRIMARY KEY (event, phase)
);
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("uuidv7")
}

fn generated_value(sequence: usize) -> Vec<u8> {
    u128::try_from(sequence).unwrap().to_be_bytes().to_vec()
}

fn replica(postgres: &str) -> (SqliteConnection, Arc<AtomicUsize>) {
    let translated = BothCatalogs::default().sql(postgres).unwrap().translate(&options()).unwrap();
    let mut connection = establish_connection();
    let calls = Arc::new(AtomicUsize::new(0));
    let function_calls = Arc::clone(&calls);
    connection
        .register_noarg_sql_function::<diesel::sql_types::Binary, Vec<u8>, _>(
            "uuidv7",
            diesel::sqlite::SqliteFunctionBehavior::empty(),
            move || generated_value(function_calls.fetch_add(1, Ordering::Relaxed) + 1),
        )
        .unwrap();
    // SQLite trigger reentry requires a vendor pragma.
    diesel::sql_query("PRAGMA recursive_triggers = ON").execute(&mut connection).unwrap();
    for statement in translated.into_vec() {
        let statement = statement.to_string();
        assert!(!statement.contains("pg2sqlite_body_frames"));
        // The translated schema contains DDL unavailable through the query DSL.
        diesel::sql_query(statement).execute(&mut connection).unwrap();
    }
    (connection, calls)
}

fn insert_input(connection: &mut SqliteConnection, identifier: i32) -> QueryResult<usize> {
    diesel::insert_into(inputs::table).values(inputs::id.eq(identifier)).execute(connection)
}

fn observed(connection: &mut SqliteConnection) -> Vec<(i32, i32, Vec<u8>)> {
    observations::table
        .order((observations::event, observations::phase))
        .select((observations::event, observations::phase, observations::token))
        .load(connection)
        .unwrap()
}

fn store_counts(connection: &mut SqliteConnection) -> (i64, i64) {
    (
        pg2sqlite_definer_frames::table.count().get_result(connection).unwrap(),
        pg2sqlite_body_values::table.count().get_result(connection).unwrap(),
    )
}

fn assert_empty_store(connection: &mut SqliteConnection) {
    assert_eq!(store_counts(connection), (0, 0));
}

fn nested_schema(child_exit: &str) -> String {
    format!(
        "CREATE TABLE inputs (id INTEGER PRIMARY KEY, tag INTEGER NOT NULL DEFAULT 0);
CREATE TABLE candidates (id INTEGER PRIMARY KEY);
CREATE TABLE children (id INTEGER PRIMARY KEY REFERENCES candidates(id));
CREATE TABLE observations (
    event INTEGER NOT NULL,
    phase INTEGER NOT NULL,
    token UUID NOT NULL,
    PRIMARY KEY (event, phase)
);
INSERT INTO candidates VALUES (1), (2), (3);
CREATE FUNCTION child_body() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE generated_id UUID;
BEGIN
    generated_id := uuidv7();
    INSERT INTO observations VALUES (NEW.id, 2, generated_id);
    {child_exit}
    RETURN NEW;
END $$;
CREATE TRIGGER child_body BEFORE INSERT ON children
FOR EACH ROW EXECUTE FUNCTION child_body();
CREATE FUNCTION parent_body() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE generated_id UUID;
BEGIN
    generated_id := uuidv7();
    INSERT INTO observations VALUES (NEW.id, 1, generated_id);
    INSERT INTO children VALUES (NEW.id);
    INSERT INTO observations VALUES (NEW.id, 3, generated_id);
    RETURN NEW;
END $$;
CREATE TRIGGER parent_body BEFORE INSERT ON inputs
FOR EACH ROW EXECUTE FUNCTION parent_body();"
    )
}

#[test]
fn child_cancellation_preserves_the_resuming_callers_value() {
    let (mut connection, calls) =
        replica(&nested_schema("IF generated_id IS NOT NULL THEN RETURN NULL; END IF;"));
    for identifier in 1..=2 {
        insert_input(&mut connection, identifier).unwrap();
        assert_empty_store(&mut connection);
    }
    assert_eq!(children::table.count().get_result::<i64>(&mut connection).unwrap(), 0);
    assert_eq!(inputs::table.count().get_result::<i64>(&mut connection).unwrap(), 2);
    assert_eq!(
        observed(&mut connection),
        vec![
            (1, 1, generated_value(1)),
            (1, 2, generated_value(2)),
            (1, 3, generated_value(1)),
            (2, 1, generated_value(3)),
            (2, 2, generated_value(4)),
            (2, 3, generated_value(3)),
        ]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

#[test]
fn success_cancellation_and_abort_leave_the_next_invocation_clean() {
    let postgres = format!(
        "{TABLES}
CREATE FUNCTION lifecycle() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE generated_id UUID;
BEGIN
    generated_id := uuidv7();
    IF NEW.id = 2 AND generated_id IS NOT NULL THEN RETURN NULL; END IF;
    INSERT INTO observations VALUES (NEW.id, 1, generated_id);
    IF NEW.id = 3 THEN RAISE EXCEPTION 'abort invocation'; END IF;
    INSERT INTO observations VALUES (NEW.id, 2, generated_id);
    RETURN NEW;
END $$;
CREATE TRIGGER lifecycle BEFORE INSERT ON inputs FOR EACH ROW EXECUTE FUNCTION lifecycle();"
    );
    let (mut connection, calls) = replica(&postgres);
    insert_input(&mut connection, 1).unwrap();
    assert_empty_store(&mut connection);
    insert_input(&mut connection, 2).unwrap();
    assert_empty_store(&mut connection);
    let error = insert_input(&mut connection, 3).unwrap_err();
    assert!(error.to_string().contains("abort invocation"));
    assert_empty_store(&mut connection);
    insert_input(&mut connection, 4).unwrap();
    assert_empty_store(&mut connection);
    assert_eq!(
        observed(&mut connection),
        vec![
            (1, 1, generated_value(1)),
            (1, 2, generated_value(1)),
            (4, 1, generated_value(4)),
            (4, 2, generated_value(4))
        ]
    );
    assert_eq!(
        inputs::table.select(inputs::id).order(inputs::id).load::<i32>(&mut connection).unwrap(),
        vec![1, 4]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

#[test]
fn maintenance_capture_refuses_whole_new_reads_after_instrumentation() {
    let postgres = "
CREATE TABLE inputs (id INTEGER PRIMARY KEY, tag TEXT);
CREATE FUNCTION maintain_row_text() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.tag := NEW::text;
    RETURN NEW;
END $$;
CREATE TRIGGER maintain_row_text BEFORE INSERT ON inputs
FOR EACH ROW EXECUTE FUNCTION maintain_row_text();";
    let parsed = BothCatalogs::default().sql(postgres).unwrap();
    let Err(error) = parsed.translate(&options()) else {
        panic!("whole-row maintenance capture must refuse translation");
    };
    assert!(error.to_string().contains("reads NEW after a field of it is assigned"));
}

fn loop_schema(body: &str, helpers: &str) -> String {
    format!(
        "{TABLES}
CREATE TABLE candidates (id INTEGER PRIMARY KEY);
{helpers}
CREATE FUNCTION loop_body() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE candidate_id INTEGER;
BEGIN
    {body}
    RETURN NEW;
END $$;
CREATE TRIGGER loop_body BEFORE INSERT ON inputs FOR EACH ROW EXECUTE FUNCTION loop_body();"
    )
}

fn seed_candidates(connection: &mut SqliteConnection) {
    for identifier in 1..=3 {
        diesel::insert_into(candidates::table)
            .values(candidates::id.eq(identifier))
            .execute(connection)
            .unwrap();
    }
}

const PER_ROW_HELPER: &str = "
CREATE FUNCTION check_generated(candidate_id INTEGER) RETURNS VOID LANGUAGE plpgsql AS $$
DECLARE generated_id UUID;
BEGIN
    generated_id := uuidv7();
    IF generated_id IS NULL THEN RAISE EXCEPTION 'missing generated value'; END IF;
    IF generated_id <> generated_id THEN RAISE EXCEPTION 'changed generated value'; END IF;
END $$;
";

#[test]
fn nested_loop_sites_preserve_outer_iteration_values() {
    let postgres = loop_schema(
        "FOR candidate_id IN SELECT candidate.id FROM candidates candidate ORDER BY candidate.id LOOP
            DECLARE outer_id UUID; inner_candidate INTEGER; BEGIN
                outer_id := uuidv7();
                FOR inner_candidate IN SELECT candidate.id FROM candidates candidate ORDER BY candidate.id LOOP
                    DECLARE inner_id UUID; BEGIN
                        inner_id := uuidv7();
                        IF outer_id IS NULL OR inner_id IS NULL OR outer_id = inner_id THEN
                            RAISE EXCEPTION 'aliased iteration values';
                        END IF;
                        IF outer_id <> outer_id OR inner_id <> inner_id THEN
                            RAISE EXCEPTION 'unstable iteration values';
                        END IF;
                    END;
                END LOOP;
                IF outer_id IS NULL OR outer_id <> outer_id THEN RAISE EXCEPTION 'lost outer value'; END IF;
            END;
        END LOOP;
        PERFORM check_generated(candidate.id) FROM candidates candidate ORDER BY candidate.id;",
        PER_ROW_HELPER,
    );
    let (mut connection, calls) = replica(&postgres);
    seed_candidates(&mut connection);
    insert_input(&mut connection, 1).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 15);
    assert_empty_store(&mut connection);
}

#[test]
fn external_or_fail_keeps_retained_slots_isolated_through_success_and_rollback() {
    let postgres = format!(
        "{TABLES}
CREATE FUNCTION partial_failure() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE generated_id UUID;
BEGIN
    generated_id := uuidv7();
    INSERT INTO observations VALUES (NEW.id, 1, generated_id);
    INSERT INTO observations VALUES (NEW.id, 2, generated_id);
    RETURN NEW;
END $$;
CREATE TRIGGER partial_failure BEFORE INSERT ON inputs
FOR EACH ROW EXECUTE FUNCTION partial_failure();"
    );
    let (mut connection, calls) = replica(&postgres);
    for identifier in 1..=2 {
        diesel::insert_into(observations::table)
            .values((
                observations::event.eq(identifier),
                observations::phase.eq(2),
                observations::token.eq(generated_value(99)),
            ))
            .execute(&mut connection)
            .unwrap();
        // OR FAIL retains writes and has no Diesel insert builder.
        let error = diesel::sql_query("INSERT OR FAIL INTO inputs (id) VALUES (?)")
            .bind::<diesel::sql_types::Integer, _>(identifier)
            .execute(&mut connection)
            .unwrap_err();
        assert!(matches!(
            error,
            diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _
            )
        ));
    }
    let retained_counts = store_counts(&mut connection);
    assert!(retained_counts.0 > 0);
    assert!(retained_counts.1 > 0);
    let retained_values = pg2sqlite_body_values::table
        .order((
            pg2sqlite_body_values::frame,
            pg2sqlite_body_values::iteration_site,
            pg2sqlite_body_values::iteration,
            pg2sqlite_body_values::slot,
        ))
        .select((
            pg2sqlite_body_values::frame,
            pg2sqlite_body_values::iteration_site,
            pg2sqlite_body_values::iteration,
            pg2sqlite_body_values::slot,
            pg2sqlite_body_values::value,
        ))
        .load::<(i64, i64, i64, i64, Option<Vec<u8>>)>(&mut connection)
        .unwrap();
    insert_input(&mut connection, 3).unwrap();
    assert_eq!(store_counts(&mut connection), retained_counts);
    let rolled_back = connection.transaction::<(), diesel::result::Error, _>(|connection| {
        insert_input(connection, 4)?;
        Err(diesel::result::Error::RollbackTransaction)
    });
    assert!(matches!(rolled_back, Err(diesel::result::Error::RollbackTransaction)));
    insert_input(&mut connection, 5).unwrap();
    assert_eq!(store_counts(&mut connection), retained_counts);
    assert_eq!(
        observed(&mut connection),
        vec![
            (1, 1, generated_value(1)),
            (1, 2, generated_value(99)),
            (2, 1, generated_value(2)),
            (2, 2, generated_value(99)),
            (3, 1, generated_value(3)),
            (3, 2, generated_value(3)),
            (5, 1, generated_value(5)),
            (5, 2, generated_value(5)),
        ]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    assert_eq!(
        pg2sqlite_body_values::table
            .order((
                pg2sqlite_body_values::frame,
                pg2sqlite_body_values::iteration_site,
                pg2sqlite_body_values::iteration,
                pg2sqlite_body_values::slot,
            ))
            .select((
                pg2sqlite_body_values::frame,
                pg2sqlite_body_values::iteration_site,
                pg2sqlite_body_values::iteration,
                pg2sqlite_body_values::slot,
                pg2sqlite_body_values::value,
            ))
            .load::<(i64, i64, i64, i64, Option<Vec<u8>>)>(&mut connection)
            .unwrap(),
        retained_values
    );
}

#[test]
fn a_dispatcher_rolled_back_is_created_again_with_its_trigger() {
    let schema = loop_schema(
        "PERFORM check_generated(candidate.id) FROM candidates candidate ORDER BY candidate.id;",
        PER_ROW_HELPER,
    );
    let (tables, trigger) = schema.split_at(schema.find("CREATE TRIGGER").expect("a trigger"));
    let (mut connection, calls) =
        replica(&format!("{tables} BEGIN; {trigger} ROLLBACK; {trigger}"));
    seed_candidates(&mut connection);
    insert_input(&mut connection, 1).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_empty_store(&mut connection);
}
