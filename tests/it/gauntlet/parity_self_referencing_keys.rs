//! Parity for keys into their own table whose `CASCADE` actions carry a write
//! through every descendant, on a replica marking the writes the server
//! derives.

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicI32, Ordering};

use diesel::{
    connection::SimpleConnection, pg::PgConnection, prelude::*, sqlite::SqliteConnection,
};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::postgres as postgres_harness;

diesel::table! {
    runs (organization_id, id) {
        organization_id -> Integer,
        id -> Integer,
        archived -> Bool,
        parent_id -> Nullable<Integer>,
        parent_archived -> Nullable<Bool>,
    }
}

diesel::table! {
    nodes (id) {
        id -> Integer,
    }
}

diesel::table! {
    procedures (id) {
        id -> Integer,
    }
}

diesel::table! {
    deleted (id) {
        id -> Integer,
        depth -> Integer,
    }
}

diesel::define_sql_function! {
    /// Opens a marked write for `1` and closes one for `-1`.
    fn server_derived_write(step: diesel::sql_types::Integer) -> diesel::sql_types::Integer;
}

diesel::define_sql_function! {
    /// How many marked writes are open.
    fn marked_depth() -> diesel::sql_types::Integer;
}

const RUNS: &str = "
CREATE TABLE runs (
    organization_id INTEGER NOT NULL,
    id INTEGER NOT NULL,
    archived BOOLEAN NOT NULL DEFAULT false,
    parent_id INTEGER,
    parent_archived BOOLEAN,
    PRIMARY KEY (organization_id, id),
    UNIQUE (organization_id, id, archived),
    FOREIGN KEY (organization_id, parent_id, parent_archived)
        REFERENCES runs (organization_id, id, archived) ON UPDATE CASCADE
);
";

const RUNS_SEED: &str = "
INSERT INTO runs (organization_id, id, archived, parent_id, parent_archived) VALUES
    (1, 1, false, NULL, NULL),
    (1, 2, false, 1, false),
    (1, 3, false, 2, false),
    (1, 4, false, 3, false),
    (1, 5, false, 1, false),
    (1, 6, false, NULL, NULL),
    (1, 7, false, 6, false);
";

const RUNS_WRITES: &[&str] = &[
    "UPDATE runs SET archived = true WHERE id = 1",
    "UPDATE runs SET archived = true WHERE id = 2",
    "UPDATE runs SET organization_id = 2 WHERE id = 1",
    "UPDATE runs SET id = 10 WHERE id = 1",
    "UPDATE runs SET organization_id = 3, archived = false WHERE id = 10",
];

const ONE_KEY: &str = "
CREATE TABLE nodes (
    id INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES nodes (id) ON DELETE CASCADE,
    origin_id INTEGER
);
";

const TWO_KEYS: &str = "
CREATE TABLE nodes (
    id INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES nodes (id) ON DELETE CASCADE,
    origin_id INTEGER REFERENCES nodes (id) ON DELETE CASCADE
);
";

const NODES_SEED: &str = "
INSERT INTO nodes (id, parent_id, origin_id) VALUES
    (1, NULL, NULL),
    (2, 1, NULL),
    (3, 2, NULL),
    (4, 3, NULL),
    (5, 4, NULL),
    (6, NULL, 3),
    (7, 6, NULL),
    (8, NULL, 7),
    (9, NULL, NULL),
    (10, 9, 1),
    (11, 10, NULL),
    (12, 9, NULL);
";

const NODES_WRITES: &[(&str, i32)] =
    &[("DELETE FROM nodes WHERE id = 1", 1), ("DELETE FROM nodes WHERE id = 9", 9)];

const PARENT_AND_ROOT: &str = "
CREATE TABLE procedures (
    id INTEGER PRIMARY KEY,
    root_id INTEGER NOT NULL,
    template_id INTEGER,
    parent_id INTEGER,
    parent_template_id INTEGER,
    UNIQUE (id, template_id),
    UNIQUE (id, root_id),
    FOREIGN KEY (parent_id, parent_template_id)
        REFERENCES procedures (id, template_id) ON DELETE CASCADE,
    FOREIGN KEY (parent_id, root_id) REFERENCES procedures (id, root_id) ON DELETE CASCADE
);
";

const PROCEDURES_SEED: &str = "
INSERT INTO procedures (id, root_id, template_id, parent_id, parent_template_id) VALUES
    (1, 1, 10, NULL, NULL),
    (2, 1, 20, 1, 10),
    (3, 1, 30, 2, 20),
    (4, 1, 40, 3, 30),
    (5, 1, NULL, 4, 40),
    (8, 1, 80, 5, NULL),
    (6, 6, 10, NULL, NULL),
    (7, 6, 20, 6, 10);
";

const PROCEDURES_WRITES: &[(&str, i32)] = &[
    ("DELETE FROM procedures WHERE id = 3", 3),
    ("DELETE FROM procedures WHERE id = 1", 1),
    ("DELETE FROM procedures WHERE id = 6", 6),
];

type Run = (i32, i32, bool, Option<i32>, Option<bool>);

macro_rules! rows {
    ($connection:expr) => {
        runs::table
            .select((
                runs::organization_id,
                runs::id,
                runs::archived,
                runs::parent_id,
                runs::parent_archived,
            ))
            .order(runs::id)
            .load::<Run>($connection)
            .expect("runs")
    };
}

macro_rules! ids {
    ($table:ident) => {
        |connection| {
            $table::table
                .select($table::id)
                .order($table::id)
                .load::<i32>(connection)
                .expect(stringify!($table))
        }
    };
}

