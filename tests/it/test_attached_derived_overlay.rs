//! A table placed in the attached database that a trigger derives writes
//! into keeps those writes in an overlay in the writing connection's `main`,
//! merged over the shared rows by that connection's view alone.

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicI32, Ordering};
use std::path::{Path, PathBuf};

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    prelude::{Error, FreshFiles, Pg2Sqlite, Pg2SqliteOptions, Placement, Script},
    warnings::TranslationWarning,
};

use crate::{
    helpers::{catalogs::BothCatalogs, raw_query::execute, replay::run},
    test_runtime_role::{act_as, batch, options as options_for_roles, register},
};

diesel::define_sql_function! {
    /// Opens a derived write for `1`, closes one for `-1`, and answers the
    /// open depth.
    fn derived(step: diesel::sql_types::Integer) -> diesel::sql_types::Integer;
}

mod schema {
    diesel::table! {
        notes (id) {
            id -> Integer,
            body -> Text,
            stamp -> Nullable<Text>,
        }
    }

    diesel::table! {
        shared.notes_pg2sqlite_shared (id) {
            id -> Integer,
            body -> Text,
            stamp -> Nullable<Text>,
        }
    }

    diesel::table! {
        notes_pg2sqlite_overlay (id) {
            id -> Integer,
            body -> Text,
            stamp -> Nullable<Text>,
            pg2sqlite_tombstone -> Integer,
        }
    }

    diesel::table! {
        sources (id) {
            id -> Integer,
        }
    }

    diesel::table! {
        note_log (id) {
            id -> Integer,
            note_id -> Integer,
            event -> Text,
        }
    }

    diesel::table! {
        note_counts (source_id) {
            source_id -> Integer,
            derived_seen -> Integer,
        }
    }

    diesel::table! {
        shared.sqlite_master (name) {
            name -> Text,
            tbl_name -> Text,
        }
    }

    diesel::table! {
        documents (id) {
            id -> Integer,
            title -> Text,
            body -> Text,
        }
    }

    diesel::table! {
        shared.documents_rls_pg2sqlite_shared (id) {
            id -> Integer,
            title -> Text,
            body -> Text,
        }
    }

    diesel::table! {
        documents_rls_pg2sqlite_shared_write (id) {
            id -> Integer,
        }
    }
}

use schema::{
    documents, documents_rls_pg2sqlite_shared, documents_rls_pg2sqlite_shared_write, note_counts,
    note_log, notes, notes_pg2sqlite_overlay, notes_pg2sqlite_shared, sources, sqlite_master,
};

/// A source insert derives a note, rewrites note 1, removes note 2 and then
/// counts the derived notes it reads. Every note write is stamped by a
/// `BEFORE` trigger and logged by `AFTER` triggers.
const NOTES: &str = "
CREATE TABLE sources (id INTEGER PRIMARY KEY);
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL, stamp TEXT);
CREATE TABLE note_log (id INTEGER PRIMARY KEY, note_id INTEGER NOT NULL, event TEXT NOT NULL);
CREATE TABLE note_counts (source_id INTEGER PRIMARY KEY, derived_seen INTEGER NOT NULL);
CREATE FUNCTION derive_notes() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO notes (id, body) VALUES (NEW.id + 100, 'derived');
  UPDATE notes SET body = 'derived update' WHERE id = 1;
  DELETE FROM notes WHERE id = 2;
  INSERT INTO note_counts (source_id, derived_seen)
    SELECT NEW.id, count(*) FROM notes WHERE body LIKE 'derived%';
  RETURN NULL;
END
$$;
CREATE TRIGGER sources_derive AFTER INSERT ON sources
  FOR EACH ROW EXECUTE FUNCTION derive_notes();
CREATE FUNCTION stamp_note() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.stamp := 'stamped';
  RETURN NEW;
END
$$;
CREATE TRIGGER notes_stamp BEFORE INSERT OR UPDATE ON notes
  FOR EACH ROW EXECUTE FUNCTION stamp_note();
CREATE FUNCTION log_note_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO note_log (note_id, event) VALUES (NEW.id, 'insert');
  RETURN NULL;
END
$$;
CREATE TRIGGER notes_inserted AFTER INSERT ON notes
  FOR EACH ROW EXECUTE FUNCTION log_note_insert();
