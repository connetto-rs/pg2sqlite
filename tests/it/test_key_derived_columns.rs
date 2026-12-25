//! A column only a `BEFORE` row trigger the replica leaves to the server
//! fills, which a foreign key fixes from the columns the client writes.
//!
//! The replica reads such a column from the row the key references, so the
//! policies and checks reading it judge a client write as PostgreSQL does
//! once the trigger has filled it, and leaves the parts reading the column to
//! the server where it holds no such row.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use diesel::{
    QueryResult, RunQueryDsl, SqliteConnection, connection::SimpleConnection, prelude::*,
    sql_types::Bool,
};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, TranslationWarning};

use crate::{helpers, helpers::acting::ActingAs};

diesel::table! {
    nodes (id) {
        id -> Integer,
        parent_id -> Nullable<Integer>,
        parent_kind -> Nullable<Text>,
        note -> Nullable<Text>,
    }
}

#[declare_sql_function]
extern "SQL" {
    /// The function marking a statement as one applying the server's rows.
    fn derived_write_exempt() -> Bool;
}

const SCHEMA: &str = "
CREATE ROLE app;
CREATE ROLE archivist BYPASSRLS;
CREATE TABLE parents (id INT PRIMARY KEY, kind TEXT NOT NULL, owner_id INT NOT NULL,
  UNIQUE (id, kind));
ALTER TABLE parents ENABLE ROW LEVEL SECURITY;
CREATE POLICY parents_own ON parents TO app USING (owner_id = 1);
CREATE TABLE nodes (
  id INT PRIMARY KEY,
  parent_id INT,
  parent_kind TEXT,
  note TEXT,
  CONSTRAINT nodes_parent_fkey FOREIGN KEY (parent_id, parent_kind) REFERENCES parents (id, kind),
  CONSTRAINT nodes_rooted CHECK ((parent_id IS NULL) = (parent_kind IS NULL)),
  CONSTRAINT nodes_not_project CHECK (parent_kind <> 'project')
);
ALTER TABLE nodes ENABLE ROW LEVEL SECURITY;
CREATE POLICY nodes_read ON nodes FOR SELECT TO app USING (true);
CREATE POLICY nodes_insert ON nodes FOR INSERT TO app
  WITH CHECK (parent_kind IN ('folder', 'project'));
CREATE POLICY nodes_update ON nodes FOR UPDATE TO app USING (true)
  WITH CHECK (parent_kind IN ('folder', 'project'));
GRANT SELECT ON parents TO app, archivist;
GRANT SELECT, INSERT, UPDATE ON nodes TO app;
CREATE FUNCTION copy_kind() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  SELECT parent.kind INTO NEW.parent_kind FROM public.parents parent WHERE parent.id = NEW.parent_id;
  RETURN NEW;
END $$;
ALTER FUNCTION copy_kind() OWNER TO archivist;
CREATE TRIGGER nodes_copy BEFORE INSERT ON nodes FOR EACH ROW EXECUTE FUNCTION copy_kind();
CREATE TRIGGER nodes_move BEFORE UPDATE ON nodes
  FOR EACH ROW WHEN (OLD.parent_id IS DISTINCT FROM NEW.parent_id)
  EXECUTE FUNCTION copy_kind();
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .with_rls_audit_table_name("rls_audit")
        .acting_as("app")
        .with_delivery_function("derived_write_exempt")
}

/// The replica of `schema` after the server delivered the rows `delivered`
/// writes.
fn delivered(schema: &str, delivered: &str) -> SqliteConnection {
    let mut connection =
        helpers::apply_with_options(schema, &options()).expect("apply the replica");
    let exempt = Arc::new(AtomicBool::new(true));
    let delivering = Arc::clone(&exempt);
    derived_write_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        delivering.load(Ordering::Relaxed)
    })
    .expect("register the delivery function");
    connection.batch_execute(delivered).expect("the server delivers its rows");
    exempt.store(false, Ordering::Relaxed);
    connection
}

/// The parents the acting role reads, a folder 7, an archive 8 and a
/// project 9, but not the parent 10 it cannot read.
const PARENTS: &str = "INSERT INTO parents_rls (id, kind, owner_id) VALUES (7, 'folder', 1), \
                       (8, 'archive', 1), (9, 'project', 1);";

/// The replica of `schema` holding [`PARENTS`].
fn replica(schema: &str) -> SqliteConnection {
    delivered(schema, PARENTS)
}

fn insert(connection: &mut SqliteConnection, id: i32, parent: i32) -> QueryResult<usize> {
    diesel::insert_into(nodes::table)
        .values((nodes::id.eq(id), nodes::parent_id.eq(parent)))
        .execute(connection)
}