/// A replica of `schema` holding `seed`, with `recursive_triggers` set to
/// `recursive_triggers`, and how many marked writes are open on it.
fn replica(
    schema: &str,
    seed: &str,
    recursive_triggers: &str,
) -> (SqliteConnection, Arc<AtomicI32>) {
    let script = Pg2Sqlite::default()
        .sql(schema)
        .expect("parse")
        .translate(
            &Pg2SqliteOptions::default().with_server_derived_write_function("server_derived_write"),
        )
        .expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    let depth = Arc::new(AtomicI32::new(0));
    let counted = Arc::clone(&depth);
    server_derived_write_utils::register_nondeterministic_impl(
        &mut connection,
        move |step: i32| counted.fetch_add(step, Ordering::Relaxed) + step,
    )
    .expect("register server_derived_write");
    let read = Arc::clone(&depth);
    marked_depth_utils::register_nondeterministic_impl(&mut connection, move || {
        read.load(Ordering::Relaxed)
    })
    .expect("register marked_depth");
    script.register_functions(&mut connection).expect("register helper functions");
    connection
        .batch_execute(&format!("PRAGMA recursive_triggers = {recursive_triggers};"))
        .expect("set recursive_triggers");
    for statement in script.iter() {
        // The translator's own statements, which no typed query expresses.
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection.batch_execute(seed).expect("seed the replica");
    (connection, depth)
}

/// Checks that each of `writes`, deleting the row it names, deletes on
/// replicas of `schema` the rows PostgreSQL deletes, each descendant in a
/// marked write, as `ids` reads the rows of `table` left.
fn deletes_every_descendant(
    schema: &str,
    seed: &str,
    table: &str,
    writes: &[(&str, i32)],
    postgres_ids: fn(&mut PgConnection) -> Vec<i32>,
    replica_ids: fn(&mut SqliteConnection) -> Vec<i32>,
) {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(&mut postgres, schema).expect("apply the schema");
    postgres_harness::apply(&mut postgres, seed).expect("seed PostgreSQL");
    let mut replicas = ["OFF", "ON"].map(|recursive_triggers| {
        let (mut connection, depth) = replica(schema, seed, recursive_triggers);
        // An observer of the replica alone, outside the translated schema.
        connection
            .batch_execute(&format!(
                "CREATE TABLE deleted (id INTEGER PRIMARY KEY, depth INTEGER NOT NULL);
                 CREATE TRIGGER {table}_deleted AFTER DELETE ON {table} BEGIN
                   INSERT INTO deleted VALUES (OLD.id, marked_depth());
                 END;"
            ))
            .expect("observe deletes");
        (recursive_triggers, connection, depth)
    });
    for (write, named) in writes {
        let before = postgres_ids(&mut postgres);
        postgres_harness::apply(&mut postgres, write).expect(write);
        let expected = postgres_ids(&mut postgres);
        let mut descendants: Vec<i32> =
            before.into_iter().filter(|id| *id != *named && !expected.contains(id)).collect();
        descendants.sort_unstable();
        for (recursive_triggers, connection, depth) in &mut replicas {
            let context = format!("{write} (recursive_triggers {recursive_triggers})");
            diesel::delete(deleted::table).execute(connection).expect("clear deletes");
            connection.batch_execute(write).unwrap_or_else(|error| panic!("{context}: {error}"));
            assert_eq!(replica_ids(connection), expected, "{context}");
            assert_eq!(depth.load(Ordering::Relaxed), 0, "{context}");
            let observed: Vec<(i32, i32)> = deleted::table
                .select((deleted::id, deleted::depth))
                .order(deleted::id)
                .load(connection)
                .expect("deleted rows");
            let unmarked: Vec<i32> =
                observed.iter().filter(|(_, depth)| *depth == 0).map(|(id, _)| *id).collect();
            let marked: Vec<i32> =
                observed.iter().filter(|(_, depth)| *depth > 0).map(|(id, _)| *id).collect();
            assert_eq!(unmarked, [*named], "{context}");
            assert_eq!(marked, descendants, "{context}");
        }
    }
}

#[test]
fn rekeying_a_row_rekeys_every_descendant() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(&mut postgres, RUNS).expect("apply the schema");
    postgres_harness::apply(&mut postgres, RUNS_SEED).expect("seed PostgreSQL");
    let mut replicas = ["OFF", "ON"].map(|recursive_triggers| {
        (recursive_triggers, replica(RUNS, RUNS_SEED, recursive_triggers).0)
    });
    for write in RUNS_WRITES {
        postgres_harness::apply(&mut postgres, write).expect(write);
        let expected = rows!(&mut postgres);
        for (recursive_triggers, connection) in &mut replicas {
            connection
                .batch_execute(write)
                .unwrap_or_else(|error| panic!("{write} ({recursive_triggers}): {error}"));
            assert_eq!(
                rows!(connection),
                expected,
                "{write} (recursive_triggers {recursive_triggers})"
            );
        }
    }
}

#[test]
fn deleting_a_row_deletes_every_descendant_through_its_key() {
    deletes_every_descendant(ONE_KEY, NODES_SEED, "nodes", NODES_WRITES, ids!(nodes), ids!(nodes));
}

#[test]
fn deleting_a_row_deletes_every_descendant_through_either_key() {
    deletes_every_descendant(TWO_KEYS, NODES_SEED, "nodes", NODES_WRITES, ids!(nodes), ids!(nodes));
}

#[test]
fn deleting_a_procedure_deletes_every_descendant_through_its_parent_and_root_keys() {
    deletes_every_descendant(
        PARENT_AND_ROOT,
        PROCEDURES_SEED,
        "procedures",
        PROCEDURES_WRITES,
        ids!(procedures),
        ids!(procedures),
    );
}
