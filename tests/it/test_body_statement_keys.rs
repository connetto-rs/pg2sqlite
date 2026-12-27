//! Foreign keys are checked at each PL/pgSQL statement boundary.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, postgres_error};
use sqlstate::pg;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

fn translated(schema: &str, body: &str, options: &Pg2SqliteOptions) -> Vec<String> {
    let source = format!(
        "{schema}
         CREATE TABLE requests (id INT PRIMARY KEY);
         GRANT ALL ON requests TO PUBLIC;
         CREATE FUNCTION run_request() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {body} RETURN NEW; END $$;
         CREATE TRIGGER run_request AFTER INSERT ON requests
         FOR EACH ROW EXECUTE FUNCTION run_request();"
    );
    BothCatalogs::default()
        .sql(&source)
        .expect("parse schema")
        .translate_to_sql(options)
        .expect("translate schema")
        .into_vec()
}

fn replica(schema: &str, body: &str) -> SqliteConnection {
    let statements = translated(schema, body, &Pg2SqliteOptions::default());
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    connection.batch_execute("PRAGMA foreign_keys = ON;").expect("enable foreign keys");
    for statement in &statements {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

fn refusal(connection: &mut SqliteConnection) -> sqlstate::SqlState {
    let error = connection
        .batch_execute("INSERT INTO requests VALUES (1)")
        .expect_err("the first orphaning statement must fail")
        .to_string();
    postgres_error(&error).unwrap_or_else(|| panic!("missing SQLSTATE in {error}")).sqlstate()
}

fn schema(action: &str, self_reference: bool) -> String {
    if self_reference {
        format!(
            "CREATE TABLE t (id INT PRIMARY KEY, parent INT REFERENCES t(id) {action});
             INSERT INTO t VALUES (1, NULL), (2, 1);"
        )
    } else {
        format!(
            "CREATE TABLE p (id INT PRIMARY KEY);
             CREATE TABLE t (id INT PRIMARY KEY, parent INT REFERENCES p(id) {action});
             INSERT INTO p VALUES (1);
             INSERT INTO t VALUES (2, 1);"
        )
    }
}

#[test]
fn immediate_keys_report_the_orphaned_side_at_each_statement_boundary() {
    for (name, definition, body, expected) in &[
        ("delete p  id = NEW.id", schema("", false), "DELETE FROM p WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete p  id < 2", schema("", false), "DELETE FROM p WHERE id < 2; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete p ON DELETE NO ACTION id = NEW.id", schema("ON DELETE NO ACTION", false), "DELETE FROM p WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete p ON DELETE NO ACTION id < 2", schema("ON DELETE NO ACTION", false), "DELETE FROM p WHERE id < 2; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete p DEFERRABLE INITIALLY IMMEDIATE id = NEW.id", schema("DEFERRABLE INITIALLY IMMEDIATE", false), "DELETE FROM p WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete p DEFERRABLE INITIALLY IMMEDIATE id < 2", schema("DEFERRABLE INITIALLY IMMEDIATE", false), "DELETE FROM p WHERE id < 2; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete t  id = NEW.id", schema("", true), "DELETE FROM t WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete t  id < 2", schema("", true), "DELETE FROM t WHERE id < 2; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete t ON DELETE NO ACTION id = NEW.id", schema("ON DELETE NO ACTION", true), "DELETE FROM t WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete t ON DELETE NO ACTION id < 2", schema("ON DELETE NO ACTION", true), "DELETE FROM t WHERE id < 2; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete t DEFERRABLE INITIALLY IMMEDIATE id = NEW.id", schema("DEFERRABLE INITIALLY IMMEDIATE", true), "DELETE FROM t WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("delete t DEFERRABLE INITIALLY IMMEDIATE id < 2", schema("DEFERRABLE INITIALLY IMMEDIATE", true), "DELETE FROM t WHERE id < 2; DELETE FROM t WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("INSERT INTO t VALUES (3, 9); ", schema("", false), "INSERT INTO t VALUES (3, 9); INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("UPDATE t SET parent = 9; ", schema("", false), "UPDATE t SET parent = 9; INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("INSERT INTO t VALUES (3, 9); ON DELETE RESTRICT", schema("ON DELETE RESTRICT", false), "INSERT INTO t VALUES (3, 9); INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("UPDATE t SET parent = 9; ON DELETE RESTRICT", schema("ON DELETE RESTRICT", false), "UPDATE t SET parent = 9; INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("INSERT INTO t VALUES (3, 9); ON DELETE CASCADE", schema("ON DELETE CASCADE", false), "INSERT INTO t VALUES (3, 9); INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("UPDATE t SET parent = 9; ON DELETE CASCADE", schema("ON DELETE CASCADE", false), "UPDATE t SET parent = 9; INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("INSERT INTO t VALUES (3, 9); ON DELETE SET NULL", schema("ON DELETE SET NULL", false), "INSERT INTO t VALUES (3, 9); INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("UPDATE t SET parent = 9; ON DELETE SET NULL", schema("ON DELETE SET NULL", false), "UPDATE t SET parent = 9; INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("INSERT INTO t VALUES (3, 9); ON DELETE SET DEFAULT", schema("ON DELETE SET DEFAULT", false), "INSERT INTO t VALUES (3, 9); INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("UPDATE t SET parent = 9; ON DELETE SET DEFAULT", schema("ON DELETE SET DEFAULT", false), "UPDATE t SET parent = 9; INSERT INTO p VALUES (9);", pg::FOREIGN_KEY_VIOLATION),
        ("update p ", schema("", false), "UPDATE p SET id = 3 WHERE id = NEW.id; UPDATE t SET parent = 3 WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("update p ON UPDATE NO ACTION", schema("ON UPDATE NO ACTION", false), "UPDATE p SET id = 3 WHERE id = NEW.id; UPDATE t SET parent = 3 WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("update t ", schema("", true), "UPDATE t SET id = 3 WHERE id = NEW.id; UPDATE t SET parent = 3 WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("update t ON UPDATE NO ACTION", schema("ON UPDATE NO ACTION", true), "UPDATE t SET id = 3 WHERE id = NEW.id; UPDATE t SET parent = 3 WHERE parent = NEW.id;", pg::FOREIGN_KEY_VIOLATION),
        ("update t ON UPDATE RESTRICT", schema("ON UPDATE RESTRICT", true), "UPDATE t SET id = 3 WHERE id = NEW.id; UPDATE t SET parent = 3 WHERE parent = NEW.id;", pg::RESTRICT_VIOLATION),
        ("self update referencing side", schema("ON UPDATE RESTRICT", true), "UPDATE t SET id = id, parent = 999 WHERE id = 2; DELETE FROM t;", pg::FOREIGN_KEY_VIOLATION),
        ("self update referenced side", schema("ON UPDATE RESTRICT", true), "UPDATE t SET id = id + 10, parent = parent; DELETE FROM t;", pg::RESTRICT_VIOLATION),
        ("key action default", "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE t (id INT PRIMARY KEY, parent INT DEFAULT 999 REFERENCES p(id) ON UPDATE SET DEFAULT); INSERT INTO p VALUES (1); INSERT INTO t VALUES (2, 1);".to_string(), "UPDATE p SET id = id + 10 WHERE id = NEW.id; INSERT INTO p VALUES (999);", pg::FOREIGN_KEY_VIOLATION),
    ] {
        let mut connection = replica(definition, body);
        assert_eq!(refusal(&mut connection), *expected, "{name}");
    }
}

#[test]

fn untaken_branches_and_non_orphaning_bodies_run() {
    for body in [
        "IF NEW.id = 9 THEN DELETE FROM p WHERE id = 1; END IF;",
        "DELETE FROM t WHERE parent = NEW.id; DELETE FROM p WHERE id = NEW.id;",
        "UPDATE t SET id = 3; PERFORM 1;",
    ] {
        let mut connection = replica(&schema("", false), body);
        connection.batch_execute("INSERT INTO requests VALUES (1)").expect("valid body");
    }
}

#[test]
fn deferred_keys_allow_a_later_repair() {
    let mut connection = replica(
        &schema("DEFERRABLE INITIALLY DEFERRED", false),
        "DELETE FROM p WHERE id = NEW.id; DELETE FROM t WHERE parent = NEW.id;",
    );
    connection.batch_execute("INSERT INTO requests VALUES (1)").expect("deferred repair");
}

#[test]
fn native_parent_actions_run_without_boundary_refusals() {
    for action in ["ON DELETE CASCADE", "ON DELETE SET NULL", "ON DELETE SET DEFAULT"] {
        let mut connection =
            replica(&schema(action, false), "DELETE FROM p WHERE id = NEW.id; PERFORM 1;");
        connection.batch_execute("INSERT INTO requests VALUES (1)").expect("key action");
    }
}

#[test]
fn truncation_of_both_sides_needs_no_boundary_check() {
    let mut connection = replica(&schema("", false), "TRUNCATE p, t;");
    connection.batch_execute("INSERT INTO requests VALUES (1)").expect("truncate both sides");
}

#[test]
fn an_outer_multirow_update_can_temporarily_leave_an_unwritten_reference() {
    let mut connection = replica(
        "CREATE TABLE t (id INT PRIMARY KEY, parent INT REFERENCES t(id));
         INSERT INTO t VALUES (1, NULL), (2, 1);
         CREATE FUNCTION touch_child() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           UPDATE t SET parent = parent WHERE id = NEW.id;
           RETURN NEW;
         END $$;
         CREATE TRIGGER touch_child AFTER UPDATE OF id ON t
         FOR EACH ROW EXECUTE FUNCTION touch_child();",
        "",
    );
    connection
        .batch_execute("UPDATE t SET id = id + 10, parent = parent + 10")
        .expect("the outer statement restores every reference");
}

#[test]
fn omitted_keys_have_no_body_check() {
    let statements = translated(
        &schema("", false),
        "DELETE FROM p WHERE id = NEW.id; INSERT INTO t VALUES (3, 999);",
        &Pg2SqliteOptions::default().with_foreign_keys_omitted(),
    );
    let trigger = statements
        .iter()
        .find(|statement| statement.starts_with("CREATE TRIGGER"))
        .expect("body trigger");
    assert!(!trigger.contains("violates foreign key constraint"), "{trigger}");
}

diesel::table! {
    /// The backing table of `p`.
    p_rls (id) {
        id -> Integer,
        code -> Nullable<Text>,
    }
}

#[test]
fn a_key_into_a_withheld_column_has_no_body_check() {
    let options = Pg2SqliteOptions::default()
        .with_deployment(crate::helpers::deployment::deployment(["app"], []))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("key_write_exempt")
        .acting_as("app");
    let statements = translated(
        "CREATE ROLE app;
         CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE);
         CREATE TABLE t (id INT PRIMARY KEY, code TEXT REFERENCES p (code));
         GRANT SELECT (id) ON p TO app;
         GRANT ALL ON t TO app;",
        "INSERT INTO t VALUES (3, 'x');",
        &options,
    );
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    connection.batch_execute("PRAGMA foreign_keys = ON;").expect("enable foreign keys");
    key_write_exempt_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    for statement in &statements {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    // The backing table holds what the server sends a reader of `id` alone.
    diesel::insert_into(p_rls::table)
        .values((p_rls::id.eq(1), p_rls::code.eq(None::<&str>)))
        .execute(&mut connection)
        .expect("deliver p");
    key_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
        .batch_execute("INSERT INTO requests VALUES (1)")
        .expect("the key into the withheld code is the server's");
}

#[test]
fn a_composite_key_checks_only_wholly_nonnull_references() {
    for parent in ["1, 2", "NULL, 2"] {
        let schema = format!(
            "CREATE TABLE p (first INT, second INT, PRIMARY KEY (first, second));
             CREATE TABLE t (id INT PRIMARY KEY, first INT, second INT,
               CONSTRAINT composite_key FOREIGN KEY (first, second) REFERENCES p(first, second));
             INSERT INTO p VALUES (1, 2);
             INSERT INTO t VALUES (1, {parent});"
        );
        let mut connection =
            replica(&schema, "DELETE FROM p WHERE first = NEW.id AND second = 2; DELETE FROM t;");
        if parent == "1, 2" {
            assert_eq!(refusal(&mut connection), pg::FOREIGN_KEY_VIOLATION);
        } else {
            connection.batch_execute("INSERT INTO requests VALUES (1)").expect("null key");
        }
    }
}

diesel::define_sql_function! {
    /// Whether a write passes the guards.
    fn key_write_exempt() -> diesel::sql_types::Bool;
}

#[test]
fn a_table_without_an_accessible_row_identity_remains_unchecked() {
    let mut connection = replica(
        "CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE t (rowid INT, _rowid_ INT, oid INT, parent INT REFERENCES p(id));",
        "INSERT INTO t VALUES (1, 2, 3, 999); INSERT INTO p VALUES (999);",
    );
    connection
        .batch_execute("INSERT INTO requests VALUES (1)")
        .expect("the later statement repairs the unchecked reference");
}

diesel::table! {
    sqlite_master (name) {
        name -> Text,
    }
}

fn migrated_replica(schema: &str, body: &str, migration: &str) -> SqliteConnection {
    replica(
        &format!(
            "{schema}
             CREATE TABLE commands (id INT PRIMARY KEY);
             CREATE FUNCTION migrate_body() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {body} RETURN NEW; END $$;
             CREATE TRIGGER migrate_body AFTER INSERT ON commands
             FOR EACH ROW EXECUTE FUNCTION migrate_body();
             {migration};"
        ),
        "INSERT INTO commands VALUES (NEW.id);",
    )
}

/// A late trigger and foreign key retain stored rows and indexes.
#[test]
fn late_triggers_and_keys_keep_rows_and_indexes() {
    let source = "
        CREATE TABLE parents (id INT PRIMARY KEY);
        CREATE TABLE children (id INT PRIMARY KEY);
        CREATE INDEX children_identity ON children (id);
        INSERT INTO parents VALUES (1);
        INSERT INTO children VALUES (2);
        CREATE TABLE commands (id INT PRIMARY KEY);
        CREATE FUNCTION remove_parent() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN DELETE FROM parents WHERE id = NEW.id; DELETE FROM children; RETURN NEW; END $$;
        CREATE TRIGGER remove_parent AFTER INSERT ON commands
            FOR EACH ROW EXECUTE FUNCTION remove_parent();
        ALTER TABLE children ADD COLUMN parent INT REFERENCES parents(id);
        UPDATE children SET parent = 1;";
    let statements =
        translated(source, "INSERT INTO commands VALUES (NEW.id);", &Pg2SqliteOptions::default());
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    for statement in statements {
        connection.batch_execute(&statement).expect("apply translated statement");
    }
    let count = diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>(
        "(SELECT count(*) FROM children INDEXED BY children_identity WHERE id = 2 AND parent = 1)",
    ))
    .get_result::<i64>(&mut connection)
    .expect("read preserved row through its index");
    assert_eq!(count, 1);
    assert_eq!(refusal(&mut connection), pg::FOREIGN_KEY_VIOLATION);
    let count = diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>(
        "(SELECT count(*) FROM children WHERE id = 2 AND parent = 1)",
    ))
    .get_result::<i64>(&mut connection)
    .expect("read row after refused trigger");
    assert_eq!(count, 1);
}

#[test]
fn a_key_added_later_re_emits_no_trigger_on_an_unrelated_table() {
    let source = |migration: &str| {
        format!(
            "{}
             CREATE TABLE commands (id INT PRIMARY KEY);
             CREATE FUNCTION migrate_body() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN DELETE FROM p WHERE id = NEW.id; DELETE FROM t; RETURN NEW; END $$;
             CREATE TRIGGER migrate_body AFTER INSERT ON commands
             FOR EACH ROW EXECUTE FUNCTION migrate_body();
             {migration}",
            schema("", false)
        )
    };
    let creations = |migration: &str| {
        BothCatalogs::default()
            .sql(&source(migration))
            .expect("parse schema")
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect("translate schema")
            .into_vec()
            .iter()
            .filter(|statement| {
                statement.starts_with("CREATE TRIGGER") && statement.contains("migrate_body")
            })
            .count()
    };
    assert_eq!(
        creations("CREATE TABLE q (id INT PRIMARY KEY, parent INT REFERENCES t(id));"),
        creations(""),
    );
    let mut connection = migrated_replica(
        &schema("", false),
        "DELETE FROM t;",
        "CREATE TABLE q (id INT PRIMARY KEY, parent INT REFERENCES t(id));
         INSERT INTO q VALUES (5, 2)",
    );
    assert_eq!(refusal(&mut connection), pg::FOREIGN_KEY_VIOLATION);
}

/// Dropping the only trigger writing a key's tables ends the records of that
/// key and keeps the checks of the keys another trigger writes.
#[test]
fn a_dropped_trigger_leaves_the_checks_of_the_keys_others_write() {
    let writer = "CREATE TABLE s (id INT PRIMARY KEY);
         CREATE TABLE r (id INT PRIMARY KEY, parent INT REFERENCES s(id));
         CREATE FUNCTION write_r() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO r VALUES (NEW.id, NEW.id); RETURN NEW; END $$;
         CREATE TRIGGER write_r AFTER INSERT ON s FOR EACH ROW EXECUTE FUNCTION write_r()";
    let replica_after = |migration: &str| {
        migrated_replica(
            &schema("", false),
            "DELETE FROM p WHERE id = NEW.id; DELETE FROM t;",
            migration,
        )
    };
    let records = |connection: &mut SqliteConnection| {
        sqlite_master::table
            .filter(sqlite_master::name.like("%_body_records"))
            .count()
            .get_result::<i64>(connection)
            .expect("count the key records")
    };
    let mut written = replica_after(writer);
    let mut dropped = replica_after(&format!("{writer}; DROP TRIGGER write_r ON s"));
    assert_eq!((records(&mut written), records(&mut dropped)), (2, 1));
    dropped.batch_execute("INSERT INTO s VALUES (7)").expect("no trigger writes r");
    assert_eq!(refusal(&mut dropped), pg::FOREIGN_KEY_VIOLATION);
}

#[test]
fn a_replaced_body_gets_the_current_keys_checks() {
    let mut connection = migrated_replica(
        &schema("", false),
        "PERFORM 1;",
        "CREATE OR REPLACE FUNCTION migrate_body() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN DELETE FROM p WHERE id = NEW.id; DELETE FROM t; RETURN NEW; END $$",
    );
    assert_eq!(refusal(&mut connection), pg::FOREIGN_KEY_VIOLATION);
}

#[test]

fn a_temporary_table_shadowing_a_parent_keeps_its_keys_checks() {
    let shadow = "CREATE TEMP TABLE p (id INT PRIMARY KEY); INSERT INTO p VALUES (3)";
    for body in [
        "UPDATE t SET parent = 3;",
        "UPDATE t SET parent = 3; UPDATE t SET parent = 1;",
        "DELETE FROM public.p WHERE id = NEW.id; DELETE FROM t;",
    ] {
        let mut connection = migrated_replica(&schema("", false), body, shadow);
        assert_eq!(refusal(&mut connection), pg::FOREIGN_KEY_VIOLATION, "{body}");
        let mut connection = replica(&format!("{}{shadow};", schema("", false)), body);
        assert_eq!(refusal(&mut connection), pg::FOREIGN_KEY_VIOLATION, "{body}");
    }
    let mut connection = migrated_replica(&schema("", false), "UPDATE t SET parent = 1;", shadow);
    connection.batch_execute("INSERT INTO requests VALUES (1)").unwrap();
}

#[test]
fn body_frames_preserve_generated_values_shared_by_statements() {
    let source = "CREATE TABLE p (id UUID PRIMARY KEY);
         CREATE TABLE t (id UUID PRIMARY KEY REFERENCES p(id));
         CREATE TABLE commands (id INT PRIMARY KEY);
         CREATE FUNCTION insert_pair() RETURNS trigger LANGUAGE plpgsql AS $$
         DECLARE generated_id UUID;
         BEGIN
             generated_id := uuidv7();
             INSERT INTO p (id) VALUES (generated_id);
             INSERT INTO t (id) VALUES (generated_id);
             RETURN NEW;
         END $$;
         CREATE TRIGGER insert_pair AFTER INSERT ON commands
         FOR EACH ROW EXECUTE FUNCTION insert_pair();";
    let options = Pg2SqliteOptions::default()
        .with_uuid_representation(pg2sqlite::prelude::UuidRepresentation::Blob)
        .with_uuid_v7_function_name("uuidv7");
    let statements =
        BothCatalogs::default().sql(source).unwrap().translate_to_sql(&options).unwrap();
    let mut connection = crate::helpers::establish_connection();
    for statement in statements.into_vec() {
        connection.batch_execute(&statement).unwrap();
    }
    connection.batch_execute("INSERT INTO commands VALUES (1), (2)").unwrap();
}
