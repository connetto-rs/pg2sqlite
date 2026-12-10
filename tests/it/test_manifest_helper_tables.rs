//! The translation manifest names every table the replica holds: each source
//! table through its entry, and each table the translation adds for itself
//! as a helper, so an embedder reporting changed tables, recording a
//! changeset or exporting rows leaves them out by name.

extern crate alloc;

use alloc::collections::BTreeSet;

use diesel::prelude::*;
use pg2sqlite::{
    prelude::{
        HelperKind, HelperTable, Pg2Sqlite, Pg2SqliteOptions, Placement, TranslationManifest,
    },
    traits::UuidRepresentation,
};
use sql_traits::structs::Deployment;

use crate::helpers;

diesel::table! {
    pragma_table_list (schema, name) {
        schema -> Text,
        name -> Text,
        #[sql_name = "type"]
        kind -> Text,
    }
}

const STAMPED: &str = "
CREATE TABLE effects (id INT PRIMARY KEY, label TEXT NOT NULL, stamp TEXT NOT NULL);
CREATE FUNCTION stamp_effect() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.stamp := 'stamped';
    RETURN NEW;
END $$;
CREATE TRIGGER effects_stamp BEFORE INSERT OR UPDATE ON effects
FOR EACH ROW EXECUTE FUNCTION stamp_effect();
";

const REFERENCED_KEYS: &str = "
CREATE TABLE p (id INT PRIMARY KEY);
CREATE TABLE t (id INT PRIMARY KEY, parent INT REFERENCES p(id) ON DELETE CASCADE);
CREATE TABLE requests (id INT PRIMARY KEY);
CREATE FUNCTION run_request() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  DELETE FROM p WHERE id = NEW.id;
  INSERT INTO t VALUES (NEW.id, NEW.id);
  RETURN NULL;
END $$;
CREATE TRIGGER run_request AFTER INSERT ON requests
FOR EACH ROW EXECUTE FUNCTION run_request();
";

const LOOPED: &str = "
CREATE TABLE candidates (id INT PRIMARY KEY);
CREATE TABLE inputs (id INT PRIMARY KEY);
CREATE FUNCTION check_candidates() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE candidate_id INT; source_id UUID;
BEGIN
  FOR candidate_id, source_id IN SELECT id, gen_random_uuid() FROM candidates LOOP
    DECLARE generated_id UUID := gen_random_uuid(); BEGIN
      IF generated_id = source_id THEN RAISE EXCEPTION 'equal'; END IF;
    END;
  END LOOP;
  RETURN NEW;
END $$;
CREATE TRIGGER check_candidates BEFORE INSERT ON inputs
FOR EACH ROW EXECUTE FUNCTION check_candidates();
";

fn manifest(source: &str, options: &Pg2SqliteOptions) -> TranslationManifest {
    Pg2Sqlite::default()
        .sql(source)
        .expect("the source parses")
        .translation_manifest(options)
        .expect("the manifest builds")
}

fn helper(name: &str, placement: Placement, kind: HelperKind) -> HelperTable {
    HelperTable { name: name.to_owned(), placement, kind }
}

fn uuid_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

fn own_tables_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("app", ["app"], []).expect("a valid deployment"))
        .with_acting_role("app")
        .with_rls_audit_table_name(crate::test_own_tables_sqlippy::AUDIT_TABLE)
        .with_strict_rls_validation()
}

/// A table keyed by two columns with a full-text index, created by `create`,
/// so the index takes a key table beside its FTS5 table.
fn searched(create: &str) -> String {
    format!(
        "{create} docs (id INT NOT NULL, locale TEXT NOT NULL, body TEXT NOT NULL,
         PRIMARY KEY (id, locale));
         CREATE INDEX docs_search ON docs USING GIN (to_tsvector('english', body));"
    )
}

/// The tables and virtual tables a replica built from `source` holds, by
/// database, which are the tables a write to it can touch.
fn replica_tables(source: &str, options: &Pg2SqliteOptions) -> BTreeSet<(String, String)> {
    let script = helpers::translate_script(source, options).expect("the source translates");
    let mut connection = helpers::applied_script(&script, None);
    pragma_table_list::table
        .filter(pragma_table_list::kind.eq_any(["table", "virtual"]))
        .filter(pragma_table_list::name.not_like("sqlite\\_%").escape('\\'))
        .select((pragma_table_list::schema, pragma_table_list::name))
        .load::<(String, String)>(&mut connection)
        .expect("SQLite lists its tables")
        .into_iter()
        .collect()
}