/// Asserts that `result` is an insert the error containing `refusal` refused.
fn refused(result: QueryResult<usize>, refusal: &str) {
    let error = result.expect_err("the insert must be refused");
    assert!(error.to_string().contains(refusal), "{error}");
}

const POLICY_REFUSAL: &str = "new row violates row-level security policy";

const PROJECT_REFUSAL: &str =
    "new row for relation \"nodes\" violates check constraint \"nodes_not_project\"";

/// The constructs on `nodes` left to the server, other than triggers, by
/// construct and name, each with whether its report names `nodes_parent_fkey`.
fn left(schema: &str) -> Vec<(String, String, bool)> {
    let mut left: Vec<(String, String, bool)> = Pg2Sqlite::default()
        .sql(schema)
        .expect("parse")
        .translate_with_report(&options())
        .expect("translate")
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { construct, name, table, reason }
                    if table == "nodes" && construct != "TRIGGER" =>
                {
                    Some((construct, name, reason.contains("nodes_parent_fkey")))
                }
                _ => None,
            }
        })
        .collect();
    left.sort();
    left
}

fn reports(expected: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
    expected
        .iter()
        .map(|(construct, name, keyed)| ((*construct).to_owned(), (*name).to_owned(), *keyed))
        .collect()
}

#[test]
fn a_policy_and_checks_read_the_kind_the_key_fixes_from_the_parent() {
    let mut connection = replica(SCHEMA);
    insert(&mut connection, 1, 7).expect("PostgreSQL copies folder before the policy reads it");
    refused(insert(&mut connection, 2, 8), POLICY_REFUSAL);
    refused(insert(&mut connection, 3, 9), PROJECT_REFUSAL);
    let stored: Option<String> = nodes::table
        .filter(nodes::id.eq(1))
        .select(nodes::parent_kind)
        .first(&mut connection)
        .expect("the node is stored");
    assert_eq!(stored, None, "the stored row keeps what the client wrote");
}

fn update(
    connection: &mut SqliteConnection,
    parent: i32,
    note: Option<&str>,
) -> QueryResult<usize> {
    diesel::update(nodes::table.filter(nodes::id.eq(1)))
        .set((nodes::parent_id.eq(parent), nodes::note.eq(note)))
        .execute(connection)
}

#[test]
fn an_update_of_a_node_written_offline_reads_the_kind_of_its_parent() {
    let mut connection = replica(SCHEMA);
    insert(&mut connection, 1, 7).expect("PostgreSQL copies folder before the policy reads it");
    update(&mut connection, 7, Some("kept"))
        .expect("PostgreSQL holds the copied folder on a node that does not move");
    refused(update(&mut connection, 8, None), POLICY_REFUSAL);
    refused(update(&mut connection, 9, None), PROJECT_REFUSAL);
    update(&mut connection, 10, None).expect("the server decides on a parent the replica lacks");
}

#[test]
fn a_parent_the_replica_does_not_hold_leaves_the_reads_to_the_server() {
    let mut connection = replica(SCHEMA);
    insert(&mut connection, 1, 10).expect("the server decides on a parent the replica lacks");
    assert_eq!(
        left(SCHEMA),
        reports(&[
            ("CHECK", "nodes_not_project", true),
            ("CHECK", "nodes_rooted", true),
            ("POLICY", "nodes_insert", true),
            ("POLICY", "nodes_update", true),
        ])
    );
}

#[test]
fn a_negated_part_reading_the_kind_admits_a_parent_the_replica_lacks() {
    let schema = SCHEMA.replacen(
        "CHECK (parent_kind <> 'project')",
        "CHECK (NOT (parent_kind = 'project'))",
        1,
    );
    assert_ne!(schema, SCHEMA);
    let mut connection = replica(&schema);
    insert(&mut connection, 1, 7).expect("a folder child passes the check");
    refused(insert(&mut connection, 3, 9), PROJECT_REFUSAL);
    insert(&mut connection, 2, 10).expect("the server decides on a parent the replica lacks");
}

#[test]
fn a_check_judged_on_the_stored_row_reads_the_parent_through_the_node_s_key() {
    let mut schema = SCHEMA
        .replacen(
            "CREATE TABLE parents (id INT PRIMARY KEY,",
            "CREATE TABLE parents (id INT PRIMARY KEY, parent_id INT,",
            1,
        )
        .replacen(
            "CHECK (parent_kind <> 'project')",
            "CHECK (parent_kind <> 'project' OR note IS DISTINCT FROM 'stamped')",
            1,
        );
    schema.push_str(
        "CREATE FUNCTION stamp() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.note := 'stamped';
  RETURN NEW;
END $$;
CREATE TRIGGER nodes_stamp BEFORE INSERT ON nodes FOR EACH ROW EXECUTE FUNCTION stamp();
",
    );
    let mut connection = replica(&schema);
    insert(&mut connection, 1, 7).expect("a folder child passes the check");
    refused(insert(&mut connection, 3, 9), PROJECT_REFUSAL);
    insert(&mut connection, 2, 10).expect("the server decides on a parent the replica lacks");
}

