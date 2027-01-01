//! Parity for trigger functions reading the arguments of the trigger that runs
//! them through `TG_ARGV`.

use diesel::prelude::*;
use pg2sqlite::prelude::{Error, Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{
    catalogs::BothCatalogs, postgres as postgres_harness, run_translated::run_translated_with,
};

diesel::table! {
    recorded (line) {
        line -> Text,
    }
}

const READ: &str = "SELECT line FROM recorded ORDER BY line;";

/// Runs `batch` on PostgreSQL and on its replica and returns the lines the
/// view `recorded` answers, once both answer the same ones.
fn recorded_lines(batch: &str) -> Vec<String> {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), batch).expect("PostgreSQL applies the batch");
    // Sorted here, since the two engines collate text apart.
    let mut expected: Vec<String> = recorded::table
        .select(recorded::line)
        .load(postgres.connection())
        .expect("read what PostgreSQL recorded");
    expected.sort_unstable();
    drop(postgres);
    let options = Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Text);
    let mut replica: Vec<String> = run_translated_with(&format!("{batch}{READ}"), &options)
        .into_iter()
        .map(|line| line.expect("a line"))
        .collect();
    replica.sort_unstable();
    assert_eq!(replica, expected);
    expected
}

/// One audit function serves tables that name their owner in different
/// columns, each trigger passing the names.
#[test]
fn two_tables_share_an_audit_function_through_their_arguments() {
    let lines = recorded_lines(
        "
CREATE SCHEMA authz;
CREATE SCHEMA authz_write;
CREATE TYPE authz.resource_kind AS ENUM ('recipe', 'protocol');
CREATE TABLE parameters (
    id INTEGER PRIMARY KEY,
    owner_namespace_id UUID NOT NULL,
    owner_id UUID NOT NULL,
    owner_kind authz.resource_kind NOT NULL
);
CREATE TABLE steps (
    id INTEGER PRIMARY KEY,
    recipe_namespace_id UUID NOT NULL,
    recipe_id UUID NOT NULL,
    recipe_kind authz.resource_kind NOT NULL
);
CREATE TABLE audit_events (
    table_name TEXT NOT NULL,
    operation TEXT NOT NULL,
    resource_namespace_id UUID,
    resource_id UUID,
    resource_kind authz.resource_kind
);
CREATE VIEW recorded AS
    SELECT table_name || ' ' || operation || ' ' || resource_namespace_id::text || ' '
        || resource_id::text || ' ' || resource_kind::text AS line
    FROM audit_events;
CREATE FUNCTION authz_write.record_owned_audit_event() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  changed JSONB;
  root_namespace_id UUID;
  root_id UUID;
  root_kind authz.resource_kind;
BEGIN
  IF TG_OP = 'DELETE' THEN
    changed := to_jsonb(OLD);
  ELSE
    changed := to_jsonb(NEW);
  END IF;
  root_namespace_id := (changed ->> TG_ARGV[0])::UUID;
  root_id := (changed ->> TG_ARGV[1])::UUID;
  root_kind := (changed ->> TG_ARGV[2])::authz.resource_kind;
  INSERT INTO public.audit_events
    (table_name, operation, resource_namespace_id, resource_id, resource_kind)
  VALUES (TG_TABLE_NAME::TEXT, TG_OP, root_namespace_id, root_id, root_kind);
  RETURN NULL;
END
$$;
CREATE ROLE audit_writer NOLOGIN;
GRANT USAGE ON SCHEMA authz TO audit_writer;
GRANT INSERT ON audit_events TO audit_writer;
ALTER FUNCTION authz_write.record_owned_audit_event() OWNER TO audit_writer;
CREATE TRIGGER parameters_audit AFTER INSERT OR DELETE ON public.parameters
  FOR EACH ROW EXECUTE FUNCTION
  authz_write.record_owned_audit_event('owner_namespace_id', 'owner_id', 'owner_kind');
CREATE TRIGGER parameters_update_audit AFTER UPDATE ON public.parameters
  FOR EACH ROW WHEN (OLD IS DISTINCT FROM NEW) EXECUTE FUNCTION
  authz_write.record_owned_audit_event('owner_namespace_id', 'owner_id', 'owner_kind');
CREATE TRIGGER steps_audit AFTER INSERT OR UPDATE OR DELETE ON public.steps
  FOR EACH ROW EXECUTE FUNCTION
  authz_write.record_owned_audit_event('recipe_namespace_id', 'recipe_id', 'recipe_kind');

INSERT INTO parameters VALUES
    (1, '00000000-0000-0000-0000-0000000000a1', '00000000-0000-0000-0000-0000000000b1', 'recipe'),
    (2, '00000000-0000-0000-0000-0000000000a1', '00000000-0000-0000-0000-0000000000b2', 'protocol');
INSERT INTO steps VALUES
    (1, '00000000-0000-0000-0000-0000000000c1', '00000000-0000-0000-0000-0000000000d1', 'recipe');
UPDATE parameters SET owner_id = '00000000-0000-0000-0000-0000000000b3' WHERE id = 1;
UPDATE steps SET recipe_kind = 'protocol';
DELETE FROM parameters WHERE id = 2;
DELETE FROM steps;
",
    );
    assert_eq!(lines.len(), 7, "{lines:#?}");
}

