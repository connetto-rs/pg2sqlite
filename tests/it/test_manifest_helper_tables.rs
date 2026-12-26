//! The translation manifest names every table the replica holds: each source
//! table through its entry, and each table the translation adds for itself
//! as a helper, so an embedder reporting changed tables, recording a
//! changeset or exporting rows leaves them out by name.

use pg2sqlite::{
    prelude::{HelperKind, HelperTable, Pg2SqliteOptions, Placement, TranslationManifest},
    traits::UuidRepresentation,
};
use sql_traits::structs::Deployment;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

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
    BothCatalogs::default()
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
        .acting_as("app")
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
            helper("notes_pg2sqlite_reentries", Placement::Main, HelperKind::ReentryMarker),
            helper("notes_pg2sqlite_forwards", Placement::Main, HelperKind::ForwardingMarker),
            helper("notes_pg2sqlite_records", Placement::Main, HelperKind::TriggerRecords),
            helper("notes_check_pg2sqlite_rows", Placement::Main, HelperKind::DeferredFirings),
            helper(
                "note_bodies_search_pg2sqlite_fts_keys",
                Placement::Main,
                HelperKind::FullTextKeys
            ),
            helper("note_bodies_search_fts", Placement::Main, HelperKind::FullTextIndex),
            helper("pg2sqlite_statement_refusals", Placement::Main, HelperKind::StatementRefusals,),
        ]
    );
}

#[test]
fn helper_placement_follows_its_table_except_for_overlay_markers() {
    let search_helpers = |placement| {
        vec![
            helper("docs_search_pg2sqlite_fts_keys", placement, HelperKind::FullTextKeys),
            helper("docs_search_fts", placement, HelperKind::FullTextIndex),
        ]
    };
    for (name, source, options, expected) in [
        (
            "temporary",
            searched("CREATE TEMP TABLE"),
            Pg2SqliteOptions::default(),
            search_helpers(Placement::Temp),
        ),
        (
            "attached",
            searched("CREATE TABLE"),
            Pg2SqliteOptions::default().with_attached_tables("shared", ["docs"]),
            search_helpers(Placement::Attached),
        ),
        (
            "overlay",
            DERIVED.to_owned(),
            derived_options(),
            vec![
                helper("notes_pg2sqlite_reentries", Placement::Main, HelperKind::ReentryMarker),
                helper(
                    "notes_pg2sqlite_overlay_pg2sqlite_reentries",
                    Placement::Main,
                    HelperKind::ReentryMarker,
                ),
            ],
        ),
    ] {
        assert_eq!(manifest(&source, &options).helpers, expected, "{name}");
    }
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
        let translator = BothCatalogs::default().sql(source).expect("the source parses");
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