/// [`SCHEMA`] with each parent keyed within a namespace, so the key fixing
/// `parent_kind` reads two columns the client writes.
fn namespaced() -> String {
    let schema = SCHEMA
        .replacen(
            "CREATE TABLE parents (id INT PRIMARY KEY, kind TEXT NOT NULL, owner_id INT NOT NULL,\n  \
             UNIQUE (id, kind));",
            "CREATE TABLE parents (namespace_id INT, id INT, kind TEXT NOT NULL, owner_id INT NOT \
             NULL,\n  PRIMARY KEY (namespace_id, id), UNIQUE (namespace_id, id, kind));",
            1,
        )
        .replacen("  parent_id INT,\n", "  parent_namespace_id INT,\n  parent_id INT,\n", 1)
        .replacen(
            "FOREIGN KEY (parent_id, parent_kind) REFERENCES parents (id, kind)",
            "FOREIGN KEY (parent_namespace_id, parent_id, parent_kind)\n    REFERENCES parents \
             (namespace_id, id, kind)",
            1,
        )
        .replacen(
            "WHERE parent.id = NEW.parent_id;",
            "WHERE parent.namespace_id = NEW.parent_namespace_id AND parent.id = NEW.parent_id;",
            1,
        );
    assert_eq!(schema.matches("namespace_id").count(), 8, "{schema}");
    schema
}

#[test]
fn a_key_over_two_written_columns_reads_the_parent_both_name() {
    let mut connection = delivered(
        &namespaced(),
        "INSERT INTO parents_rls (namespace_id, id, kind, owner_id) VALUES (1, 7, 'folder', 1), \
         (1, 8, 'archive', 1), (1, 9, 'project', 1);",
    );
    let mut insert = |id: i32, namespace: i32, parent: i32| {
        diesel::sql_query(format!(
            "INSERT INTO nodes (id, parent_namespace_id, parent_id) VALUES ({id}, {namespace}, \
             {parent})"
        ))
        .execute(&mut connection)
    };
    insert(1, 1, 7).expect("PostgreSQL copies folder before the policy reads it");
    refused(insert(2, 1, 8), POLICY_REFUSAL);
    refused(insert(3, 1, 9), PROJECT_REFUSAL);
    insert(4, 2, 9).expect("the server decides on a parent the replica lacks");
}

#[test]
fn a_check_reading_two_columns_keys_fix_from_one_parent_reads_both() {
    let schema = SCHEMA
        .replacen("  UNIQUE (id, kind));", "  UNIQUE (id, kind), UNIQUE (id, owner_id));", 1)
        .replacen("  parent_kind TEXT,\n", "  parent_kind TEXT,\n  parent_owner_id INT,\n", 1)
        .replacen(
            "CHECK ((parent_id IS NULL) = (parent_kind IS NULL))",
            "CHECK ((parent_id IS NULL) = (parent_kind IS NULL)\n    AND (parent_id IS NULL) = \
             (parent_owner_id IS NULL)),\n  CONSTRAINT nodes_parent_owner_fkey FOREIGN KEY \
             (parent_id, parent_owner_id)\n    REFERENCES parents (id, owner_id)",
            1,
        )
        .replacen(
            "CHECK (parent_kind <> 'project')",
            "CHECK (coalesce(parent_kind, parent_owner_id::text) <> 'project')",
            1,
        )
        .replacen(
            "SELECT parent.kind INTO NEW.parent_kind",
            "SELECT parent.kind, parent.owner_id INTO NEW.parent_kind, NEW.parent_owner_id",
            1,
        );
    assert_eq!(schema.matches("parent_owner_id").count(), 5, "{schema}");
    let mut connection = replica(&schema);
    insert(&mut connection, 1, 7).expect("a folder child passes the check");
    refused(insert(&mut connection, 3, 9), PROJECT_REFUSAL);
    insert(&mut connection, 2, 10).expect("the server decides on a parent the replica lacks");
}

