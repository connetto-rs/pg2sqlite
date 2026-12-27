//! Execution contracts for `DEFERRABLE INITIALLY DEFERRED` constraint
//! triggers, whose checks run at commit against the rows as they stand then.

use diesel::{QueryDsl, RunQueryDsl, SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::{helpers::catalogs::BothCatalogs, support::transaction::transaction};

const SCHEMA: &str = "
CREATE TABLE resources (id TEXT PRIMARY KEY, kind TEXT NOT NULL);
CREATE TABLE resource_parents (id TEXT PRIMARY KEY, parent_id TEXT NOT NULL);
CREATE FUNCTION check_resource_edge() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM resources resource
    WHERE resource.id IN (OLD.id, NEW.id) AND resource.kind = 'folder'
      AND NOT EXISTS (SELECT 1 FROM resource_parents edge WHERE edge.id = resource.id)) THEN
    RAISE EXCEPTION 'a folder requires a parent edge';
  END IF;
  RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER resources_parent_required AFTER INSERT OR UPDATE ON resources
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_resource_edge();
CREATE CONSTRAINT TRIGGER resource_parents_required AFTER DELETE OR UPDATE ON resource_parents
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_resource_edge();
";

diesel::table! {
    resources (id) {
        id -> Text,
        kind -> Text,
    }
}

diesel::define_sql_function! {
    /// Whether the connection applies the server's rows.
    fn constraint_write_exempt() -> diesel::sql_types::Bool;
}

/// The schema with `source` appended, translated and applied to a fresh
/// connection, with the statements a `COMMIT` has to run first.
fn replica(source: &str, options: &Pg2SqliteOptions) -> (SqliteConnection, Vec<String>) {
    let script = BothCatalogs::default()
        .sql(&[SCHEMA, source].concat())
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate");
    let before_commit = script.before_commit.clone();
    let mut connection =
        diesel::Connection::establish(":memory:").expect("open an in-memory SQLite");
    if options.get_delivery_function().is_some() {
        constraint_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
            .expect("register the delivery function");
    }
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    (connection, before_commit)
}

fn resource_ids(connection: &mut SqliteConnection) -> Vec<String> {
    resources::table.select(resources::id).order(resources::id).load(connection).expect("read")
}

#[test]
fn a_commit_without_the_queued_checks_run_fails_closed() {
    let (mut connection, _) = replica("", &Pg2SqliteOptions::default());
    transaction(
        &mut connection,
        &[],
        "INSERT INTO resources VALUES ('f1', 'folder');
         INSERT INTO resource_parents VALUES ('f1', 'root');",
    )
    .expect_err("a queued check blocks a commit that skips it");
    connection
        .batch_execute("INSERT INTO resources VALUES ('d1', 'document')")
        .expect_err("an autocommit write cannot run the checks it queues");
    assert_eq!(resource_ids(&mut connection), [""; 0]);
}

#[test]
fn an_immediate_constraint_trigger_fires_at_the_statement() {
    let (mut connection, _) = replica(
        "CREATE FUNCTION no_archive() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.kind = 'archive' THEN RAISE EXCEPTION 'archives are read-only'; END IF;
           RETURN NULL;
         END
         $$;
         CREATE CONSTRAINT TRIGGER resources_no_archive AFTER INSERT ON resources
           NOT DEFERRABLE FOR EACH ROW EXECUTE FUNCTION no_archive();",
        &Pg2SqliteOptions::default(),
    );
    connection.batch_execute("BEGIN").expect("begin");
    let error = connection
        .batch_execute("INSERT INTO resources VALUES ('a1', 'archive')")
        .expect_err("the check fires at the statement");
    assert!(error.to_string().contains("archives are read-only"), "{error}");
    connection
        .batch_execute("INSERT INTO resource_parents VALUES ('d1', 'root')")
        .expect("the transaction goes on");
    connection.batch_execute("ROLLBACK").expect("roll back");
}

#[test]
fn the_pending_checks_query_answers_a_row_while_a_check_is_queued() {
    let mut script = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate");
    let pending_checks = script.pending_checks.take().expect("the schema defers checks");
    let before_commit = core::mem::take(&mut script.before_commit);
    let mut connection: SqliteConnection =
        diesel::Connection::establish(":memory:").expect("open an in-memory SQLite");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let pending = |connection: &mut SqliteConnection| {
        diesel::dsl::sql::<diesel::sql_types::Integer>(&pending_checks)
            .load::<i32>(connection)
            .expect("read the queue")
            .len()
    };
    let drain = |connection: &mut SqliteConnection| {
        before_commit.iter().try_for_each(|statement| connection.batch_execute(statement))
    };

    connection.batch_execute("BEGIN").expect("begin");
    connection
        .batch_execute("INSERT INTO resource_parents VALUES ('f1', 'root')")
        .expect("a write that queues nothing");
    assert_eq!(pending(&mut connection), 0);
    connection.batch_execute("COMMIT").expect("a commit with an empty queue needs no drain");

    connection.batch_execute("BEGIN").expect("begin");
    connection
        .batch_execute("INSERT INTO resources VALUES ('f1', 'folder'), ('d1', 'document')")
        .expect("queue two checks");
    assert_eq!(pending(&mut connection), 1);
    drain(&mut connection).expect("both checks pass");
    assert_eq!(pending(&mut connection), 0);
    connection.batch_execute("COMMIT").expect("commit");

    connection.batch_execute("BEGIN").expect("begin");
    connection
        .batch_execute("DELETE FROM resource_parents WHERE id = 'f1'")
        .expect("queue a check that fails");
    assert_eq!(pending(&mut connection), 1);
    let error = drain(&mut connection).expect_err("the folder lost its edge");
    assert!(error.to_string().contains("a folder requires a parent edge"), "{error}");
    connection.batch_execute("ROLLBACK").expect("roll back");
    assert_eq!(pending(&mut connection), 0);
}

