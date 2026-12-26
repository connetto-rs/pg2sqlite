//! The size of the triggers running the foreign key actions of one table.

use std::collections::BTreeMap;

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    acting::ActingAs, catalogs::BothCatalogs, deployment::deployment, raw_query::query,
};

diesel::define_sql_function! {
    /// Whether the connection applies rows the server delivers.
    fn cascade_delivery() -> diesel::sql_types::Bool;
}

/// `parents`, whose rows a policy may hide, referenced by `children` tables
/// under row-level security, with a trigger assigning a referenced column and
/// one running after the write.
fn schema(children: usize) -> String {
    let referencing = (0..children)
        .map(|child| {
            format!(
                "CREATE TABLE child_{child} (id INT PRIMARY KEY, tenant INT, parent INT,
                     archived BOOLEAN,
                     FOREIGN KEY (tenant, parent, archived)
                         REFERENCES parents (tenant, id, archived)
                         ON UPDATE CASCADE ON DELETE CASCADE);
                 GRANT SELECT, INSERT, UPDATE, DELETE ON child_{child} TO app;
                 ALTER TABLE child_{child} ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY child_{child}_read ON child_{child} TO app USING (id > 0);\n"
            )
        })
        .collect::<Vec<_>>()
        .concat();
    format!(
        "CREATE ROLE app;
         CREATE TABLE parents (tenant INT NOT NULL, id INT PRIMARY KEY,
             archived BOOLEAN NOT NULL, stamped TEXT, UNIQUE (tenant, id, archived));
         CREATE TABLE log (id INT PRIMARY KEY, seen TEXT);
         {referencing}
         CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.archived := NEW.stamped IS NOT NULL; RETURN NEW; END $$;
         CREATE TRIGGER parents_stamp BEFORE UPDATE ON parents
             FOR EACH ROW EXECUTE FUNCTION stamp();
         CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE log SET seen = NEW.stamped WHERE id = NEW.id; RETURN NEW; END $$;
         CREATE TRIGGER parents_audit AFTER UPDATE ON parents
             FOR EACH ROW EXECUTE FUNCTION audit();
         ALTER TABLE parents ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, INSERT, UPDATE, DELETE ON parents, log TO app;
         CREATE POLICY parents_read ON parents TO app
             USING (stamped IS DISTINCT FROM 'hidden');"
    )
}

fn replica(children: usize) -> SqliteConnection {
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["app"], []))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("cascade_delivery")
        .with_delivery_function("cascade_delivery")
        .acting_as("app");
    let script = BothCatalogs::default()
        .sql(&schema(children))
        .expect("parse")
        .translate_to_sql(&options)
        .expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    cascade_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("register the delivery function");
    script.register_functions(&mut connection).expect("register the helper functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// The opcodes of each trigger program running after `statement` writes
/// `parents`, by trigger name.
fn programs(connection: &mut SqliteConnection, statement: &str) -> BTreeMap<String, usize> {
    let mut sizes = BTreeMap::new();
    let mut program = String::new();
    for row in query(connection, &format!("EXPLAIN {statement}"), []).expect("explain") {
        if row.get::<String>(1) == "Init" {
            program = row
                .get::<Option<String>>(5)
                .and_then(|name| name.strip_prefix("-- TRIGGER ").map(str::to_owned))
                .unwrap_or_default();
        }
        *sizes.entry(program.clone()).or_default() += 1;
    }
    sizes.retain(|name, _| name.starts_with("parents_pg2sqlite_after_"));
    sizes
}

/// However many tables reference one, no program running their actions comes
/// near `SQLITE_LIMIT_VDBE_OP`, and every action runs.
#[test]
fn many_referencing_tables_split_the_cascade_triggers() {
    const CHILDREN: usize = 150;
    let mut connection = replica(CHILDREN);
    connection
        .batch_execute("INSERT INTO parents_rls VALUES (1, 1, 0, NULL), (1, 2, 0, NULL)")
        .expect("parents");
    for child in 0..CHILDREN {
        connection
            .batch_execute(&format!(
                "INSERT INTO child_{child}_rls VALUES (1, 1, 1, 0), (2, 1, 2, 0)"
            ))
            .expect("children");
    }
    let (update, delete) = (
        "UPDATE parents_rls SET tenant = 3, stamped = 'x' WHERE id = 1",
        "DELETE FROM parents_rls WHERE id = 2",
    );
    for (statement, steps) in [(update, true), (delete, false)] {
        let programs = programs(&mut connection, statement);
        assert_eq!(programs.len() > 1, steps, "{statement} runs steps: {programs:?}");
        assert!(programs.values().all(|size| *size < 12_800), "{statement}: {programs:?}");
        connection.batch_execute(statement).expect("write the parent");
    }
    for child in 0..CHILDREN {
        let rows = query(
            &mut connection,
            &format!("SELECT id || ':' || tenant || ':' || archived FROM child_{child}_rls"),
            [],
        )
        .expect("read the child");
        let rows: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(rows, ["1:3:1"], "child_{child}");
    }
}

/// SQLite refuses a program past `SQLITE_LIMIT_VDBE_OP`, 25,000 opcodes on a
/// connection holding untrusted input.
#[test]
fn a_referencing_table_adds_its_own_write_to_the_cascade_triggers() {
    let (mut few, mut many) = (replica(5), replica(25));
    for (statement, trigger, most) in [
        (
            "UPDATE parents_rls SET tenant = 3, id = 4, stamped = 'x' WHERE id = 1",
            "parents_pg2sqlite_after_update",
            90,
        ),
        ("DELETE FROM parents_rls WHERE id = 1", "parents_pg2sqlite_after_delete", 25),
    ] {
        let (few, many) = (programs(&mut few, statement), programs(&mut many, statement));
        assert_eq!(many.keys().collect::<Vec<_>>(), [trigger], "{statement}");
        let added = (many[trigger] - few[trigger]) / 20;
        assert!(added <= most, "{trigger} grows by {added} opcodes per referencing table");
    }
}
