//! Parity for `BEFORE INSERT` triggers assigning a value the row alone
//! decides, which the view computes before the row is stored, a guard on the
//! backing table refusing a row that does not hold it.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use postgres_harness::{ServerDatabase, apply, apply_each, fresh_database};

use super::harness::execute_ddl;
use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs, postgres as postgres_harness},
};

diesel::table! {
    items (id) {
        id -> Integer,
        tag -> Nullable<Text>,
        note -> Nullable<Text>,
    }
}

diesel::table! {
    seen (tag) {
        tag -> Text,
    }
}

diesel::table! {
    /// The replica's view, which holds a time as text.
    clocks (id) {
        id -> Integer,
        at -> Nullable<Text>,
    }
}

diesel::define_sql_function! {
    /// Whether the connection is applying the server's rows.
    fn delivery_exempt() -> diesel::sql_types::Bool;
}

type Row = (i32, Option<String>, Option<String>);

const TABLE: &str = "
    CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);
    GRANT SELECT, INSERT ON items TO app;
    ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY every_row ON items USING (true) WITH CHECK (true);";

/// Stamps a row that arrives with a tag, as a first archive time is.
const STAMP: &str = "
    CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
      IF NEW.tag IS NOT NULL THEN
        IF TG_OP = 'UPDATE' AND OLD.tag IS NOT NULL THEN
          NEW.tag := OLD.tag;
        ELSE
          NEW.tag := 'stamped';
        END IF;
      END IF;
      RETURN NEW;
    END $$;";

const STAMPED: &str = "CREATE TRIGGER items_stamp BEFORE INSERT OR UPDATE OF tag ON items
    FOR EACH ROW EXECUTE FUNCTION stamp();";

pub(super) fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_delivery_function("delivery_exempt")
}

/// The options of a replica that serves `app` alone.
fn acting_as_app() -> Pg2SqliteOptions {
    let deployment =
        sql_traits::structs::Deployment::new("web", ["app"], []).expect("a valid deployment");
    options().with_deployment(deployment).acting_as("app")
}

pub(super) fn delivering(connection: &mut SqliteConnection, delivered: bool) {
    delivery_exempt_utils::register_nondeterministic_impl(connection, move || delivered)
        .expect("register the delivery function");
}

struct Engines {
    batch: String,
    options: Pg2SqliteOptions,
    postgres: ServerDatabase,
    sqlite: SqliteConnection,
}

impl Engines {
    fn new(batch: &str, options: Pg2SqliteOptions) -> Self {
        let mut postgres = fresh_database();
        apply_each(postgres.connection(), batch)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the batch: {error}"));
        let mut sqlite = helpers::establish_connection();
        delivering(&mut sqlite, false);
        let batch = format!("CREATE ROLE app; CREATE ROLE web;{batch}");
        let translated = BothCatalogs::default().sql(&batch).expect("parse").translate(&options);
        execute_ddl(&mut sqlite, &translated.expect("translate").into_vec());
        let mut engines = Self { batch, options, postgres, sqlite };
        engines.agree_on_rows("the batch");
        apply(engines.postgres.connection(), "SET ROLE app").expect("act as app");
        engines
    }

    fn rows(&mut self) -> Vec<Row> {
        items::table.order(items::id).load(&mut self.sqlite).expect("read the replica")
    }

    fn agree_on_rows(&mut self, after: &str) {
        let expected: Vec<Row> =
            items::table.order(items::id).load(self.postgres.connection()).expect("read items");
        assert_eq!(self.rows(), expected, "after {after}");
    }

    /// Runs `dml` on both engines, which store the same rows.
    fn agree(&mut self, dml: &str) {
        apply(self.postgres.connection(), dml)
            .unwrap_or_else(|error| panic!("PostgreSQL refused {dml}: {error}"));
        self.replica(dml);
        self.agree_on_rows(dml);
    }

