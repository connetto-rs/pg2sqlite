extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Mutex;

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2SqliteOptions, Placement, UuidRepresentation};

use crate::helpers::{catalogs::BothCatalogs, establish_connection};

diesel::table! {
    inputs (id) {
        id -> Integer,
    }
}

diesel::table! {
    outputs (id) {
        id -> Integer,
        token -> Binary,
        note -> Text,
    }
}

diesel::table! {
    observed (id) {
        id -> Integer,
        depth -> Integer,
    }
}

mod main_catalogue {
    diesel::table! {
        main.sqlite_master (name) {
            name -> Text,
        }
    }
}

mod attached_catalogue {
    diesel::table! {
        shared.sqlite_master (name) {
            name -> Text,
        }
    }

    diesel::table! {
        shared.outputs_pg2sqlite_shared (id) {
            id -> Integer,
            token -> Binary,
            note -> Text,
        }
    }
}

#[diesel::declare_sql_function]
extern "SQL" {
    fn counted_policy_uuid() -> diesel::sql_types::Binary;
    fn derived_policy(step: diesel::sql_types::Integer) -> diesel::sql_types::Integer;
    fn policy_depth() -> diesel::sql_types::Integer;
    fn policy_write_exempt() -> diesel::sql_types::Bool;
}

const TABLES: &str = "
    CREATE TABLE inputs (id INTEGER PRIMARY KEY);
    CREATE TABLE outputs (id INTEGER PRIMARY KEY, token UUID NOT NULL, note TEXT NOT NULL);
";

fn value(sequence: usize) -> Vec<u8> {
    u128::try_from(sequence).unwrap().to_be_bytes().to_vec()
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("counted_policy_uuid")
}

struct Replica {
    connection: SqliteConnection,
    calls: Arc<AtomicUsize>,
    depth: Arc<AtomicI32>,
    marks: Arc<Mutex<Vec<i32>>>,
    generation_depths: Arc<Mutex<Vec<i32>>>,
}

