//! A write row-level security does not bind, which the replica makes for
//! another user, fires every translated trigger and meets every check the
//! replica holds, as a write by PostgreSQL's table owner does. Only a row the
//! server delivers skips them, as the server already ran them.

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use diesel::{QueryResult, SqliteConnection, connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{
    helpers::{acting::ActingAs, catalogs::BothCatalogs, deployment::deployment},
    support::transaction::transaction,
};

diesel::define_sql_function! {
    /// Whether row-level security binds the statement.
    fn rows_exempt() -> diesel::sql_types::Bool;
}

diesel::define_sql_function! {
    /// Whether the statement applies the server's rows.
    fn rows_delivering() -> diesel::sql_types::Bool;
}

diesel::table! {
    fields_rls (id) {
        id -> Integer,
        owner_id -> Integer,
        editor_id -> Nullable<Integer>,
        edits -> Integer,
    }
}

diesel::table! {
    field_log_rls (field_id) {
        field_id -> Integer,
        owner_id -> Integer,
    }
}

/// Which of the two functions answers true while a statement runs.
#[derive(Clone, Copy)]
enum Mode {
    /// Neither, as for the visitor's own write.
    Bound,
    /// The RLS exemption alone, as for a write the replica makes for another
    /// user.
    PastRowSecurity,
    /// Both, as for a row the server delivers.
    Delivering,
}

struct Replica {
    connection: SqliteConnection,
    exempt: Arc<AtomicBool>,
    delivering: Arc<AtomicBool>,
    before_commit: Vec<String>,
}

impl Replica {
    /// `schema` translated for `acting`, or for no acting role, and applied to
    /// a fresh connection.
    fn new(schema: &str, acting: Option<&str>) -> Self {
        let mut options = Pg2SqliteOptions::default()
            .with_rls_audit_table_name("rls_audit")
            .with_rls_exemption_function("rows_exempt")
            .with_delivery_function("rows_delivering");
        if let Some(role) = acting {
            options = options.with_deployment(deployment([role], [])).acting_as(role);
        }
        let script = BothCatalogs::default()
            .sql(schema)
            .expect("parse")
            .translate_to_sql(&options)
            .expect("translate");
        let mut connection =
            SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
        let exempt = Arc::new(AtomicBool::new(false));
        let delivering = Arc::new(AtomicBool::new(false));
        let answer = Arc::clone(&exempt);
        rows_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
            answer.load(Ordering::Relaxed)
        })
        .expect("register the RLS exemption");
        let answer = Arc::clone(&delivering);
        rows_delivering_utils::register_nondeterministic_impl(&mut connection, move || {
            answer.load(Ordering::Relaxed)
        })
        .expect("register the delivery function");
        script.register_functions(&mut connection).expect("register the helper functions");
        let before_commit = script.before_commit.clone();
        for statement in script.into_vec() {
            connection
                .batch_execute(&statement)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
        Self { connection, exempt, delivering, before_commit }
    }

    fn enter(&self, mode: Mode) {
        let (exempt, delivering) = match mode {
            Mode::Bound => (false, false),
            Mode::PastRowSecurity => (true, false),
            Mode::Delivering => (true, true),
        };
        self.exempt.store(exempt, Ordering::Relaxed);
        self.delivering.store(delivering, Ordering::Relaxed);
    }

    /// Runs `sql` in `mode`.
    fn run(&mut self, mode: Mode, sql: &str) -> QueryResult<()> {
        self.enter(mode);
        let result = self.connection.batch_execute(sql);
        self.enter(Mode::Bound);
        result
    }

    /// Runs `sql` in `mode` as one transaction, through the checks its
    /// commit runs.
    fn commit(&mut self, mode: Mode, sql: &str) -> QueryResult<()> {
        self.enter(mode);
        let result = transaction(&mut self.connection, &self.before_commit, sql);
        self.enter(Mode::Bound);
        result
    }
}

/// The message of the error `result` holds.
fn refusal(result: QueryResult<()>) -> String {
    result.expect_err("the write is refused").to_string()
}