    /// Runs `dml` on the replica.
    fn replica(&mut self, dml: &str) {
        let schema =
            Pg2Sqlite::default().sql(&self.batch).expect("parse").build_schema().expect("schema");
        let translated = Pg2Sqlite::default()
            .sql(dml)
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &self.options)
            .expect("translate");
        for statement in translated.into_vec() {
            self.sqlite
                .batch_execute(&statement)
                .unwrap_or_else(|error| panic!("the replica refused {statement}: {error}"));
        }
    }

    /// Whether the backing table refuses a row holding another tag than the
    /// trigger assigns. Where it does not, it rewrites the row it stored.
    fn is_guarded(&mut self) -> bool {
        // The backing table has no name in PostgreSQL to translate from.
        let written = self
            .sqlite
            .batch_execute("INSERT INTO items_rls (id, tag, note) VALUES (900, 'mine', NULL)");
        match written {
            Ok(()) => {
                let tag: Option<String> = items::table
                    .find(900)
                    .select(items::tag)
                    .first(&mut self.sqlite)
                    .expect("read the row");
                assert_ne!(tag.as_deref(), Some("mine"), "nothing stamped the row");
                self.sqlite.batch_execute("DELETE FROM items_rls WHERE id = 900").expect("clean");
                false
            }
            Err(error) => {
                assert!(error.to_string().contains("items_stamp"), "{error}");
                true
            }
        }
    }
}

fn stamped() -> Engines {
    Engines::new(&format!("{TABLE}{STAMP}{STAMPED}"), options())
}

#[test]
fn an_insert_through_the_view_stores_the_stamp() {
    let mut engines = stamped();
    assert!(engines.is_guarded());
    engines.agree("INSERT INTO items VALUES (1, 'mine', 'a'), (2, NULL, 'b')");
    engines.agree("INSERT INTO items (id) VALUES (3)");
    engines.agree("INSERT INTO items SELECT id + 10, note, tag FROM items");
}

#[test]
fn a_delivered_row_keeps_what_the_server_stamped() {
    let mut engines = stamped();
    delivering(&mut engines.sqlite, true);
    engines.replica("INSERT INTO items VALUES (1, 'server', NULL)");
    engines
        .sqlite
        .batch_execute("INSERT INTO items_rls (id, tag) VALUES (2, 'server')")
        .expect("deliver into the backing table");
    let server = Some("server".to_owned());
    assert_eq!(engines.rows(), [(1, server.clone(), None), (2, server, None)]);
}

#[test]
fn the_backing_table_takes_a_row_holding_the_stamp() {
    let mut engines = stamped();
    engines
        .sqlite
        .batch_execute("INSERT INTO items_rls (id, tag) VALUES (1, 'stamped'), (2, NULL)")
        .expect("insert rows the trigger leaves as they are");
    assert_eq!(engines.rows(), [(1, Some("stamped".to_owned()), None), (2, None, None)]);
}

#[test]
fn a_clock_stamp_is_the_time_of_the_statement() {
    let stamp = "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          IF NEW.at IS NOT NULL THEN NEW.at := now(); END IF;
          RETURN NEW;
        END $$;
        CREATE TRIGGER clocks_stamp BEFORE INSERT ON clocks
            FOR EACH ROW EXECUTE FUNCTION stamp();";
    let table = "CREATE TABLE clocks (id INT PRIMARY KEY, at TIMESTAMPTZ);
        ALTER TABLE clocks ENABLE ROW LEVEL SECURITY;
        CREATE POLICY every_row ON clocks USING (true) WITH CHECK (true);";
    let mut engines = Engines::new(&format!("{TABLE}{table}{stamp}"), options());
    engines.replica("INSERT INTO clocks VALUES (1, '2020-01-01 00:00:00+00'), (2, NULL)");
    let times: Vec<Option<String>> = clocks::table
        .select(clocks::at)
        .order(clocks::id)
        .load(&mut engines.sqlite)
        .expect("read the clocks");
    assert!(times[0].as_ref().is_some_and(|at| !at.starts_with("2020")), "{times:?}");
    assert_eq!(times[1], None);
    let refused = engines
        .sqlite
        .batch_execute("INSERT INTO clocks_rls VALUES (3, '2020-01-01 00:00:00.000000+00:00')")
        .expect_err("another time than the statement's");
    assert!(refused.to_string().contains("clocks_stamp"), "{refused}");
}

#[test]
fn an_after_trigger_reads_the_stamp() {
    let log = "CREATE TABLE seen (tag TEXT PRIMARY KEY);
        GRANT INSERT, SELECT ON seen TO app;
        CREATE FUNCTION log() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO seen VALUES (NEW.tag); RETURN NULL; END $$;
        CREATE TRIGGER items_log AFTER INSERT ON items
            FOR EACH ROW EXECUTE FUNCTION log();";
    let mut engines = Engines::new(&format!("{TABLE}{log}{STAMP}{STAMPED}"), options());
    assert!(engines.is_guarded());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
    let read: Vec<String> =
        seen::table.select(seen::tag).load(&mut engines.sqlite).expect("read the log");
    assert_eq!(read, ["stamped"]);
}