/// Each argument reads as the text PostgreSQL stores for it, and an index
/// outside the arguments reads `NULL`.
#[test]
fn each_argument_reads_as_the_text_postgresql_keeps() {
    let lines = recorded_lines(
        r#"
CREATE TABLE items (id INTEGER PRIMARY KEY);
CREATE TABLE seen (reader TEXT NOT NULL, position INTEGER NOT NULL, argument TEXT);
CREATE VIEW recorded AS
    SELECT reader || ' ' || position::text || ' ' || coalesce('<' || argument || '>', 'NULL') AS line
    FROM seen;
CREATE FUNCTION record_arguments() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO seen VALUES
        (TG_TABLE_NAME || ' ' || TG_WHEN, -1, TG_ARGV[-1]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 0, tg_argv[0]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 1, TG_ARGV[1]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 2, TG_ARGV[2]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 3, TG_ARGV[3]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 4, TG_ARGV[4]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 5, TG_ARGV[5]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 6, TG_ARGV[6]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 7, TG_ARGV[7]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 8, TG_ARGV[8]),
        (TG_TABLE_NAME || ' ' || TG_WHEN, 9, TG_ARGV[9]);
    IF TG_ARGV[0] IS NULL THEN
        INSERT INTO seen VALUES ('no argument', 0, TG_ARGV[0]);
    ELSIF TG_ARGV[0] = 'it''s' THEN
        INSERT INTO seen VALUES ('first argument', 0, TG_ARGV[0]);
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER items_early BEFORE INSERT ON items FOR EACH ROW EXECUTE FUNCTION
    record_arguments('it''s', E'a\tb', $q$dollar$q$, 42, 007, 1.50, 5000000000, Bare_Name, "Quoted");
CREATE TRIGGER items_late AFTER INSERT ON items FOR EACH ROW EXECUTE FUNCTION record_arguments();
INSERT INTO items VALUES (1);
"#,
    );
    assert_eq!(lines.len(), 24, "{lines:#?}");
}

/// A value assigned to `NEW` reads the arguments of the trigger assigning it.
#[test]
fn assigned_values_read_the_arguments() {
    let lines = recorded_lines(
        "
CREATE TABLE notes (id INTEGER PRIMARY KEY, label TEXT, missing TEXT);
CREATE TABLE tags (id INTEGER PRIMARY KEY, label TEXT, missing TEXT);
CREATE VIEW recorded AS
    SELECT 'notes ' || label || ' ' || coalesce(missing, 'NULL') AS line FROM notes
    UNION ALL
    SELECT 'tags ' || label || ' ' || coalesce(missing, 'NULL') FROM tags;
CREATE FUNCTION fill_label() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.label := TG_ARGV[0] || ' ' || NEW.label;
    NEW.missing := TG_ARGV[1];
    RETURN NEW;
END $$;
CREATE TRIGGER notes_fill BEFORE INSERT OR UPDATE ON notes
    FOR EACH ROW EXECUTE FUNCTION fill_label('note');
CREATE TRIGGER tags_fill BEFORE INSERT ON tags
    FOR EACH ROW EXECUTE FUNCTION fill_label('tag', 'given');
INSERT INTO notes VALUES (1, 'a', 'x'), (2, 'b', NULL);
INSERT INTO tags VALUES (1, 'c', NULL);
UPDATE notes SET label = 'd' WHERE id = 2;
",
    );
    assert_eq!(lines, ["notes note a NULL", "notes note d NULL", "tags tag c given"]);
}

/// A trigger whose function reads `read`.
fn reading(read: &str) -> String {
    format!(
        "CREATE TABLE items (id INTEGER PRIMARY KEY);
CREATE TABLE seen (argument TEXT);
CREATE FUNCTION record_argument() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    place INTEGER := 0;
BEGIN
    INSERT INTO seen VALUES ({read});
    RETURN NEW;
END $$;
CREATE TRIGGER items_seen AFTER INSERT ON items
    FOR EACH ROW EXECUTE FUNCTION record_argument('first', 'second');"
    )
}

/// The refusal translating `batch` answers.
fn refusal(batch: &str) -> String {
    let translated =
        BothCatalogs::default().sql(batch).expect("parse").translate(&Pg2SqliteOptions::default());
    match translated {
        Err(Error::TranslationRefusal(refusal)) => refusal.detail().to_string(),
        other => panic!("not refused: {other:?}"),
    }
}

/// The trigger has one argument list, and an index only a run knows picks no
/// argument when it is translated.
#[test]
fn a_read_at_no_constant_index_is_refused_naming_it() {
    for (read, named) in [
        ("TG_ARGV[place]", "TG_ARGV[place]"),
        ("TG_ARGV[NEW.id]", "TG_ARGV[NEW.id]"),
        ("TG_ARGV[3000000000]", "TG_ARGV[3000000000]"),
        ("TG_ARGV[0:1]::text", "TG_ARGV"),
        ("TG_ARGV::text", "TG_ARGV"),
    ] {
        let detail = refusal(&reading(read));
        assert!(detail.contains(named), "{read}: {detail}");
    }
}

/// The catalog answers no trigger arguments, so a returned column assigned
/// from one is refused, where reading the argument as `NULL` would return a
/// value the row does not hold.
#[test]
fn a_returned_column_assigned_from_an_argument_is_refused() {
    let detail = refusal(
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, label TEXT);
CREATE FUNCTION fill_label() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.label := TG_ARGV[0];
    RETURN NEW;
END $$;
CREATE TRIGGER notes_fill BEFORE INSERT ON notes
    FOR EACH ROW EXECUTE FUNCTION fill_label('note');
INSERT INTO notes VALUES (1, 'a') RETURNING label;",
    );
    assert!(detail.contains("notes_fill"), "{detail}");
}