CREATE FUNCTION log_note_delete() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO note_log (note_id, event) VALUES (OLD.id, 'delete');
  RETURN NULL;
END
$$;
CREATE TRIGGER notes_deleted AFTER DELETE ON notes
  FOR EACH ROW EXECUTE FUNCTION log_note_delete();
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_server_derived_write_function("derived")
        .with_attached_tables("shared", ["notes"])
}

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Result<Script<String>, Error> {
    BothCatalogs::default().sql(pg)?.translate_to_sql(options)
}

/// Two identities' main files sharing one attached file, removed when
/// dropped.
struct Files {
    alice: PathBuf,
    bob: PathBuf,
    shared: PathBuf,
}

impl Files {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir();
        let stem = format!("pg2sqlite-overlay-{}-{name}", std::process::id());
        let files = Self {
            alice: directory.join(format!("{stem}-alice.db")),
            bob: directory.join(format!("{stem}-bob.db")),
            shared: directory.join(format!("{stem}-shared.db")),
        };
        files.remove();
        files
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.alice);
        let _ = std::fs::remove_file(&self.bob);
        let _ = std::fs::remove_file(&self.shared);
    }

    /// A connection on `main` with the shared file attached and `derived`
    /// counting its open depth.
    fn open(&self, main: &Path, script: &Script<String>) -> SqliteConnection {
        let mut connection =
            SqliteConnection::establish(main.to_str().expect("utf-8 path")).expect("open");
        script.register_functions(&mut connection).expect("helper functions");
        let depth = Arc::new(AtomicI32::new(0));
        derived_utils::register_nondeterministic_impl(&mut connection, move |step: i32| {
            depth.fetch_add(step, Ordering::Relaxed) + step
        })
        .expect("register derived");
        connection
            .batch_execute(&format!("ATTACH '{}' AS shared", self.shared.display()))
            .expect("attach");
        connection
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Alice initializes both files and bob a main file of his own, with notes 1
/// and 2 written as application writes and the logs they leave cleared.
fn two_identities(
    label: &str,
    script: &Script<String>,
) -> (Files, SqliteConnection, SqliteConnection) {
    let files = Files::new(label);
    let mut alice = files.open(&files.alice, script);
    run(&mut alice, script.initialize(FreshFiles::Both).expect("initialize both"));
    diesel::insert_into(notes::table)
        .values(&[
            (notes::id.eq(1), notes::body.eq("server")),
            (notes::id.eq(2), notes::body.eq("server two")),
        ])
        .execute(&mut alice)
        .expect("seed notes");
    diesel::delete(note_log::table).execute(&mut alice).expect("clear the log");
    let mut bob = files.open(&files.bob, script);
    run(&mut bob, script.initialize(FreshFiles::Main).expect("initialize bob's main"));
    (files, alice, bob)
}

fn visible(connection: &mut SqliteConnection) -> Vec<(i32, String, Option<String>)> {
    notes::table.order(notes::id).load(connection).expect("read notes")
}

fn shared_rows(connection: &mut SqliteConnection) -> Vec<(i32, String, Option<String>)> {
    notes_pg2sqlite_shared::table
        .order(notes_pg2sqlite_shared::id)
        .load(connection)
        .expect("read the shared rows")
}

fn note(id: i32, body: &str, stamp: Option<&str>) -> (i32, String, Option<String>) {
    (id, body.to_owned(), stamp.map(str::to_owned))
}

fn derive(connection: &mut SqliteConnection, source: i32) {
    diesel::insert_into(sources::table)
        .values(sources::id.eq(source))
        .execute(connection)
        .expect("a source insert runs the derived writes");
}

#[test]
fn derived_writes_stay_in_the_writing_identitys_overlay() {
    let script = translate(NOTES, &options()).expect("translate");
    let (_files, mut alice, mut bob) = two_identities("derived", &script);
    let seeded = [note(1, "server", Some("stamped")), note(2, "server two", Some("stamped"))];

    derive(&mut alice, 5);

    assert_eq!(
        visible(&mut alice),
        [note(1, "derived update", Some("stamped")), note(105, "derived", Some("stamped"))]
    );
    assert_eq!(visible(&mut bob), seeded);
    assert_eq!(shared_rows(&mut alice), seeded);
    let seen: Vec<(i32, i32)> = note_counts::table.load(&mut alice).expect("counts");
    assert_eq!(seen, [(5, 2)], "a later derived step reads what an earlier one wrote");
    let overlay: Vec<(i32, i32)> = notes_pg2sqlite_overlay::table
        .select((notes_pg2sqlite_overlay::id, notes_pg2sqlite_overlay::pg2sqlite_tombstone))
        .order(notes_pg2sqlite_overlay::id)
        .load(&mut alice)
        .expect("alice's overlay");
    assert_eq!(overlay, [(1, 0), (2, 1), (105, 0)]);

    derive(&mut bob, 6);
    assert_eq!(
        visible(&mut bob),
        [note(1, "derived update", Some("stamped")), note(106, "derived", Some("stamped"))]
    );
    assert_eq!(
        visible(&mut alice),
        [note(1, "derived update", Some("stamped")), note(105, "derived", Some("stamped"))]
    );
}

#[test]
fn an_oversized_trigger_runs_its_steps_on_the_overlay() {
    const LOGGERS: usize = 120;
    let loggers: String = (0..LOGGERS).fold(NOTES.to_owned(), |sql, logger| {
        sql + &format!(
            "CREATE FUNCTION log_update_{logger}() RETURNS TRIGGER LANGUAGE plpgsql AS $$
             BEGIN
               INSERT INTO note_log (note_id, event)
                 SELECT NEW.id, 'update {logger} ' || OLD.body || '>' || NEW.body
                 WHERE EXISTS (SELECT 1 FROM notes WHERE id = NEW.id AND stamp = 'stamped');
               RETURN NULL;
             END $$;
             CREATE TRIGGER notes_updated_{logger:03} AFTER UPDATE ON notes
               FOR EACH ROW EXECUTE FUNCTION log_update_{logger}();\n"
        )
    });
    let script = translate(&loggers, &options()).expect("translate");
    let second_steps = script
        .iter()
        .filter(|statement| {
            statement.starts_with("CREATE TEMPORARY TRIGGER")
                && statement.contains("_pg2sqlite_steps_2")
        })
        .count();
    assert_eq!(second_steps, 2, "the trigger and its copy run their steps, created once each");
    let (files, mut alice, _bob) = two_identities("steps", &script);
    let updates = |connection: &mut SqliteConnection| -> Vec<String> {
        note_log::table
            .filter(note_log::event.like("update %"))
            .order(note_log::id)
            .select(note_log::event)
            .load(connection)
            .expect("read the log")
    };
    let logged = |change: &str| -> Vec<String> {
        (0..LOGGERS).map(|logger| format!("update {logger} {change}")).collect()
    };

    // The derived update of a shared row enters the overlay as an insert.
    derive(&mut alice, 5);
    diesel::delete(note_log::table).execute(&mut alice).expect("clear the log");
    // The next one updates the overlay's own row.
    diesel::insert_into(notes_pg2sqlite_overlay::table)
        .values((
            notes_pg2sqlite_overlay::id.eq(900),
            notes_pg2sqlite_overlay::body.eq("mine"),
            notes_pg2sqlite_overlay::pg2sqlite_tombstone.eq(0),
        ))
        .execute(&mut alice)
        .expect("a row of alice's overlay");
    diesel::update(notes_pg2sqlite_overlay::table.find(900))
        .set(notes_pg2sqlite_overlay::body.eq("changed"))
        .execute(&mut alice)
        .expect("update the overlay's row");
    assert_eq!(updates(&mut alice), logged("mine>changed"));

    diesel::delete(note_log::table).execute(&mut alice).expect("clear the log");
    diesel::update(notes::table.find(1))
        .set(notes::body.eq("written"))
        .execute(&mut alice)
        .expect("update note 1");
    assert_eq!(updates(&mut alice).len(), LOGGERS, "every trigger runs once");

    drop(alice);
    let mut alice = files.open(&files.alice, &script);
    run(&mut alice, script.connect().expect("reconnect"));
    diesel::delete(note_log::table).execute(&mut alice).expect("clear the log");
    diesel::update(notes_pg2sqlite_overlay::table.find(900))
        .set(notes_pg2sqlite_overlay::body.eq("reopened"))
        .execute(&mut alice)
        .expect("update the overlay's row after reopening");
    assert_eq!(updates(&mut alice), logged("changed>reopened"));
}

#[test]
fn an_index_on_an_overlaid_table_indexes_the_shared_rows() {
    let pg = format!("{NOTES}CREATE INDEX notes_body ON notes (body);");
    let script = translate(&pg, &options()).expect("translate");
    let (_files, mut alice, _bob) = two_identities("index", &script);

    let indexed: Vec<String> = sqlite_master::table
        .filter(sqlite_master::name.eq("notes_body"))
        .select(sqlite_master::tbl_name)
        .load(&mut alice)
        .expect("the shared catalogue");
    assert_eq!(indexed, ["notes_pg2sqlite_shared"]);
}

#[test]
fn a_reconnected_identity_keeps_reading_its_overlay() {
    let script = translate(NOTES, &options()).expect("translate");
    let (files, mut alice, _bob) = two_identities("reconnect", &script);
    derive(&mut alice, 5);
    drop(alice);

    let mut alice = files.open(&files.alice, &script);
    run(&mut alice, script.connect().expect("connection program"));
    assert_eq!(
        visible(&mut alice),
        [note(1, "derived update", Some("stamped")), note(105, "derived", Some("stamped"))]
    );
}

const DOCUMENTS: &str = "
CREATE TABLE sources (id INTEGER PRIMARY KEY);
CREATE TABLE documents (id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE FUNCTION draft_documents() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO documents VALUES (NEW.id + 100, 'draft', 'draft');
  UPDATE documents SET title = 'draft', body = 'draft' WHERE id = 1;
  DELETE FROM documents WHERE id = 2;
  RETURN NULL;
END
$$;
CREATE TRIGGER sources_draft AFTER INSERT ON sources
  FOR EACH ROW EXECUTE FUNCTION draft_documents();
CREATE FUNCTION echo_document() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO documents VALUES (NEW.id + 1000, 'echo', 'echo');
  RETURN NULL;
END
$$;
CREATE TRIGGER documents_echo AFTER UPDATE ON documents
  FOR EACH ROW WHEN (NEW.body = 'peer') EXECUTE FUNCTION echo_document();
ALTER TABLE documents ENABLE ROW LEVEL SECURITY;
CREATE POLICY documents_read ON documents FOR SELECT USING (true);
CREATE POLICY documents_insert ON documents FOR INSERT WITH CHECK (true);
CREATE POLICY documents_update ON documents FOR UPDATE USING (title <> 'draft') WITH CHECK (true);
CREATE POLICY documents_delete ON documents FOR DELETE USING (title <> 'draft');
";

type Document = (i32, String, String);

fn document(id: i32, title: &str, body: &str) -> Document {
    (id, title.to_owned(), body.to_owned())
}

/// Alice and bob over documents 1 and 2, after alice's derived run has
/// drafted document 1, deleted document 2 and inserted document 105 in her
/// overlay.
fn drafted(label: &str) -> (Files, SqliteConnection, SqliteConnection) {
    let options = Pg2SqliteOptions::default()
        .with_server_derived_write_function("derived")
        .with_attached_tables("shared", ["documents"])
        .with_rls_audit_table_name("_rls_audit");
    let script = translate(DOCUMENTS, &options).expect("translate");
    let files = Files::new(label);
    let mut alice = files.open(&files.alice, &script);
    run(&mut alice, script.initialize(FreshFiles::Both).expect("initialize both"));
    diesel::insert_into(documents::table)
        .values(&[
            (documents::id.eq(1), documents::title.eq("seed"), documents::body.eq("seed")),
            (documents::id.eq(2), documents::title.eq("seed two"), documents::body.eq("seed two")),
        ])
        .execute(&mut alice)
        .expect("seed documents");
    let mut bob = files.open(&files.bob, &script);
    run(&mut bob, script.initialize(FreshFiles::Main).expect("initialize bob's main"));
    derive(&mut alice, 5);
    (files, alice, bob)
}

fn documents_seen(connection: &mut SqliteConnection) -> Vec<Document> {
    documents::table.order(documents::id).load(connection).expect("read documents")
}

fn shared_documents(connection: &mut SqliteConnection) -> Vec<Document> {
    documents_rls_pg2sqlite_shared::table
        .order(documents_rls_pg2sqlite_shared::id)
        .load(connection)
        .expect("read the shared documents")
}

/// Runs `write` with `key` named as the key it lands on the shared rows at.
fn land<T>(
    connection: &mut SqliteConnection,
    key: i32,
    write: impl FnOnce(&mut SqliteConnection) -> T,
) -> T {
    diesel::insert_into(documents_rls_pg2sqlite_shared_write::table)
        .values(documents_rls_pg2sqlite_shared_write::id.eq(key))
        .execute(connection)
        .expect("name the landing key");
    let written = write(connection);
    diesel::delete(documents_rls_pg2sqlite_shared_write::table)
        .execute(connection)
        .expect("clear the landing key");
    written
}

#[test]
fn a_landed_update_writes_the_shared_row_its_policy_judges() {
    let (_files, mut alice, mut bob) = drafted("landed-update");

    land(&mut alice, 1, |connection| {
        diesel::update(documents::table.filter(documents::id.eq(1)))
            .set(documents::body.eq("peer"))
            .execute(connection)
            .expect("a landed update")
    });

    let landed = [document(1, "seed", "peer"), document(2, "seed two", "seed two")];
    assert_eq!(shared_documents(&mut alice), landed);
    assert_eq!(documents_seen(&mut bob), landed);
    assert_eq!(
        documents_seen(&mut alice),
        [
            document(1, "draft", "draft"),
            document(105, "draft", "draft"),
            document(1001, "echo", "echo")
        ],
        "the derived write the landed update causes stays in the overlay"
    );
}

/// The view of an overlaid table refuses an insert its `INSERT` policies
/// refuse, a table with none of them refusing every insert.
#[test]
fn an_overlaid_table_refuses_an_insert_its_policies_refuse() {
    let options = Pg2SqliteOptions::default()
        .with_server_derived_write_function("derived")
        .with_attached_tables("shared", ["documents"])
        .with_rls_audit_table_name("_rls_audit");
    let violation = "new row violates row-level security policy";
    for (index, policy, refusal) in [
        (0, "FOR INSERT WITH CHECK (title <> 'draft')", violation),
        (1, "FOR INSERT WITH CHECK (false)", violation),
        (2, "FOR DELETE USING (true)", "permission denied: no INSERT policy on documents"),
    ] {
        let pg = format!(
            "CREATE TABLE sources (id INTEGER PRIMARY KEY);
             CREATE TABLE documents (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
               body TEXT NOT NULL);
             CREATE FUNCTION draft_documents() RETURNS TRIGGER LANGUAGE plpgsql AS $$
             BEGIN
               INSERT INTO documents VALUES (NEW.id + 100, 'derived', 'derived');
               RETURN NULL;
             END
             $$;
             CREATE TRIGGER sources_draft AFTER INSERT ON sources
               FOR EACH ROW EXECUTE FUNCTION draft_documents();
             ALTER TABLE documents ENABLE ROW LEVEL SECURITY;
             CREATE POLICY documents_read ON documents FOR SELECT USING (true);
             CREATE POLICY documents_write ON documents {policy};"
        );
        let script = translate(&pg, &options).expect("translate");
        let files = Files::new(&format!("overlaid-insert-policy-{index}"));
        let mut alice = files.open(&files.alice, &script);
        run(&mut alice, script.initialize(FreshFiles::Both).expect("initialize both"));
        let error = diesel::insert_into(documents::table)
            .values((
                documents::id.eq(1),
                documents::title.eq("draft"),
                documents::body.eq("draft"),
            ))
            .execute(&mut alice)
            .expect_err("the policies refuse the insert");
        assert_eq!(error.to_string(), refusal, "{policy}");
        assert_eq!(documents_seen(&mut alice), [], "{policy}");
    }
}

#[test]
fn the_manifest_names_the_shared_rows_and_the_overlay() {
    let manifest = BothCatalogs::default()
        .sql(NOTES)
        .expect("parse")
        .translation_manifest(&options())
        .expect("manifest")
        .tables;
    let entry = |name: &str| manifest.iter().find(|entry| entry.logical == name).expect("an entry");
    let notes = entry("notes");
    assert_eq!(
        (
            notes.logical_placement,
            notes.physical.as_str(),
            notes.physical_placement,
            notes.overlay.as_deref(),
            notes.shared_write.as_deref()
        ),
        (
            Placement::Temp,
            "notes_pg2sqlite_shared",
            Placement::Attached,
            Some("notes_pg2sqlite_overlay"),
            Some("notes_pg2sqlite_shared_write")
        )
    );
    assert_eq!(entry("sources").overlay, None);
}

fn refusal(pg: &str) -> String {
    match translate(&format!("{NOTES}{pg}"), &options()) {
        Err(Error::UnusableAttachedTables { reason }) => reason,
        other => panic!("expected an attached table refusal, got {other:?}"),
    }
}

#[test]
fn a_full_text_index_on_an_overlaid_table_is_refused() {
    let reason =
        refusal("CREATE INDEX notes_body ON notes USING GIN (to_tsvector('english', body));");
    assert!(reason.contains("`notes`") && reason.contains("full-text index"), "{reason}");
}

#[test]
fn an_upsert_into_an_overlaid_table_is_refused() {
    let reason = refusal(
        "CREATE FUNCTION upsert_note() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO notes (id, body) VALUES (NEW.id, 'again')
             ON CONFLICT (id) DO UPDATE SET body = excluded.body;
           RETURN NULL;
         END
         $$;
         CREATE TRIGGER sources_upsert AFTER INSERT ON sources
           FOR EACH ROW EXECUTE FUNCTION upsert_note();",
    );
    assert!(reason.contains("`notes`") && reason.contains("ON CONFLICT"), "{reason}");
}

#[test]
fn an_overlaid_table_without_a_primary_key_is_refused() {
    let pg = NOTES.replace("id INTEGER PRIMARY KEY, body", "id INTEGER NOT NULL, body");
    let reason = match translate(&pg, &options()) {
        Err(Error::UnusableAttachedTables { reason }) => reason,
        other => panic!("expected an attached table refusal, got {other:?}"),
    };
    assert!(reason.contains("`notes`") && reason.contains("primary key"), "{reason}");
}

#[test]
fn a_foreign_key_joining_an_overlaid_table_is_left_to_the_server() {
    let report = BothCatalogs::default()
        .sql(&format!(
            "{NOTES}CREATE TABLE note_tags (note_id INTEGER NOT NULL REFERENCES notes (id), tag TEXT);"
        ))
        .expect("parse")
        .translate_with_report(&options())
        .expect("translate");
    let left: Vec<(String, String)> = report
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { construct, table, .. } => {
                    Some((construct, table))
                }
                _ => None,
            }
        })
        .collect();
    assert_eq!(left, [("FOREIGN KEY".to_owned(), "note_tags".to_owned())]);
}