/// The database SQLite names `placement` by in a replica without attached
/// files.
fn database(placement: Placement) -> String {
    match placement {
        Placement::Main => "main",
        Placement::Temp => "temp",
        Placement::Attached => "attached",
    }
    .to_owned()
}

/// The tables `manifest` names, by database.
fn named_tables(manifest: &TranslationManifest) -> BTreeSet<(String, String)> {
    manifest
        .tables
        .iter()
        .flat_map(|entry| {
            core::iter::once((database(entry.physical_placement), entry.physical.clone()))
                .chain(entry.overlay.clone().map(|overlay| (database(Placement::Main), overlay)))
                .chain(entry.shared_write.clone().map(|keys| (database(Placement::Temp), keys)))
        })
        .chain(
            manifest.helpers.iter().map(|helper| (database(helper.placement), helper.name.clone())),
        )
        .collect()
}

#[test]
fn a_maintenance_trigger_lists_its_reentry_marker() {
    assert_eq!(
        manifest(STAMPED, &Pg2SqliteOptions::default()).helpers,
        [helper("effects_pg2sqlite_reentries", Placement::Main, HelperKind::ReentryMarker)]
    );
}

#[test]
fn every_helper_the_translation_adds_is_listed_with_its_kind() {
    let manifest = manifest(crate::test_own_tables_sqlippy::SOURCE, &own_tables_options());
    assert_eq!(
        manifest.helpers,
        [
            helper("rls_violations", Placement::Main, HelperKind::RowSecurityAudit),
            helper("pg2sqlite_definer_frames", Placement::Main, HelperKind::DefinerFrames),
            helper("pg2sqlite_deferred_barriers", Placement::Main, HelperKind::DeferredBarriers),
            helper("pg2sqlite_deferred_checks", Placement::Main, HelperKind::DeferredChecks),
            helper("notes_pg2sqlite_forwards", Placement::Main, HelperKind::ForwardingMarker),
            helper("notes_pg2sqlite_reentries", Placement::Main, HelperKind::ReentryMarker),
            helper("notes_pg2sqlite_records", Placement::Main, HelperKind::TriggerRecords),
            helper("notes_check_pg2sqlite_rows", Placement::Main, HelperKind::DeferredFirings),
            helper("note_bodies_pg2sqlite_fts_keys", Placement::Main, HelperKind::FullTextKeys),
            helper("note_bodies_fts", Placement::Main, HelperKind::FullTextIndex),
            helper("pg2sqlite_statement_refusals", Placement::Main, HelperKind::StatementRefusals,),
        ]
    );
}

#[test]
fn procedural_storage_and_referenced_key_records_are_helpers() {
    let kinds = |source: &str, options: &Pg2SqliteOptions| {
        manifest(source, options).helpers.into_iter().map(|helper| helper.kind).collect::<Vec<_>>()
    };
    assert!(
        kinds(REFERENCED_KEYS, &Pg2SqliteOptions::default())
            .contains(&HelperKind::ReferencedKeyRecords)
    );
    let looped = kinds(LOOPED, &uuid_options());
    assert!(looped.contains(&HelperKind::BodyValues), "{looped:?}");
    assert!(looped.contains(&HelperKind::BodyInputs), "{looped:?}");
}

#[test]
fn a_vector_index_is_a_helper() {
    let source = std::fs::read_to_string("tests/fixtures/vector_rls.sql").expect("the fixture");
    let options = Pg2SqliteOptions::default()
        .with_strict_rls_validation()
        .with_rls_audit_table_name("rls_audit");
    assert!(manifest(&source, &options).helpers.contains(&helper(
        "embeddings_embedding_vec",
        Placement::Main,
        HelperKind::VectorIndex
    )));
}

#[test]
fn a_helper_follows_its_table_through_a_rename_and_a_drop() {
    let options = Pg2SqliteOptions::default();
    assert_eq!(
        manifest(&format!("{STAMPED} ALTER TABLE effects RENAME TO moved;"), &options).helpers,
        [helper("moved_pg2sqlite_reentries", Placement::Main, HelperKind::ReentryMarker)]
    );
    assert_eq!(manifest(&format!("{STAMPED} DROP TABLE effects;"), &options).helpers, []);
}