#[test]
fn a_script_without_deferred_checks_has_no_pending_checks_query() {
    let script = Pg2Sqlite::default()
        .sql("CREATE TABLE plain (id INTEGER PRIMARY KEY)")
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate");
    assert_eq!(script.pending_checks, None);
}

#[derive(diesel::QueryableByName)]
struct Opcode {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    #[diesel(column_name = addr)]
    _address: i32,
}

#[test]
fn a_write_compiles_no_other_checks_of_the_schema() {
    let opcodes = |connection: &mut SqliteConnection| {
        // EXPLAIN has no typed form.
        diesel::sql_query("EXPLAIN INSERT INTO resources VALUES ('d1', 'document')")
            .load::<Opcode>(connection)
            .expect("explain the write")
            .len()
    };
    let others = ["first", "second", "third"].map(|other| {
        format!(
            "CREATE TABLE {other}_other (id TEXT PRIMARY KEY);
             CREATE CONSTRAINT TRIGGER {other}_other_required AFTER INSERT ON {other}_other
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_resource_edge();"
        )
    });
    let (mut alone, _) = replica("", &Pg2SqliteOptions::default());
    let (mut among_others, _) = replica(&others.concat(), &Pg2SqliteOptions::default());
    assert_eq!(opcodes(&mut among_others), opcodes(&mut alone));
}

#[test]
fn dropping_a_deferred_trigger_leaves_the_other_checks_running() {
    let (mut connection, before_commit) = replica(
        "DROP TRIGGER resource_parents_required ON resource_parents;",
        &Pg2SqliteOptions::default(),
    );
    transaction(
        &mut connection,
        &before_commit,
        "INSERT INTO resources VALUES ('f1', 'folder');
         INSERT INTO resource_parents VALUES ('f1', 'root');",
    )
    .expect("the kept check passes");
    transaction(&mut connection, &before_commit, "DELETE FROM resource_parents WHERE id = 'f1'")
        .expect("the dropped trigger checks nothing");
    let error = transaction(
        &mut connection,
        &before_commit,
        "UPDATE resources SET kind = 'folder' WHERE id = 'f1'",
    )
    .expect_err("the kept check still runs");
    assert!(error.to_string().contains("a folder requires a parent edge"), "{error}");
}

#[test]
fn checks_reading_different_numbers_of_columns_share_the_queue() {
    let (mut connection, before_commit) = replica(
        "CREATE TABLE spans (id TEXT PRIMARY KEY, first INTEGER, middle INTEGER, last INTEGER);
         CREATE FUNCTION check_span() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.first > NEW.middle OR NEW.middle > NEW.last THEN
             RAISE EXCEPTION 'span % runs backward', NEW.id;
           END IF;
           RETURN NULL;
         END
         $$;
         CREATE CONSTRAINT TRIGGER spans_forward AFTER INSERT ON spans
           DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_span();",
        &Pg2SqliteOptions::default(),
    );
    for (writes, message) in [
        ("INSERT INTO spans VALUES ('s1', 1, 2, 0)", "span s1 runs backward"),
        (
            "INSERT INTO spans VALUES ('s1', 1, 2, 3);
             INSERT INTO resources VALUES ('f1', 'folder')",
            "a folder requires a parent edge",
        ),
    ] {
        let error = transaction(&mut connection, &before_commit, writes).expect_err(writes);
        assert!(error.to_string().contains(message), "{error}");
    }
    transaction(&mut connection, &before_commit, "INSERT INTO spans VALUES ('s1', 1, 2, 3)")
        .expect("a forward span commits");
}

#[test]
fn a_later_batch_runs_the_checks_an_earlier_batch_declared() {
    let options = Pg2SqliteOptions::default();
    let earlier = Pg2Sqlite::default().sql(SCHEMA).expect("parse");
    let schema = earlier.build_schema().expect("schema");
    let mut connection: SqliteConnection =
        diesel::Connection::establish(":memory:").expect("open an in-memory SQLite");
    for statement in earlier.translate_to_sql(&options).expect("translate").into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let later = |source: &str| {
        Pg2Sqlite::default()
            .sql(source)
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &options)
            .expect("translate")
    };

    let unsatisfied = later("BEGIN; INSERT INTO resources VALUES ('f1', 'folder'); COMMIT;");
    assert_eq!(unsatisfied.before_commit, ["DELETE FROM pg2sqlite_deferred_checks"]);
    let error = unsatisfied
        .into_vec()
        .iter()
        .try_for_each(|statement| connection.batch_execute(statement))
        .expect_err("the later COMMIT runs the earlier check");
    assert!(error.to_string().contains("a folder requires a parent edge"), "{error}");
    connection.batch_execute("ROLLBACK").expect("roll back");
}