#[test]
fn a_constraint_on_a_column_a_trigger_fills_is_refused_on_an_overlaid_table() {
    let pg = NOTES.replace("stamp TEXT)", "stamp TEXT CHECK (stamp = 'stamped'))");
    let refusal = translate(&pg, &options())
        .expect_err("the overlay fires its triggers oldest first")
        .to_string();
    assert!(refusal.contains("notes_stamp_check") && refusal.contains("TEMP"), "{refusal}");
}

#[test]
fn a_policy_on_a_column_a_trigger_fills_is_refused_on_an_overlaid_table() {
    let pg = format!(
        "{NOTES}ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         CREATE POLICY notes_read ON notes FOR SELECT USING (true);
         CREATE POLICY notes_insert ON notes FOR INSERT WITH CHECK (stamp = 'stamped');"
    );
    let options = options().with_rls_audit_table_name("_rls_audit");
    let refusal = translate(&pg, &options)
        .expect_err("the overlay fires its triggers oldest first")
        .to_string();
    assert!(refusal.contains("policy on notes") && refusal.contains("TEMP"), "{refusal}");
}

/// The merged view stands under the table's name, and SQLite resolves no
/// alias of a view a write targets.
#[test]
fn an_aliased_application_write_reaches_the_overlaid_table() {
    let script = translate(NOTES, &options()).expect("translate");
    let (_files, mut alice, _bob) = two_identities("aliased", &script);
    let schema = Pg2Sqlite::default().sql(NOTES).expect("parse").build_schema().expect("schema");
    let writes = Pg2Sqlite::default()
        .sql(
            "UPDATE notes AS n SET body = n.body || '!' WHERE n.id = 1;
             DELETE FROM notes AS n WHERE n.id = 2;",
        )
        .expect("parse the writes")
        .translate_to_sql_with_schema(&schema, &options())
        .expect("translate the writes");
    run(&mut alice, writes.into_vec());
    assert_eq!(visible(&mut alice), [note(1, "server!", Some("stamped"))]);
}