#[test]
fn a_trigger_reading_the_unstamped_value_keeps_the_rewrite() {
    let refuse = "CREATE FUNCTION first() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          IF NEW.tag = 'stamped' THEN RAISE EXCEPTION 'already stamped'; END IF;
          RETURN NEW;
        END $$;
        CREATE TRIGGER items_a_first BEFORE INSERT ON items
            FOR EACH ROW EXECUTE FUNCTION first();";
    let mut engines = Engines::new(&format!("{TABLE}{refuse}{STAMP}{STAMPED}"), options());
    assert!(!engines.is_guarded());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
}

#[test]
fn a_dropped_stamp_leaves_the_row_as_written() {
    let dropped = "DROP TRIGGER items_stamp ON items;";
    let mut engines = Engines::new(&format!("{TABLE}{STAMP}{STAMPED}{dropped}"), options());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
}

#[test]
fn a_replaced_stamp_assigns_what_the_last_one_does() {
    let trigger = STAMPED.replace("CREATE TRIGGER", "CREATE OR REPLACE TRIGGER");
    let other = STAMP
        .replace("CREATE FUNCTION", "CREATE OR REPLACE FUNCTION")
        .replace("'stamped'", "'second'");
    let row = "INSERT INTO items VALUES (1, 'mine', NULL);";
    for replaced in [&trigger, &other] {
        let mut engines =
            Engines::new(&format!("{TABLE}{STAMP}{STAMPED}{row}{replaced}"), options());
        engines.agree("INSERT INTO items VALUES (2, 'mine', NULL)");
    }
}

#[test]
fn a_row_written_before_the_trigger_exists_keeps_its_value() {
    let row = "INSERT INTO items VALUES (1, 'mine', NULL);";
    let mut engines = Engines::new(&format!("{TABLE}{row}{STAMP}{STAMPED}"), options());
    engines.agree("INSERT INTO items VALUES (2, 'mine', NULL)");
}

#[test]
fn a_row_written_after_the_trigger_exists_is_stamped() {
    let row = "INSERT INTO items VALUES (1, 'mine', NULL);";
    let mut engines = Engines::new(&format!("{TABLE}{STAMP}{STAMPED}{row}"), options());
    assert!(engines.is_guarded());
}

#[test]
fn copied_rows_are_stamped() {
    let copy = "COPY items (id, note, tag) FROM stdin;\n1\ta\tmine\n2\tb\t\\N\n\\.\n
        COPY items (id, note) FROM stdin;\n3\tc\n\\.\n";
    let batch = format!("{TABLE}{STAMP}{STAMPED}");
    let mut sqlite = helpers::establish_connection();
    delivering(&mut sqlite, false);
    // The server catalog takes no COPY payload.
    let translated = Pg2Sqlite::default()
        .sql(&format!("CREATE ROLE app;{batch}\n{copy}"))
        .expect("parse")
        .translate(&options())
        .expect("translate");
    execute_ddl(&mut sqlite, &translated.into_vec());
    let stamped = Some("stamped".to_owned());
    let expected: [Row; 3] = [
        (1, stamped, Some("a".to_owned())),
        (2, None, Some("b".to_owned())),
        (3, None, Some("c".to_owned())),
    ];
    assert_eq!(items::table.order(items::id).load::<Row>(&mut sqlite).expect("read"), expected);
    let mut engines = stamped_engines(&batch);
    engines.replica(copy);
    assert_eq!(engines.rows(), expected);
}

fn stamped_engines(batch: &str) -> Engines {
    let mut engines = Engines::new(batch, options());
    assert!(engines.is_guarded());
    engines
}

#[test]
fn strict_validation_keeps_the_rewrite() {
    let batch = format!("{TABLE}GRANT UPDATE ON items TO app;{STAMP}{STAMPED}");
    let mut engines = Engines::new(&batch, options().with_strict_rls_validation());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL) RETURNING id");
    engines.agree(
        "INSERT INTO items VALUES (1, 'mine', 'again'), (2, 'mine', 'new')
         ON CONFLICT (id) DO UPDATE SET note = excluded.note",
    );
}

#[test]
fn a_body_inserting_past_the_view_is_stamped() {
    let body = "CREATE TABLE seen (tag TEXT PRIMARY KEY);
        GRANT INSERT, SELECT ON seen TO app;
        CREATE ROLE checker BYPASSRLS;
        GRANT SELECT, INSERT ON items TO checker;
        CREATE FUNCTION copy_seen() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
        BEGIN INSERT INTO public.items VALUES (7, NEW.tag, NULL); RETURN NULL; END $$;
        ALTER FUNCTION copy_seen() OWNER TO checker;
        CREATE TRIGGER seen_copy AFTER INSERT ON seen
            FOR EACH ROW EXECUTE FUNCTION copy_seen();";
    let mut engines = Engines::new(&format!("{TABLE}{STAMP}{STAMPED}{body}"), options());
    engines.agree("INSERT INTO seen VALUES ('mine')");
}

