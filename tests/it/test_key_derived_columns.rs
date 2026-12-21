//! A column only a `BEFORE` row trigger the replica leaves to the server
//! fills, which a foreign key fixes from the columns the client writes.
//!
//! The replica reads such a column from the row the key references, so the
//! policies and checks reading it judge a client write as PostgreSQL does
//! once the trigger has filled it, and leaves the parts reading the column to
//! the server where it holds no such row.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use diesel::{QueryResult, RunQueryDsl, SqliteConnection, prelude::*, sql_types::Bool};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, TranslationWarning};

use crate::helpers;

diesel::table! {
    nodes (id) {
        id -> Integer,
        parent_id -> Nullable<Integer>,
        parent_kind -> Nullable<Text>,
        note -> Nullable<Text>,
    }
}

diesel::table! {
    parents_rls (id) {
        id -> Integer,
        kind -> Text,
        owner_id -> Integer,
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
        .with_acting_role("app")
        .with_delivery_function("derived_write_exempt")
}

/// The replica of `schema` holding the parents the acting role reads, a
/// folder 7, an archive 8 and a project 9, but not the parent 10 it cannot
/// read.
fn replica(schema: &str) -> SqliteConnection {
    let mut connection =
        helpers::apply_with_options(schema, &options()).expect("apply the replica");
    let exempt = Arc::new(AtomicBool::new(true));
    let delivering = Arc::clone(&exempt);
    derived_write_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        delivering.load(Ordering::Relaxed)
    })
    .expect("register the delivery function");
    diesel::insert_into(parents_rls::table)
        .values(
            [(7, "folder"), (8, "archive"), (9, "project")]
                .map(|(id, kind)| {
                    (
                        parents_rls::id.eq(id),
                        parents_rls::kind.eq(kind),
                        parents_rls::owner_id.eq(1),
                    )
                })
                .to_vec(),
        )
        .execute(&mut connection)
        .expect("the server delivers the parents");
    exempt.store(false, Ordering::Relaxed);
    connection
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