/// What the insert into `sources` of a role holding `grant` on `coded` raises,
/// or `None` where it succeeds, as `derive` writes `coded` under a policy
/// answering `admits`.
fn derived_refusal(
    placement: &Pg2SqliteOptions,
    derive: &str,
    grant: &str,
    admits: bool,
) -> Option<String> {
    let attached = placement.get_attached_tables().is_some();
    let pg = format!(
        "CREATE TABLE sources (id INTEGER PRIMARY KEY);
         CREATE TABLE coded (id INTEGER PRIMARY KEY, code TEXT, slug TEXT NOT NULL);
         ALTER TABLE coded ENABLE ROW LEVEL SECURITY;
         CREATE FUNCTION fill_code() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN NEW.code := upper(NEW.slug); RETURN NEW; END $$;
         CREATE TRIGGER coded_fill BEFORE INSERT ON coded
           FOR EACH ROW EXECUTE FUNCTION fill_code();
         CREATE FUNCTION derive() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN {derive}; RETURN NULL; END $$;
         CREATE TRIGGER sources_derive AFTER INSERT ON sources
           FOR EACH ROW EXECUTE FUNCTION derive();
         CREATE POLICY coded_read ON coded FOR SELECT USING (true);
         CREATE POLICY coded_insert ON coded FOR INSERT WITH CHECK ({admits} OR slug = 'kept');
         CREATE POLICY coded_update ON coded FOR UPDATE USING ({admits}) WITH CHECK ({admits});
         CREATE POLICY coded_delete ON coded FOR DELETE USING ({admits});
         GRANT SELECT, INSERT ON sources TO alice;
         GRANT {grant} ON coded TO alice;
         GRANT SELECT, INSERT, UPDATE, DELETE ON coded TO bob;"
    );
    let script = batch(&pg).translate_to_sql(placement).expect("translate");
    let files = Files::new("derived-refusal");
    let mut connection = files.open(&files.alice, &script);
    register(&mut connection);
    if attached {
        run(&mut connection, script.initialize(FreshFiles::Both).expect("initialize both"));
    } else {
        for statement in script.iter() {
            execute(&mut connection, statement, []).expect("run the script");
        }
    }
    act_as(Some("bob"));
    execute(&mut connection, "INSERT INTO coded (id, slug) VALUES (1, 'kept')", [])
        .expect("seed a row");
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO sources VALUES (1)", [])
        .err()
        .map(|error| error.to_string())
}