const FIELDS: &str = "
CREATE TABLE fields (
    id INT PRIMARY KEY,
    owner_id INT NOT NULL,
    editor_id INT,
    edits INT NOT NULL DEFAULT 0
);
ALTER TABLE fields ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_fields ON fields USING (owner_id = 1) WITH CHECK (owner_id = 1);
CREATE TABLE field_log (field_id INT NOT NULL, owner_id INT NOT NULL);
ALTER TABLE field_log ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_log ON field_log USING (owner_id = 1) WITH CHECK (owner_id = 1);
CREATE FUNCTION stamp_editor() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.editor_id := NEW.owner_id;
    RETURN NEW;
END $$;
CREATE TRIGGER fields_stamped BEFORE INSERT ON fields
    FOR EACH ROW EXECUTE FUNCTION stamp_editor();
CREATE FUNCTION count_edit() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.edits := OLD.edits + 1;
    RETURN NEW;
END $$;
CREATE TRIGGER fields_counted BEFORE UPDATE ON fields
    FOR EACH ROW EXECUTE FUNCTION count_edit();
CREATE FUNCTION log_field() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO field_log (field_id, owner_id) VALUES (NEW.id, NEW.owner_id);
    RETURN NULL;
END $$;
CREATE TRIGGER fields_logged AFTER INSERT ON fields
    FOR EACH ROW EXECUTE FUNCTION log_field();
";

fn fields(replica: &mut Replica) -> Vec<(i32, i32, Option<i32>, i32)> {
    fields_rls::table
        .select((fields_rls::id, fields_rls::owner_id, fields_rls::editor_id, fields_rls::edits))
        .order(fields_rls::id)
        .load(&mut replica.connection)
        .expect("read the fields")
}

fn field_log(replica: &mut Replica) -> Vec<(i32, i32)> {
    field_log_rls::table
        .select((field_log_rls::field_id, field_log_rls::owner_id))
        .order(field_log_rls::field_id)
        .load(&mut replica.connection)
        .expect("read the field log")
}

#[test]
fn row_security_and_delivery_are_lifted_apart() {
    let mut replica = Replica::new(FIELDS, None);
    let insert = |id: i32| format!("INSERT INTO fields (id, owner_id) VALUES ({id}, 2)");

    assert!(
        refusal(replica.run(Mode::Bound, &insert(1)))
            .contains("new row violates row-level security policy")
    );
    replica.run(Mode::Delivering, &insert(2)).expect("a delivered row lands");
    replica.run(Mode::PastRowSecurity, &insert(3)).expect("a write past row security lands");

    assert_eq!(fields(&mut replica), [(2, 2, None, 0), (3, 2, Some(2), 0)]);
    assert_eq!(field_log(&mut replica), [(3, 2)], "the trigger's write lands past row security");
}

const DEFERRED: &str = "
CREATE TABLE resources (id TEXT PRIMARY KEY, kind TEXT NOT NULL);
CREATE TABLE resource_parents (id TEXT PRIMARY KEY, parent_id TEXT NOT NULL);
CREATE FUNCTION check_resource_edge() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM resources resource
    WHERE resource.id = NEW.id AND resource.kind = 'folder'
      AND NOT EXISTS (SELECT 1 FROM resource_parents edge WHERE edge.id = resource.id)) THEN
    RAISE EXCEPTION 'a folder requires a parent edge';
  END IF;
  RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER resources_parent_required AFTER INSERT ON resources
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_resource_edge();
";

#[test]
fn a_deferred_check_queued_past_row_security_runs_at_commit() {
    let mut replica = Replica::new(DEFERRED, None);
    let orphan = "INSERT INTO resources VALUES ('f1', 'folder');";

    assert!(
        refusal(replica.commit(Mode::PastRowSecurity, orphan))
            .contains("a folder requires a parent edge")
    );
    replica.commit(Mode::Delivering, orphan).expect("a delivered row queues no check");
}