#[test]
fn a_write_through_another_view_is_stamped() {
    let view = "CREATE ROLE checker BYPASSRLS;
        GRANT SELECT, INSERT ON items TO checker;
        CREATE VIEW item_tags AS SELECT id, tag FROM items;
        ALTER VIEW item_tags OWNER TO checker;
        GRANT SELECT, INSERT ON item_tags TO app;";
    for options in [options(), acting_as_app()] {
        let mut engines = Engines::new(&format!("{TABLE}{STAMP}{STAMPED}{view}"), options);
        engines.agree("INSERT INTO item_tags VALUES (1, 'mine')");
    }
}

#[test]
fn a_view_whose_owner_may_only_update_keeps_the_guard() {
    let view = "CREATE ROLE checker BYPASSRLS;
        GRANT SELECT, UPDATE (note) ON items TO checker;
        CREATE VIEW item_notes AS SELECT id, note FROM items;
        ALTER VIEW item_notes OWNER TO checker;
        GRANT SELECT, UPDATE (note) ON item_notes TO app;";
    let mut engines = Engines::new(&format!("{TABLE}{STAMP}{STAMPED}{view}"), acting_as_app());
    assert!(engines.is_guarded());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
    engines.agree("UPDATE item_notes SET note = 'seen' WHERE id = 1");
}

#[test]
fn a_value_read_twice_keeps_the_rewrite() {
    for value in [
        "NEW.tag || '!'",
        "NEW.tag || NEW.id",
        "gen_random_uuid()::text",
        "CASE WHEN NEW.tag = 'first' THEN 'second' ELSE 'first' END",
        "coalesce(NEW.note || '?', NEW.tag || '!')",
    ] {
        let stamp = format!(
            "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN NEW.tag := {value}; RETURN NEW; END $$;"
        );
        let mut engines = Engines::new(&format!("{TABLE}{stamp}{STAMPED}"), options());
        let guarded = engines.is_guarded();
        assert!(!guarded, "{value}");
        if !value.contains("uuid") {
            engines.agree("INSERT INTO items VALUES (1, 'mine', NULL), (2, 'a', 'b')");
        }
    }
}

#[test]
fn a_value_computed_from_the_other_columns_is_stamped() {
    for value in [
        "'x' || NEW.note",
        "coalesce(NEW.tag, 'x' || NEW.note)",
        "CASE WHEN NEW.note = 'A' THEN 'first' ELSE 'stamped' END",
        "CASE WHEN NEW.note = 'A' THEN 'first' ELSE NEW.tag END",
        "CASE WHEN NEW.tag IS NULL THEN 'first' ELSE NEW.tag END",
        "CASE WHEN NOT (NEW.tag IS NULL) THEN 'x' || NEW.note END",
        "coalesce(NULL, NEW.tag, 'first')",
    ] {
        let stamp = format!(
            "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN NEW.tag := {value}; RETURN NEW; END $$;"
        );
        let mut engines = Engines::new(&format!("{TABLE}{stamp}{STAMPED}"), options());
        engines.agree("INSERT INTO items VALUES (1, NULL, 'A'), (2, 'mine', 'B')");
        engines
            .sqlite
            .batch_execute(
                "INSERT INTO items_rls SELECT id + 10, tag, note FROM items WHERE tag IS NOT NULL",
            )
            .expect("the backing table takes the rows as the trigger left them");
    }
}

#[test]
fn a_default_the_stamp_reads_is_applied_first() {
    let table = TABLE.replace("tag TEXT", "tag TEXT DEFAULT 'unset'");
    let mut engines = stamped_engines(&format!("{table}{STAMP}{STAMPED}"));
    engines.agree("INSERT INTO items (id, note) VALUES (1, 'a')");
}

#[test]
fn a_role_that_may_not_update_inserts_a_stamped_row() {
    let mut engines = Engines::new(&format!("{TABLE}{STAMP}{STAMPED}"), acting_as_app());
    assert!(engines.is_guarded());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
}

#[test]
fn a_key_the_trigger_sets_is_stored() {
    let stamp = "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.id := coalesce(NEW.id, 7); RETURN NEW; END $$;";
    let mut engines =
        Engines::new(&format!("{TABLE}{stamp}{}", STAMPED.replace(" OF tag", "")), options());
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
}

