//! Parity for statement triggers whose bodies read their transition tables one
//! changed key at a time, which the replica runs as row triggers.
//!
//! The audit rows of one statement come in no order PostgreSQL defines, so
//! both engines' rows are compared sorted.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

diesel::table! {
    item_copies (namespace_id, id) {
        namespace_id -> Integer,
        id -> Integer,
        name -> Text,
        note -> Nullable<Text>,
    }
}

diesel::table! {
    item_audit_text (op, namespace_id, id) {
        op -> Text,
        namespace_id -> Integer,
        id -> Integer,
        old_row -> Nullable<Text>,
        new_row -> Nullable<Text>,
        actor -> Nullable<Text>,
    }
}

const SCHEMA: &str = "
CREATE TABLE items (
    namespace_id INTEGER NOT NULL,
    id INTEGER NOT NULL,
    name TEXT NOT NULL,
    note TEXT,
    PRIMARY KEY (namespace_id, id)
);
CREATE TABLE item_audit (
    op TEXT NOT NULL,
    namespace_id INTEGER NOT NULL,
    id INTEGER NOT NULL,
    old_row JSONB,
    new_row JSONB,
    actor TEXT
);
CREATE TABLE item_copies (
    namespace_id INTEGER NOT NULL,
    id INTEGER NOT NULL,
    name TEXT NOT NULL,
    note TEXT
);
CREATE VIEW item_audit_text AS
    SELECT op, namespace_id, id, old_row::text AS old_row, new_row::text AS new_row, actor
    FROM item_audit;

CREATE FUNCTION record_item_updates() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN
    INSERT INTO item_audit (op, namespace_id, id, old_row, new_row, actor)
    SELECT 'UPDATE', namespace_id, changed.id, to_jsonb(previous), to_jsonb(changed),
        caller.name || ' on ' || TG_TABLE_NAME
    FROM old_rows previous
    JOIN new_rows changed USING (namespace_id, id)
    CROSS JOIN (SELECT 'writer' AS name) caller
    WHERE (previous.name, previous.note) IS DISTINCT FROM (changed.name, changed.note);
    RETURN NULL;
END
$$;
CREATE ROLE statement_auditor NOLOGIN;
GRANT INSERT ON item_audit TO statement_auditor;
ALTER FUNCTION record_item_updates() OWNER TO statement_auditor;
CREATE TRIGGER items_update_audit AFTER UPDATE ON items
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION record_item_updates();

CREATE FUNCTION record_item_renames() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO item_audit (op, namespace_id, id, old_row, new_row)
    SELECT 'RENAME', namespace_id, id, to_jsonb(earlier), to_jsonb(later)
    FROM old_rows earlier
    JOIN new_rows later USING (namespace_id, id, note)
    WHERE earlier.name <> later.name OR earlier.note IS NULL;
    RETURN NULL;
END
$$;
CREATE TRIGGER items_rename_audit AFTER UPDATE ON items
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION record_item_renames();

CREATE FUNCTION record_item_inserts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO item_audit (op, namespace_id, id, new_row)
    SELECT 'INSERT', namespace_id, id, to_jsonb(added) FROM new_rows added;
    INSERT INTO item_copies SELECT * FROM new_rows;
    RETURN NULL;
END
$$;

CREATE FUNCTION copy_item_notes() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO item_copies SELECT later.* FROM old_rows earlier
    JOIN new_rows later USING (namespace_id, id)
    WHERE earlier.note IS DISTINCT FROM later.note;
    INSERT INTO item_copies SELECT later.namespace_id, later.id, marker.* FROM old_rows earlier
    JOIN new_rows later USING (namespace_id, id)
    CROSS JOIN (SELECT 'noted' AS name, 'marker' AS note) marker
    WHERE earlier.note IS DISTINCT FROM later.note;
    RETURN NULL;
END
$$;
CREATE TRIGGER items_note_copies AFTER UPDATE ON items
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION copy_item_notes();
CREATE TRIGGER items_insert_audit AFTER INSERT ON items
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION record_item_inserts();