impl Replica {
    fn new(source: &str, options: &Pg2SqliteOptions, attached: bool) -> Self {
        let script =
            BothCatalogs::default().sql(source).unwrap().translate_to_sql(options).unwrap();
        let mut connection = establish_connection();
        if attached {
            connection.batch_execute("ATTACH ':memory:' AS shared").unwrap();
        }
        script.register_functions(&mut connection).unwrap();
        policy_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let depth = Arc::new(AtomicI32::new(0));
        let marks = Arc::new(Mutex::new(Vec::new()));
        let generation_depths = Arc::new(Mutex::new(Vec::new()));
        {
            let calls = Arc::clone(&calls);
            let depth = Arc::clone(&depth);
            let generation_depths = Arc::clone(&generation_depths);
            counted_policy_uuid_utils::register_nondeterministic_impl(&mut connection, move || {
                generation_depths.lock().unwrap().push(depth.load(Ordering::Relaxed));
                value(calls.fetch_add(1, Ordering::Relaxed) + 1)
            })
            .unwrap();
        }
        {
            let depth = Arc::clone(&depth);
            let marks = Arc::clone(&marks);
            derived_policy_utils::register_nondeterministic_impl(
                &mut connection,
                move |step: i32| {
                    marks.lock().unwrap().push(step);
                    depth.fetch_add(step, Ordering::Relaxed) + step
                },
            )
            .unwrap();
        }
        {
            let depth = Arc::clone(&depth);
            policy_depth_utils::register_nondeterministic_impl(&mut connection, move || {
                depth.load(Ordering::Relaxed)
            })
            .unwrap();
        }
        for statement in script.into_vec() {
            connection.batch_execute(&statement).unwrap();
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        Self { connection, calls, depth, marks, generation_depths }
    }

    fn insert(&mut self, identifier: i32) {
        diesel::insert_into(inputs::table)
            .values(inputs::id.eq(identifier))
            .execute(&mut self.connection)
            .unwrap();
    }

    fn outputs(&mut self) -> Vec<(i32, Vec<u8>, String)> {
        outputs::table.order(outputs::id).load(&mut self.connection).unwrap()
    }
}

fn capture_source(body: &str) -> String {
    format!(
        "{TABLES}
        CREATE FUNCTION capture_policy_value() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE generated UUID;
        BEGIN
            {body}
            RETURN NULL;
        END $$;
        CREATE TRIGGER capture_policy_value AFTER INSERT ON inputs
            FOR EACH ROW EXECUTE FUNCTION capture_policy_value();"
    )
}

#[test]
fn internal_generated_storage_does_not_add_derived_write_marks() {
    let source = capture_source(
        "generated := uuidv7();
        INSERT INTO outputs VALUES (NEW.id, generated, 'derived');
        generated := uuidv7();",
    );
    let mut replica = Replica::new(
        &source,
        &options().with_server_derived_write_function("derived_policy"),
        false,
    );
    replica
        .connection
        .batch_execute(
            "CREATE TABLE observed (id INTEGER PRIMARY KEY, depth INTEGER NOT NULL);
        CREATE TRIGGER outputs_observed AFTER INSERT ON outputs BEGIN
            INSERT INTO observed VALUES (NEW.id, policy_depth());
        END;",
        )
        .unwrap();
    replica.insert(1);
    assert_eq!(replica.outputs(), [(1, value(1), "derived".to_owned())]);
    assert_eq!(replica.calls.load(Ordering::Relaxed), 2);
    assert_eq!(*replica.marks.lock().unwrap(), [1, -1]);
    assert_eq!(*replica.generation_depths.lock().unwrap(), [0, 0]);
    assert_eq!(replica.depth.load(Ordering::Relaxed), 0);
    diesel::insert_into(outputs::table)
        .values((outputs::id.eq(2), outputs::token.eq(value(3)), outputs::note.eq("application")))
        .execute(&mut replica.connection)
        .unwrap();
    let rows: Vec<(i32, i32)> =
        observed::table.order(observed::id).load(&mut replica.connection).unwrap();
    assert_eq!(rows, [(1, 1), (2, 0)]);
    assert_eq!(*replica.marks.lock().unwrap(), [1, -1]);
}

#[test]
fn generated_assignment_preserves_true_and_false_found() {
    let source = capture_source(
        "PERFORM 1 FROM inputs WHERE id = NEW.id AND id = 1;
        generated := uuidv7();
        IF FOUND THEN
            INSERT INTO outputs VALUES (NEW.id, generated, 'found');
        ELSE
            INSERT INTO outputs VALUES (NEW.id, generated, 'missing');
        END IF;",
    );
    let mut replica = Replica::new(&source, &options(), false);
    replica.insert(1);
    replica.insert(2);
    assert_eq!(
        replica.outputs(),
        [(1, value(1), "found".to_owned()), (2, value(2), "missing".to_owned())]
    );
    assert_eq!(replica.calls.load(Ordering::Relaxed), 2);
}

#[test]
fn attached_generated_body_storage_stays_in_main_and_out_of_the_manifest() {
    let source = capture_source(
        "generated := uuidv7();
        INSERT INTO outputs VALUES (NEW.id, generated, 'derived');",
    );
    let options = options()
        .with_server_derived_write_function("derived_policy")
        .with_attached_tables("shared", ["outputs"]);
    let manifest = BothCatalogs::default()
        .sql(&source)
        .unwrap()
        .translation_manifest(&options)
        .unwrap()
        .tables;
    let mut logical_names: Vec<&str> =
        manifest.iter().map(|entry| entry.logical.as_str()).collect();
    logical_names.sort_unstable();
    assert_eq!(logical_names, ["inputs", "outputs"]);
    let output = manifest.iter().find(|entry| entry.logical == "outputs").unwrap();
    assert_eq!(output.logical_placement, Placement::Temp);
    assert_eq!(output.physical_placement, Placement::Attached);
    assert_eq!(output.overlay.as_deref(), Some("outputs_pg2sqlite_overlay"));

    let mut replica = Replica::new(&source, &options, true);
    let storage_names = ["pg2sqlite_body_values", "pg2sqlite_definer_frames"];
    let stored_in_main: Vec<String> = main_catalogue::sqlite_master::table
        .select(main_catalogue::sqlite_master::name)
        .filter(main_catalogue::sqlite_master::name.eq_any(storage_names))
        .order(main_catalogue::sqlite_master::name)
        .load(&mut replica.connection)
        .unwrap();
    assert_eq!(stored_in_main, storage_names);
    let stored_in_attached: Vec<String> = attached_catalogue::sqlite_master::table
        .select(attached_catalogue::sqlite_master::name)
        .filter(attached_catalogue::sqlite_master::name.eq_any(storage_names))
        .load(&mut replica.connection)
        .unwrap();
    assert_eq!(stored_in_attached, Vec::<String>::new());
    assert_eq!(
        main_catalogue::sqlite_master::table
            .filter(main_catalogue::sqlite_master::name.eq("pg2sqlite_body_frames"))
            .count()
            .get_result::<i64>(&mut replica.connection)
            .unwrap(),
        0
    );
    replica.insert(1);
    replica.insert(2);
    assert_eq!(
        replica.outputs(),
        [(1, value(1), "derived".to_owned()), (2, value(2), "derived".to_owned())]
    );
    let shared_count: i64 = attached_catalogue::outputs_pg2sqlite_shared::table
        .count()
        .get_result(&mut replica.connection)
        .unwrap();
    assert_eq!(shared_count, 0);
    assert_eq!(replica.calls.load(Ordering::Relaxed), 2);
    assert_eq!(replica.depth.load(Ordering::Relaxed), 0);
}

#[test]
fn generated_helper_arguments_are_evaluated_once_and_survive_return() {
    for (assignment, argument) in [("", "uuidv7()"), ("generated := uuidv7();", "generated")] {
        let source = format!(
            "{}
            CREATE FUNCTION store_generated_argument(identifier INTEGER, token_value UUID)
            RETURNS UUID LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO outputs VALUES (identifier * 10, token_value, 'first');
                INSERT INTO outputs VALUES (identifier * 10 + 1, token_value, 'second');
                RETURN token_value;
            END $$;",
            capture_source(&format!(
                "{assignment}
                generated := store_generated_argument(NEW.id, {argument});
                INSERT INTO outputs VALUES (NEW.id * 10 + 2, generated, 'returned');"
            ))
        );
        let mut replica = Replica::new(&source, &options(), false);
        replica.insert(1);
        replica.insert(2);
        assert_eq!(
            replica.outputs(),
            [
                (10, value(1), "first".to_owned()),
                (11, value(1), "second".to_owned()),
                (12, value(1), "returned".to_owned()),
                (20, value(2), "first".to_owned()),
                (21, value(2), "second".to_owned()),
                (22, value(2), "returned".to_owned()),
            ],
            "{argument}"
        );
        assert_eq!(replica.calls.load(Ordering::Relaxed), 2, "{argument}");
    }
}

#[test]
fn helper_unnamed_parameter_is_refused() {
    let source = format!(
        "{}
        CREATE FUNCTION unnamed_argument(INTEGER) RETURNS VOID LANGUAGE plpgsql AS $$
        BEGIN RETURN; END $$;",
        capture_source("PERFORM unnamed_argument(1);")
    );
    let error =
        BothCatalogs::default().sql(&source).unwrap().translate_to_sql(&options()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("unnamed_argument"), "{message}");
    assert!(message.contains("declares a parameter only $n reaches"), "{message}");
}