/// `items` under a trigger assigning `value` to the key.
fn keyed_by(value: &str) -> Engines {
    let stamp = format!(
        "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.id := {value}; RETURN NEW; END $$;"
    );
    let trigger = STAMPED.replace(" OR UPDATE OF tag", "");
    Engines::new(&format!("{TABLE}{stamp}{trigger}"), options())
}

#[test]
fn a_key_left_out_is_stamped_from_the_other_columns() {
    let mut engines = keyed_by("length(NEW.note)");
    assert!(engines.is_guarded());
    engines.agree("INSERT INTO items (tag, note) VALUES ('a', 'four')");
    engines.agree("INSERT INTO items (id, note) VALUES (9, 'three')");
    let unkeyed = "INSERT INTO items (tag) VALUES ('a')";
    for refused in
        [apply(engines.postgres.connection(), unkeyed), engines.sqlite.batch_execute(unkeyed)]
    {
        let error = refused.expect_err("the trigger supplies no key").to_string();
        assert!(error.contains("violates not-null constraint"), "{error}");
    }
    engines.agree_on_rows(unkeyed);
}

#[test]
fn a_key_left_out_is_supplied_by_a_trigger_reading_it() {
    let mut engines = keyed_by("coalesce(NEW.id, 7)");
    engines.agree("INSERT INTO items (tag) VALUES ('a')");
    engines.agree("INSERT INTO items (id, tag) VALUES (8, 'b')");
}

/// A function assigning `assignments` to a row of `items`, and its trigger.
fn assigning(assignments: &str) -> String {
    format!(
        "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {assignments} RETURN NEW; END $$;{STAMPED}"
    )
}

#[test]
fn two_columns_are_stamped_together() {
    let stamp = assigning("NEW.tag := 'stamped'; NEW.note := coalesce(NEW.note, 'none');");
    let mut engines = stamped_engines(&format!("{TABLE}{stamp}"));
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL), (2, NULL, 'b')");
    engines.agree("INSERT INTO items (id) VALUES (3)");
    engines
        .sqlite
        .batch_execute("INSERT INTO items_rls VALUES (4, 'stamped', NULL)")
        .expect_err("the row lacks the second value");
}

#[test]
fn a_column_assigned_from_another_assigned_one_keeps_the_rewrite() {
    let stamp = assigning("NEW.tag := 'x' || NEW.note; NEW.note := 'stamped';");
    let mut engines = Engines::new(&format!("{TABLE}{stamp}"), options());
    engines.agree("INSERT INTO items VALUES (1, 'mine', 'a'), (2, NULL, NULL)");
}

#[test]
fn a_column_a_later_trigger_assigns_is_read_before_it() {
    let last = "CREATE FUNCTION last() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.note := 'last'; RETURN NEW; END $$;
        CREATE TRIGGER items_z_last BEFORE INSERT ON items
            FOR EACH ROW EXECUTE FUNCTION last();";
    let stamp = assigning("NEW.tag := 'x' || NEW.note;");
    let mut engines = Engines::new(&format!("{TABLE}{stamp}{last}"), options());
    engines.agree("INSERT INTO items VALUES (1, 'mine', 'a'), (2, NULL, NULL)");
}

#[test]
fn a_row_written_to_another_table_first_keeps_the_guard() {
    let other = "CREATE TABLE seen (tag TEXT PRIMARY KEY); INSERT INTO seen VALUES ('a');";
    let mut engines = stamped_engines(&format!("{TABLE}{other}{STAMP}{STAMPED}"));
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
}

#[test]
fn a_view_that_inserts_no_item_keeps_the_guard() {
    let views = "CREATE TABLE seen (tag TEXT PRIMARY KEY);
        CREATE VIEW seen_tags AS SELECT tag FROM seen;
        CREATE VIEW item_count WITH (security_invoker = true) AS SELECT count(*) AS held FROM items;";
    let mut engines = stamped_engines(&format!("{TABLE}{views}{STAMP}{STAMPED}"));
    engines.agree("INSERT INTO items VALUES (1, 'mine', NULL)");
}

#[test]
fn a_stamp_whose_creation_is_rolled_back_is_not_stored() {
    let mut engines =
        Engines::new(&format!("{TABLE}{STAMP} BEGIN; {STAMPED} ROLLBACK;"), options());
    engines.agree("INSERT INTO items VALUES (1, 'mine', 'a')");
}
