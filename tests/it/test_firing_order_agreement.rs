//! PostgreSQL witnesses for trigger and constraint order.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::{BothCatalogs, with_database};

diesel::table! {
    observed (id) {
        id -> Integer,
        value -> Integer,
    }
}

fn replica(schema: &str) -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate both catalogs");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    connection.batch_execute("PRAGMA foreign_keys = ON").expect("enable foreign keys");
    script.register_functions(&mut connection).expect("register functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).expect("apply translated statement");
    }
    connection
}

fn first_constraint(schema: &str, write: &str, expected: &str) {
    let server = with_database(|connection| {
        connection.batch_execute(schema).expect("create PostgreSQL schema");
        connection.batch_execute(write).expect_err("PostgreSQL refuses the row").to_string()
    });
    assert!(server.contains(expected), "{server}");
    let replica =
        replica(schema).batch_execute(write).expect_err("SQLite refuses the row").to_string();
    assert!(replica.contains(expected), "PostgreSQL {server}\nSQLite {replica}");
}

#[test]
fn plain_checks_refuse_in_name_order() {
    first_constraint(
        "CREATE TABLE checked (id INT PRIMARY KEY, value INT,
         CONSTRAINT z_check CHECK (value > 0),
         CONSTRAINT a_check CHECK (value > 1));",
        "INSERT INTO checked VALUES (1, -1)",
        "a_check",
    );
}

#[test]
fn an_unnamed_column_check_refuses_after_a_table_check_named_before_it() {
    first_constraint(
        "CREATE TABLE checked (id INT PRIMARY KEY, value INT CHECK (value > 5),
         CONSTRAINT z_check CHECK (value > 0),
         CONSTRAINT b_check CHECK (value > 1));",
        "INSERT INTO checked VALUES (1, -1)",
        "b_check",
    );
}

#[test]
fn clock_checks_refuse_in_name_order() {
    first_constraint(
        "CREATE TABLE checked (id INT PRIMARY KEY, value TIMESTAMPTZ,
         CONSTRAINT a_check CHECK (value < now()),
         CONSTRAINT z_check CHECK (value < now()));",
        "INSERT INTO checked VALUES (1, '9999-01-01 00:00:00+00')",
        "a_check",
    );
}

#[test]
fn before_triggers_fire_in_name_order() {
    let schema = "CREATE TABLE observed (id INT PRIMARY KEY, value INT NOT NULL);
        INSERT INTO observed VALUES (1, 0);
        CREATE TABLE source (id INT PRIMARY KEY);
        CREATE FUNCTION append_z() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN UPDATE observed SET value = value * 10 + 2; RETURN NEW; END $$;
        CREATE FUNCTION append_a() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN UPDATE observed SET value = value * 10 + 1; RETURN NEW; END $$;
        CREATE TRIGGER z_trigger BEFORE INSERT ON source FOR EACH ROW EXECUTE FUNCTION append_z();
        CREATE TRIGGER a_trigger BEFORE INSERT ON source FOR EACH ROW EXECUTE FUNCTION append_a();";
    let server: i32 = with_database(|connection| {
        connection.batch_execute(schema).expect("create PostgreSQL schema");
        connection.batch_execute("INSERT INTO source VALUES (1)").expect("insert PostgreSQL");
        observed::table.select(observed::value).first(connection).expect("read PostgreSQL")
    });
    assert_eq!(server, 12);
    let mut connection = replica(schema);
    connection.batch_execute("INSERT INTO source VALUES (1)").expect("insert SQLite");
    let replica: i32 =
        observed::table.select(observed::value).first(&mut connection).expect("read SQLite");
    assert_eq!(replica, server);
}

#[test]
fn dependent_new_assignments_witness_name_order_and_are_refused() {
    let schema = "CREATE TABLE observed (id INT PRIMARY KEY, value INT NOT NULL);
        CREATE FUNCTION append_z() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.value := NEW.value * 10 + 2; RETURN NEW; END $$;
        CREATE FUNCTION append_a() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.value := NEW.value * 10 + 1; RETURN NEW; END $$;
        CREATE TRIGGER z_trigger BEFORE INSERT ON observed FOR EACH ROW EXECUTE FUNCTION append_z();
        CREATE TRIGGER a_trigger BEFORE INSERT ON observed FOR EACH ROW EXECUTE FUNCTION append_a();";
    let server: i32 = with_database(|connection| {
        connection.batch_execute(schema).expect("create PostgreSQL schema");
        connection.batch_execute("INSERT INTO observed VALUES (1, 0)").expect("insert PostgreSQL");
        observed::table.select(observed::value).first(connection).expect("read PostgreSQL")
    });
    assert_eq!(server, 12);
    let refusal = BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("dependent assignments are refused")
        .to_string();
    assert!(
        refusal.contains("`z_trigger` reads NEW.value, which `a_trigger` assigns"),
        "{refusal}"
    );
}

#[test]
fn foreign_keys_refuse_in_creation_order() {
    first_constraint(
        "CREATE TABLE parent (id INT PRIMARY KEY);
         CREATE TABLE child (id INT PRIMARY KEY, first_id INT, second_id INT,
           CONSTRAINT z_key FOREIGN KEY (first_id) REFERENCES parent,
           CONSTRAINT a_key FOREIGN KEY (second_id) REFERENCES parent);
         CREATE FUNCTION clear_children() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN DELETE FROM child; RETURN OLD; END $$;
         CREATE TRIGGER z_clear AFTER DELETE ON parent FOR EACH ROW EXECUTE FUNCTION clear_children();
         INSERT INTO parent VALUES (1);
         INSERT INTO child VALUES (1, 1, 1);",
        "DELETE FROM parent WHERE id = 1",
        "z_key",
    );
}