#[test]
fn a_column_two_conditional_triggers_fill_is_left_to_the_server_where_either_fires() {
    let mut schema = SCHEMA.replacen(
        "REFERENCES parents (id, kind),",
        "REFERENCES parents (id, kind) DEFERRABLE INITIALLY DEFERRED,",
        1,
    );
    schema.push_str(
        "CREATE TRIGGER nodes_recopy BEFORE UPDATE ON nodes
  FOR EACH ROW WHEN (NEW.note = 'recopy') EXECUTE FUNCTION copy_kind();
",
    );
    let mut connection = delivered(
        &schema,
        &format!(
            "{PARENTS} INSERT INTO nodes_rls (id, parent_id, parent_kind) VALUES (1, 8, 'archive');"
        ),
    );
    update(&mut connection, 8, Some("recopy")).expect("the server copies the kind it judges");
    refused(update(&mut connection, 8, Some("kept")), POLICY_REFUSAL);
    update(&mut connection, 7, Some("kept")).expect("the server copies the kind of a new parent");
}

#[test]
fn a_parent_the_acting_role_cannot_read_leaves_the_reads_to_the_server() {
    let schema = SCHEMA.replacen(
        "GRANT SELECT ON parents TO app, archivist;",
        "GRANT SELECT ON parents TO archivist;",
        1,
    );
    assert_ne!(schema, SCHEMA);
    let mut connection = delivered(&schema, "");
    insert(&mut connection, 1, 9).expect("the server decides on a parent the replica lacks");
    let reported = left(&schema);
    assert!(reported.contains(&reports(&[("POLICY", "nodes_insert", false)])[0]), "{reported:?}");
}

#[test]
fn a_trigger_also_firing_on_delete_is_reported_filling_on_insert() {
    let schema = SCHEMA.replacen(
        "CREATE TRIGGER nodes_copy BEFORE INSERT ON nodes",
        "CREATE TRIGGER nodes_copy BEFORE INSERT OR DELETE ON nodes",
        1,
    );
    assert_ne!(schema, SCHEMA);
    let reason = Pg2Sqlite::default()
        .sql(&schema)
        .expect("parse")
        .translate_with_report(&options())
        .expect("translate")
        .warnings
        .into_iter()
        .find_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { name, reason, .. } if name == "nodes_insert" => {
                    Some(reason)
                }
                _ => None,
            }
        })
        .expect("nodes_insert is reported");
    assert!(
        reason.starts_with("TRIGGER nodes_copy on nodes fills parent_kind on INSERT and "),
        "{reason}"
    );
}

fn insert_root(connection: &mut SqliteConnection, id: i32) -> QueryResult<usize> {
    diesel::insert_into(nodes::table).values(nodes::id.eq(id)).execute(connection)
}

#[test]
fn a_node_without_a_parent_reads_the_kind_its_checks_prove_null() {
    let mut connection = replica(SCHEMA);
    refused(insert_root(&mut connection, 4), POLICY_REFUSAL);
    let schema = SCHEMA.replacen(
        "CHECK ((parent_id IS NULL) = (parent_kind IS NULL))",
        "CHECK (parent_id IS NULL OR parent_kind IS NOT NULL)",
        1,
    );
    assert_ne!(schema, SCHEMA);
    let mut connection = replica(&schema);
    insert_root(&mut connection, 4).expect("no check proves parent_kind NULL without a parent");
    refused(insert(&mut connection, 2, 8), POLICY_REFUSAL);
}

/// Each variant of [`SCHEMA`] under which the key does not fix `parent_kind`,
/// with what it changes.
const UNFIXED: [(&str, &str, &str); 2] = [
    (
        "  CONSTRAINT nodes_rooted CHECK ((parent_id IS NULL) = (parent_kind IS NULL)),\n",
        "",
        "no check proves parent_kind non-NULL",
    ),
    (
        "REFERENCES parents (id, kind),",
        "REFERENCES parents (id, kind) DEFERRABLE INITIALLY DEFERRED,",
        "a deferred key",
    ),
];

#[test]
fn a_column_the_key_does_not_fix_leaves_the_parts_reading_it_to_the_server() {
    for (from, to, variant) in UNFIXED {
        let schema = SCHEMA.replacen(from, to, 1);
        assert_ne!(schema, SCHEMA, "{variant}");
        let mut connection = replica(&schema);
        insert(&mut connection, 2, 8).unwrap_or_else(|error| panic!("{variant}: {error}"));
        insert(&mut connection, 3, 9).unwrap_or_else(|error| panic!("{variant}: {error}"));
        let reported = left(&schema);
        assert!(reported.contains(&reports(&[("POLICY", "nodes_insert", false)])[0]), "{variant}");
        assert!(
            reported.contains(&reports(&[("CHECK", "nodes_not_project", false)])[0]),
            "{variant}"
        );
    }
}
