//! A statement a trigger runs only under a condition keeps the rows it writes
//! when that condition fails, even when it aggregates without `GROUP BY` and
//! so reads one row whatever its `WHERE` keeps. Each expected outcome was
//! measured on PostgreSQL 18.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::support::fixtures::apply_fixture;

diesel::table! {
    /// What the triggers saw.
    log (rowid) {
        /// SQLite's row id.
        rowid -> Integer,
        /// The value a trigger recorded.
        seen -> Integer,
    }
}

const TABLES: &str = "CREATE TABLE log (seen INT);
     CREATE TABLE users (id INT PRIMARY KEY, name TEXT);";

/// What `log` holds after `writes` run on the replica of `pg`.
fn seen_after(pg: &str, writes: &str) -> Vec<i32> {
    let mut connection: SqliteConnection =
        apply_fixture(pg, &Pg2SqliteOptions::default()).expect("the fixture translates");
    connection.batch_execute(writes).expect("the writes run");
    log::table.select(log::seen).order(log::rowid).load(&mut connection).expect("read the log")
}

#[test]
fn a_merged_member_off_its_columns_writes_no_aggregate_row() {
    let pg = format!(
        "{TABLES}
         CREATE FUNCTION one() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log SELECT count(*) FROM users WHERE id = NEW.id; RETURN NULL; END $$;
         CREATE FUNCTION two() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log VALUES (2); RETURN NULL; END $$;
         CREATE TRIGGER \"Named\" AFTER UPDATE OF name ON users
           FOR EACH ROW EXECUTE FUNCTION one();
         CREATE TRIGGER plain AFTER UPDATE ON users FOR EACH ROW EXECUTE FUNCTION two();"
    );
    assert_eq!(seen_after(&pg, "INSERT INTO users VALUES (1, 'a'); UPDATE users SET id = 2;"), [2]);
}

#[test]
fn an_if_branch_not_taken_writes_no_aggregate_row() {
    let pg = format!(
        "{TABLES}
         CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.name IS DISTINCT FROM OLD.name THEN
             INSERT INTO log SELECT count(*) FROM users WHERE id = NEW.id;
           END IF;
           IF NEW.name IS DISTINCT FROM OLD.name THEN
             INSERT INTO log SELECT coalesce(max(id), -1) FROM users WHERE id = NEW.id;
           END IF;
           RETURN NULL;
         END $$;
         CREATE TRIGGER audit AFTER UPDATE ON users FOR EACH ROW EXECUTE FUNCTION audit();"
    );
    assert_eq!(
        seen_after(
            &pg,
            "INSERT INTO users VALUES (1, 'a'); UPDATE users SET id = 2;
             UPDATE users SET name = 'b';",
        ),
        [1, 2]
    );
}