CREATE FUNCTION record_item_deletes() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO item_audit (op, namespace_id, id, old_row)
    SELECT 'DELETE', removed.namespace_id, removed.id, to_jsonb(removed)
    FROM gone AS removed
    WHERE removed.note IS NOT NULL;
    RETURN NULL;
END
$$;
CREATE TRIGGER items_delete_audit AFTER DELETE ON items
    REFERENCING OLD TABLE AS gone
    FOR EACH STATEMENT EXECUTE FUNCTION record_item_deletes();
";

const WRITES: &[&str] = &[
    "INSERT INTO items VALUES (1, 1, 'a', NULL), (1, 2, 'renamed', 'n'), (2, 1, 'a', 'n')",
    "UPDATE items SET name = 'renamed' WHERE namespace_id = 1",
    "UPDATE items SET note = note",
    "UPDATE items SET id = 9 WHERE namespace_id = 2",
    "UPDATE items SET note = 'x' WHERE id IN (1, 9)",
    "UPDATE items SET name = name || '!', note = CASE WHEN id = 2 THEN note ELSE 'y' END \
     WHERE namespace_id = 1",
    "DELETE FROM items WHERE id = 1 OR name = 'a'",
    "INSERT INTO items VALUES (3, 1, 'z', NULL)",
    "DELETE FROM items",
];

type AuditRow = (String, i32, i32, Option<String>, Option<String>, Option<String>);

macro_rules! audit {
    ($connection:expr) => {
        item_audit_text::table
            .select((
                item_audit_text::op,
                item_audit_text::namespace_id,
                item_audit_text::id,
                item_audit_text::old_row,
                item_audit_text::new_row,
                item_audit_text::actor,
            ))
            .order((
                item_audit_text::op,
                item_audit_text::namespace_id,
                item_audit_text::id,
                item_audit_text::old_row,
            ))
            .load::<AuditRow>($connection)
            .expect("read the audit rows")
    };
}

/// PostgreSQL's `row` with its documents spelled without whitespace, as
/// SQLite's JSON functions write them. No value of the fixture holds a
/// separator.
fn as_the_replica_spaces_it(row: AuditRow) -> AuditRow {
    let (op, namespace_id, id, old_row, new_row, actor) = row;
    let tight = |document: String| document.replace(": ", ":").replace(", ", ",");
    (op, namespace_id, id, old_row.map(tight), new_row.map(tight), actor)
}

type CopyRow = (i32, i32, String, Option<String>);

/// The copied rows, sorted here since the engines sort `NULL` apart.
macro_rules! copies {
    ($connection:expr) => {{
        let mut rows = item_copies::table.load::<CopyRow>($connection).expect("read the copies");
        rows.sort_unstable();
        rows
    }};
}

fn replica() -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        // The translator's own statements, which no typed query expresses.
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

#[test]
fn each_changed_key_is_audited_once_as_postgresql_audits_it() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("apply the schema");
    let mut sqlite = replica();
    for write in WRITES {
        postgres_harness::apply(postgres.connection(), write).expect(write);
        // The write under test, which runs as the replica's application writes
        // it.
        sqlite.batch_execute(write).unwrap_or_else(|error| panic!("{write}: {error}"));
        let expected: Vec<AuditRow> =
            audit!(postgres.connection()).into_iter().map(as_the_replica_spaces_it).collect();
        assert_eq!(audit!(&mut sqlite), expected, "after {write}");
        assert_eq!(copies!(&mut sqlite), copies!(postgres.connection()), "after {write}");
    }
    let operations: Vec<String> =
        audit!(postgres.connection()).into_iter().map(|(operation, ..)| operation).collect();
    assert_eq!(
        operations,
        [
            "DELETE", "DELETE", "DELETE", "INSERT", "INSERT", "INSERT", "INSERT", "RENAME",
            "UPDATE", "UPDATE", "UPDATE", "UPDATE", "UPDATE"
        ]
    );
}
