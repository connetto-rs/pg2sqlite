//! Parity for a key into its own table whose `ON UPDATE CASCADE` writes a
//! column of the referenced key, on a replica marking the writes the server
//! derives.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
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

diesel::define_sql_function! {
    /// Opens a marked write for `1` and closes one for `-1`.
    fn server_derived_write(step: diesel::sql_types::Integer) -> diesel::sql_types::Integer;
}

const SCHEMA: &str = "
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

const SEED: &str = "
INSERT INTO runs (organization_id, id, archived, parent_id, parent_archived) VALUES
    (1, 1, false, NULL, NULL),
    (1, 2, false, 1, false),
    (1, 3, false, 2, false),
    (1, 4, false, 3, false),
    (1, 5, false, 1, false),
    (1, 6, false, NULL, NULL),
    (1, 7, false, 6, false);
";

const WRITES: &[&str] = &[
    "UPDATE runs SET archived = true WHERE id = 1",
    "UPDATE runs SET archived = true WHERE id = 2",
    "UPDATE runs SET organization_id = 2 WHERE id = 1",
    "UPDATE runs SET id = 10 WHERE id = 1",
    "UPDATE runs SET organization_id = 3, archived = false WHERE id = 10",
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

/// The replica of [`SCHEMA`] holding [`SEED`], with `recursive_triggers`
/// set to `recursive_triggers`.
fn replica(recursive_triggers: &str) -> SqliteConnection {
    let script = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate(
            &Pg2SqliteOptions::default().with_server_derived_write_function("server_derived_write"),
        )
        .expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    server_derived_write_utils::register_nondeterministic_impl(&mut connection, |step: i32| step)
        .expect("register server_derived_write");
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
    connection.batch_execute(SEED).expect("seed the replica");
    connection
}

#[test]
fn rekeying_a_row_rekeys_every_descendant() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(&mut postgres, SCHEMA).expect("apply the schema");
    postgres_harness::apply(&mut postgres, SEED).expect("seed PostgreSQL");
    let mut replicas = [("OFF", replica("OFF")), ("ON", replica("ON"))];
    for write in WRITES {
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
