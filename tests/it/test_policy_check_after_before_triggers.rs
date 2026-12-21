//! PostgreSQL fires a table's `BEFORE` row triggers before it holds the row to
//! the `WITH CHECK` of its `INSERT` and `UPDATE` policies, and holds it to
//! those before its `CHECK` constraints. Each expected outcome was measured on
//! PostgreSQL 18.7 as a role the policies bind.

use diesel::{connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::{helpers::apply_translated_ddl, support::refusal::refusal};

const GUARDED: &str = "
    CREATE TABLE items (id INT PRIMARY KEY, owner INT NOT NULL);
    ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY items_select ON items FOR SELECT USING (true);
    CREATE POLICY items_insert ON items FOR INSERT WITH CHECK (id > 0);
    CREATE POLICY items_update ON items FOR UPDATE USING (true) WITH CHECK (id > 0);
    CREATE FUNCTION items_guard() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
      IF NEW.owner < 0 THEN
        RAISE EXCEPTION 'an item names no owner' USING ERRCODE = 'foreign_key_violation';
      END IF;
      RETURN NEW;
    END
    $$;
    CREATE TRIGGER items_guard BEFORE INSERT OR UPDATE ON items
        FOR EACH ROW EXECUTE FUNCTION items_guard();";

const TRIGGER_REFUSAL: &str = "23503: an item names no owner";
const POLICY_REFUSAL: &str = "42501: new row violates row-level security policy";

fn audited() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

/// A replica of `pg` under `options`.
struct Replica<'a> {
    pg: &'a str,
    options: Pg2SqliteOptions,
    connection: SqliteConnection,
}

impl<'a> Replica<'a> {
    fn new(pg: &'a str, options: Pg2SqliteOptions) -> Self {
        let connection = apply_translated_ddl(pg, &options);
        Self { pg, options, connection }
    }

    /// The replica's translation of `dml`.
    fn translated(&self, dml: &str) -> String {
        let schema =
            Pg2Sqlite::default().sql(self.pg).expect("parse").build_schema().expect("schema");
        Pg2Sqlite::default()
            .sql(dml)
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &self.options)
            .expect("translate")
            .into_vec()
            .join(";\n")
    }

    /// The SQLSTATE and message the replica refuses `dml` with.
    fn refusal(&mut self, dml: &str) -> String {
        let translated = self.translated(dml);
        refusal(&mut self.connection, &translated)
    }

    /// The message SQLite refuses `dml` with.
    fn message(&mut self, dml: &str) -> String {
        let translated = self.translated(dml);
        self.connection.batch_execute(&translated).expect_err("the write is refused").to_string()
    }
}

#[test]
fn a_before_trigger_refuses_a_row_before_the_insert_policy_judges_it() {
    for options in [audited(), audited().with_strict_rls_validation()] {
        let mut replica = Replica::new(GUARDED, options);
        for (insert, expected) in [
            ("INSERT INTO items VALUES (-1, -1)", TRIGGER_REFUSAL),
            ("INSERT INTO items VALUES (-1, 1)", POLICY_REFUSAL),
            ("INSERT INTO items VALUES (1, -1)", TRIGGER_REFUSAL),
        ] {
            assert_eq!(replica.refusal(insert), expected, "{insert}");
        }
        // Only strict validation redirects an upsert past the view.
        if replica.options.is_strict_rls_validation() {
            let upsert = "INSERT INTO items VALUES (-1, -1) ON CONFLICT DO NOTHING";
            assert_eq!(replica.refusal(upsert), TRIGGER_REFUSAL);
        }
        let admitted = replica.translated("INSERT INTO items VALUES (1, 1)");
        replica.connection.batch_execute(&admitted).expect("both admit the row");
    }
}

#[test]
fn a_before_trigger_refuses_a_row_before_a_table_without_an_insert_policy_does() {
    let pg =
        GUARDED.replace("CREATE POLICY items_insert ON items FOR INSERT WITH CHECK (id > 0);", "");
    let mut replica = Replica::new(&pg, audited());
    assert_eq!(replica.refusal("INSERT INTO items VALUES (1, -1)"), TRIGGER_REFUSAL);
    assert_eq!(
        replica.refusal("INSERT INTO items VALUES (1, 1)"),
        "42501: permission denied: no INSERT policy on items"
    );
}

#[test]
fn a_before_trigger_refuses_an_updated_row_before_the_update_policy_judges_it() {
    let mut replica = Replica::new(GUARDED, audited());
    let seed = replica.translated("INSERT INTO items VALUES (1, 1)");
    replica.connection.batch_execute(&seed).expect("seed");
    for (update, expected) in [
        ("UPDATE items SET id = -1, owner = -1", TRIGGER_REFUSAL),
        ("UPDATE items SET id = -1", POLICY_REFUSAL),
        ("UPDATE items SET owner = -1", TRIGGER_REFUSAL),
    ] {
        assert_eq!(replica.refusal(update), expected, "{update}");
    }
    let admitted = replica.translated("UPDATE items SET owner = 2");
    replica.connection.batch_execute(&admitted).expect("both admit the row");
}

#[test]
fn the_policies_judge_a_row_before_a_check_constraint_enforced_by_trigger() {
    let mut replica = Replica::new(
        "CREATE TABLE stamped (id INT PRIMARY KEY, started_at TIMESTAMPTZ
             CHECK (started_at <= now()));
         ALTER TABLE stamped ENABLE ROW LEVEL SECURITY;
         CREATE POLICY stamped_select ON stamped FOR SELECT USING (true);
         CREATE POLICY stamped_insert ON stamped FOR INSERT WITH CHECK (id > 0);
         CREATE POLICY stamped_update ON stamped FOR UPDATE USING (true) WITH CHECK (id > 0);",
        audited(),
    );
    let ahead = "now() + interval '1 hour'";
    assert_eq!(
        replica.refusal(&format!("INSERT INTO stamped VALUES (-1, {ahead})")),
        POLICY_REFUSAL
    );
    let violation = "23514: new row for relation \"stamped\" violates check constraint \
                     \"stamped_started_at_check\"";
    assert_eq!(replica.message(&format!("INSERT INTO stamped VALUES (1, {ahead})")), violation);
    let seed = replica.translated("INSERT INTO stamped VALUES (1, now())");
    replica.connection.batch_execute(&seed).expect("seed");
    assert_eq!(
        replica.refusal(&format!("UPDATE stamped SET id = -1, started_at = {ahead}")),
        POLICY_REFUSAL
    );
    assert_eq!(replica.message(&format!("UPDATE stamped SET started_at = {ahead}")), violation);
}