/// PostgreSQL checks the privilege for a write before it reads a policy, and
/// whatever other privileges the role holds.
#[test]
fn a_trigger_write_lacking_its_privilege_is_refused_before_the_policies() {
    let placements = [
        ("main", options_for_roles()),
        ("attached", options_for_roles().with_attached_tables("shared", ["coded"])),
        (
            "overlaid",
            options_for_roles()
                .with_attached_tables("shared", ["coded"])
                .with_server_derived_write_function("derived"),
        ),
    ];
    let read_only = "permission denied: coded is read-only for this role";
    let denied = "permission denied for table coded";
    for (placement, options) in &placements {
        for (derive, others, needed) in [
            (
                "INSERT INTO coded (id, slug) VALUES (NEW.id + 100, 'derived')",
                "SELECT, UPDATE, DELETE",
                "SELECT, INSERT",
            ),
            (
                "UPDATE coded SET slug = 'derived' WHERE id = 1",
                "SELECT, INSERT, DELETE",
                "SELECT, UPDATE",
            ),
            ("DELETE FROM coded WHERE id = 1", "SELECT, INSERT, UPDATE", "SELECT, DELETE"),
        ] {
            for (grant, admits, refusal) in
                [("SELECT", false, read_only), (others, false, denied), (others, true, denied)]
            {
                assert_eq!(
                    derived_refusal(options, derive, grant, admits).as_deref(),
                    Some(refusal),
                    "{placement}, {derive}, holding {grant}, policies answering {admits}"
                );
            }
            assert_eq!(
                derived_refusal(options, derive, needed, true),
                None,
                "{placement}, {derive}, holding {needed}"
            );
        }
    }
}