#[test]
fn a_helper_lives_in_the_database_of_its_table() {
    let search_helpers = |placement| {
        [
            helper("docs_pg2sqlite_fts_keys", placement, HelperKind::FullTextKeys),
            helper("docs_fts", placement, HelperKind::FullTextIndex),
        ]
    };
    assert_eq!(
        manifest(&searched("CREATE TEMP TABLE"), &Pg2SqliteOptions::default()).helpers,
        search_helpers(Placement::Temp)
    );
    assert_eq!(
        manifest(
            &searched("CREATE TABLE"),
            &Pg2SqliteOptions::default().with_attached_tables("shared", ["docs"])
        )
        .helpers,
        search_helpers(Placement::Attached)
    );
}

const DERIVED: &str = "
CREATE TABLE sources (id INTEGER PRIMARY KEY);
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL, stamp TEXT);
CREATE FUNCTION derive_notes() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO notes (id, body) VALUES (NEW.id, 'derived');
  RETURN NEW;
END $$;
CREATE TRIGGER sources_derive AFTER INSERT ON sources
FOR EACH ROW EXECUTE FUNCTION derive_notes();
CREATE FUNCTION stamp_note() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.stamp := 'stamped';
  RETURN NEW;
END $$;
CREATE TRIGGER notes_stamp BEFORE INSERT OR UPDATE ON notes
FOR EACH ROW EXECUTE FUNCTION stamp_note();
";

fn derived_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_server_derived_write_function("derived")
        .with_attached_tables("shared", ["notes"])
}

#[test]
fn the_overlay_markers_live_in_main() {
    assert_eq!(
        manifest(DERIVED, &derived_options()).helpers,
        [
            helper("notes_pg2sqlite_reentries", Placement::Main, HelperKind::ReentryMarker),
            helper(
                "notes_pg2sqlite_overlay_pg2sqlite_reentries",
                Placement::Main,
                HelperKind::ReentryMarker
            ),
        ]
    );
}

#[test]
fn the_manifest_names_every_table_the_replica_holds() {
    let plain = Pg2SqliteOptions::default();
    let temporary = searched("CREATE TEMP TABLE");
    for (source, options) in [
        (STAMPED, &plain),
        (REFERENCED_KEYS, &plain),
        (LOOPED, &uuid_options()),
        (temporary.as_str(), &plain),
        (crate::test_own_tables_sqlippy::SOURCE, &own_tables_options()),
    ] {
        assert_eq!(
            named_tables(&manifest(source, options)),
            replica_tables(source, options),
            "{source}"
        );
    }
}

#[test]
fn one_translation_answers_the_report_and_the_manifest() {
    let plain = Pg2SqliteOptions::default();
    let attached = Pg2SqliteOptions::default().with_attached_tables("shared", ["docs"]);
    let unseeded = Pg2SqliteOptions::default().with_seed_rows_omitted();
    let seeded = format!("{STAMPED} INSERT INTO effects VALUES (1, 'seed', 'unstamped');");
    let derived_seeded = format!("{DERIVED} INSERT INTO sources VALUES (1);");
    let searched_attached = searched("CREATE TABLE");
    for (source, options) in [
        (STAMPED, &plain),
        (seeded.as_str(), &plain),
        (seeded.as_str(), &unseeded),
        (derived_seeded.as_str(), &derived_options()),
        (derived_seeded.as_str(), &derived_options().with_seed_rows_omitted()),
        (REFERENCED_KEYS, &plain),
        (LOOPED, &uuid_options()),
        (searched_attached.as_str(), &attached),
        (crate::test_own_tables_sqlippy::SOURCE, &own_tables_options()),
    ] {
        let translator = Pg2Sqlite::default().sql(source).expect("the source parses");
        let (report, manifest) =
            translator.translate_with_manifest(options).expect("the source translates");
        assert_eq!(
            report,
            translator.translate_with_report(options).expect("the source translates"),
            "{source}"
        );
        assert_eq!(
            manifest,
            translator.translation_manifest(options).expect("the manifest builds"),
            "{source}"
        );
    }
}
