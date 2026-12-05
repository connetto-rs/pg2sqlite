//! Parity for `CHECK` and `NOT NULL` constraints reading a column that a
//! `BEFORE` row trigger assigns, which PostgreSQL judges on the row the
//! trigger returns and the replica on the row once its `AFTER` rewrite of the
//! trigger has run.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use postgres_harness::{Outcome, apply, fresh_database};

use super::harness::execute_ddl;
use crate::{helpers, helpers::postgres as postgres_harness};

mod schema {
    diesel::table! {
        nodes (id) {
            id -> Integer,
            parent_id -> Nullable<Integer>,
            archived_at -> Nullable<Text>,
            parent_archived -> Bool,
            inherits_archive -> Bool,
            archived -> Bool,
        }
    }
    diesel::table! {
        items (id) {
            id -> Integer,
            name -> Text,
            slug -> Nullable<Text>,
        }
    }
    diesel::table! {
        stamps (id) {
            id -> Integer,
        }
    }
}

use schema::{items, nodes, stamps};

const SCHEMA: &str = "
CREATE TABLE nodes (
  id INT PRIMARY KEY,
  parent_id INT,
  archived_at TEXT,
  parent_archived BOOLEAN NOT NULL DEFAULT FALSE,
  inherits_archive BOOLEAN NOT NULL DEFAULT FALSE,
  archived BOOLEAN GENERATED ALWAYS AS (archived_at IS NOT NULL OR inherits_archive) STORED NOT NULL,
  UNIQUE (id, archived),
  CHECK (inherits_archive = parent_archived),
  FOREIGN KEY (parent_id, parent_archived) REFERENCES nodes (id, archived)
    ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED
);
CREATE FUNCTION inherit_archive() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.inherits_archive := NEW.parent_archived;
  RETURN NEW;
END
$$;
CREATE TRIGGER nodes_inherit_archive BEFORE UPDATE OF parent_archived ON nodes
  FOR EACH ROW WHEN (OLD.parent_archived IS DISTINCT FROM NEW.parent_archived)
  EXECUTE FUNCTION inherit_archive();
CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL, slug TEXT NOT NULL,
  CHECK (slug = name || '!'));
CREATE FUNCTION fill_slug() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.slug := NEW.name || '!';
  RETURN NEW;
END
$$;
CREATE TRIGGER items_fill_slug BEFORE INSERT OR UPDATE ON items
  FOR EACH ROW EXECUTE FUNCTION fill_slug();
CREATE TABLE stamps (id INT PRIMARY KEY, stamped_at TIMESTAMPTZ,
  CHECK (stamped_at IS NOT NULL AND stamped_at <= now()));
CREATE FUNCTION stamp() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.stamped_at := now();
  RETURN NEW;
END
$$;
CREATE TRIGGER stamps_stamp BEFORE INSERT ON stamps
  FOR EACH ROW EXECUTE FUNCTION stamp();
";

#[derive(Debug, Clone, Copy)]
enum Step {
    Node { id: i32, parent_id: Option<i32> },
    Archive { id: i32 },
    ParentArchived { id: i32 },
    InheritsArchive { id: i32 },
    Item { id: i32, slug: Option<&'static str> },
    Slug { id: i32, slug: Option<&'static str> },
    Stamp { id: i32 },
    Read,
}

macro_rules! runner {
    ($name:ident, $connection:ty) => {
        struct $name {
            connection: $connection,
        }

        impl $name {
            fn step(&mut self, step: Step) -> Outcome {
                let connection = &mut self.connection;
                match step {
                    Step::Node { id, parent_id } => {
                        Outcome::of(
                            &diesel::insert_into(nodes::table)
                                .values((nodes::id.eq(id), nodes::parent_id.eq(parent_id)))
                                .execute(connection),
                        )
                    }
                    Step::Archive { id } => {
                        Outcome::of(
                            &diesel::update(nodes::table.find(id))
                                .set(nodes::archived_at.eq("2000-01-01"))
                                .execute(connection),
                        )
                    }
                    Step::ParentArchived { id } => {
                        Outcome::of(
                            &diesel::update(nodes::table.find(id))
                                .set(nodes::parent_archived.eq(true))
                                .execute(connection),
                        )
                    }
                    Step::InheritsArchive { id } => {
                        Outcome::of(
                            &diesel::update(nodes::table.find(id))
                                .set(nodes::inherits_archive.eq(true))
                                .execute(connection),
                        )
                    }
                    Step::Item { id, slug } => {
                        Outcome::of(
                            &diesel::insert_into(items::table)
                                .values((
                                    items::id.eq(id),
                                    items::name.eq("item"),
                                    items::slug.eq(slug),
                                ))
                                .execute(connection),
                        )
                    }
                    Step::Slug { id, slug } => {
                        Outcome::of(
                            &diesel::update(items::table.find(id))
                                .set(items::slug.eq(slug))
                                .execute(connection),
                        )
                    }
                    Step::Stamp { id } => {
                        Outcome::of(
                            &diesel::insert_into(stamps::table)
                                .values(stamps::id.eq(id))
                                .execute(connection),
                        )
                    }
                    Step::Read => {
                        let nodes: Vec<(i32, Option<i32>, Option<String>, bool, bool, bool)> =
                            nodes::table.order(nodes::id).load(connection).expect("read nodes");
                        let items: Vec<(i32, String, Option<String>)> =
                            items::table.order(items::id).load(connection).expect("read items");
                        Outcome::Rows(
                            nodes
                                .iter()
                                .map(|row| format!("{row:?}"))
                                .chain(items.iter().map(|row| format!("{row:?}")))
                                .collect(),
                        )
                    }
                }
            }
        }
    };
}

runner!(SourceRunner, PgConnection);
runner!(ReplicaRunner, SqliteConnection);

fn assert_agree(steps: &[Step]) {
    let mut source = SourceRunner { connection: fresh_database() };
    apply(&mut source.connection, SCHEMA).expect("PostgreSQL applies the schema");
    let statements = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse the schema")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate the schema")
        .into_vec();
    let mut replica = ReplicaRunner { connection: helpers::establish_connection() };
    execute_ddl(&mut replica.connection, &statements);
    for &step in steps {
        assert_eq!(replica.step(step), source.step(step), "the engines disagree at {step:?}");
    }
}

#[test]
fn a_cascaded_row_is_checked_after_its_before_trigger_completes_it() {
    assert_agree(&[
        Step::Node { id: 1, parent_id: None },
        Step::Node { id: 2, parent_id: Some(1) },
        Step::Node { id: 3, parent_id: Some(2) },
        Step::Archive { id: 1 },
        Step::Read,
    ]);
}

#[test]
fn a_written_row_is_checked_after_its_before_trigger_completes_it() {
    assert_agree(&[
        Step::Node { id: 1, parent_id: None },
        Step::ParentArchived { id: 1 },
        Step::Read,
        Step::Item { id: 1, slug: None },
        Step::Item { id: 2, slug: Some("other") },
        Step::Slug { id: 1, slug: None },
        Step::Read,
    ]);
}

#[test]
fn a_row_its_before_trigger_leaves_broken_is_still_refused() {
    assert_agree(&[
        Step::Node { id: 1, parent_id: None },
        Step::InheritsArchive { id: 1 },
        Step::Read,
    ]);
}

#[test]
fn a_check_reading_the_clock_is_judged_after_its_before_trigger_completes_the_row() {
    assert_agree(&[Step::Stamp { id: 1 }]);
}
