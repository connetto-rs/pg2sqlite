//! A replica holding a partial copy of the server's rows leaves every foreign
//! key to the server under `with_foreign_keys_omitted`, while the translation
//! still reads the keys the schema declares.

use diesel::prelude::*;
use pg2sqlite::{
    prelude::{Pg2SqliteOptions, TranslationReport},
    warnings::TranslationWarning,
};

use crate::{helpers, helpers::catalogs::BothCatalogs};

diesel::table! {
    /// The referenced table.
    folders (id) {
        /// The folder.
        id -> Integer,
    }
}

diesel::table! {
    /// The referencing table.
    files (id) {
        /// The file.
        id -> Integer,
        /// The folder it sits in, removed with it by the server.
        folder -> Integer,
        /// The folder it was made in, checked at commit by the server.
        origin -> Nullable<Integer>,
    }
}

const FOLDERS: &str = "
CREATE TABLE folders (id INT PRIMARY KEY);
CREATE TABLE files (
  id INT PRIMARY KEY,
  folder INT NOT NULL REFERENCES folders (id) ON DELETE CASCADE,
  origin INT,
  CONSTRAINT files_origin FOREIGN KEY (origin) REFERENCES folders (id) MATCH FULL
    DEFERRABLE INITIALLY DEFERRED
);
INSERT INTO folders VALUES (1);
INSERT INTO files VALUES (1, 1, 1);
";

fn omitted() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_foreign_keys_omitted()
}

fn report(pg: &str, options: &Pg2SqliteOptions) -> TranslationReport {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(options)
        .unwrap_or_else(|error| panic!("{error}"))
}

/// Each foreign key the report names as left to the server, as its table and
/// name.
fn keys_left_to_server(report: &TranslationReport) -> Vec<(String, String)> {
    report
        .warnings
        .iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { construct, name, table, .. }
                    if construct == "FOREIGN KEY" =>
                {
                    Some((table.clone(), name.clone()))
                }
                _ => None,
            }
        })
        .collect()
}

fn owned(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries.iter().map(|(table, name)| ((*table).to_owned(), (*name).to_owned())).collect()
}

#[test]
fn the_replica_takes_an_orphan_and_keeps_the_children_of_a_deleted_parent() {
    let mut connection = helpers::apply_with_options(FOLDERS, &omitted()).expect("apply");

    diesel::insert_into(files::table)
        .values((files::id.eq(2), files::folder.eq(9), files::origin.eq(Some(9))))
        .execute(&mut connection)
        .expect("the orphan is taken");
    diesel::insert_into(files::table)
        .values((files::id.eq(3), files::folder.eq(1), files::origin.eq(None::<i32>)))
        .execute(&mut connection)
        .expect("the key MATCH FULL refuses is taken");
    diesel::delete(folders::table.find(1)).execute(&mut connection).expect("the parent deletes");

    let kept: Vec<i32> =
        files::table.select(files::id).order(files::id).load(&mut connection).expect("files");
    assert_eq!(kept, [1, 2, 3]);
    assert_eq!(
        keys_left_to_server(&report(FOLDERS, &omitted())),
        owned(&[("files", "(folder) REFERENCES folders"), ("files", "files_origin")])
    );
}

#[test]
fn readers_of_rows_a_cascade_removes_are_named_and_a_kept_trigger_writes_none() {
    let pg = "
CREATE TABLE memberships (organization_id INT NOT NULL, user_id INT NOT NULL,
  PRIMARY KEY (organization_id, user_id));
CREATE TABLE team_members (team_id INT NOT NULL, organization_id INT NOT NULL,
  user_id INT NOT NULL, PRIMARY KEY (team_id, user_id),
  FOREIGN KEY (organization_id, user_id) REFERENCES memberships (organization_id, user_id)
    ON DELETE CASCADE);
CREATE TABLE audit_events (id INT PRIMARY KEY, table_name TEXT NOT NULL);
CREATE FUNCTION record_audit_event() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO audit_events (id, table_name) VALUES (NEW.user_id, TG_TABLE_NAME);
  RETURN NULL;
END
$$;
CREATE TRIGGER memberships_audit AFTER INSERT ON memberships
  FOR EACH ROW EXECUTE FUNCTION record_audit_event();
";

    let stale: Vec<(String, String, String)> =
        report(pg, &omitted())
            .warnings
            .into_iter()
            .filter_map(|warning| {
                match warning {
                    TranslationWarning::ReadsLeftToServer { constructs, writer_name, .. } => {
                        Some(constructs.into_iter().map(move |reader| {
                            (reader.construct, reader.name, writer_name.clone())
                        }))
                    }
                    _ => None,
                }
            })
            .flatten()
            .collect();

    assert_eq!(
        stale,
        [(
            "PRIMARY KEY".to_owned(),
            "team_members_pkey".to_owned(),
            "team_members_organization_id_user_id_fkey".to_owned(),
        )]
    );
}
