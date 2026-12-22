//! A replica receiving its rows from the server runs none of the source's
//! top-level writes under `with_seed_rows_omitted`, while the statements of
//! trigger bodies and the rows of `TEMP` relations stay.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions, TranslationReport},
    warnings::TranslationWarning,
};

use crate::{helpers, helpers::catalogs::BothCatalogs};

diesel::table! {
    /// The seeded table.
    kinds (id) {
        /// The kind.
        id -> Integer,
        /// Its name.
        name -> Nullable<Text>,
    }
}

diesel::table! {
    /// The table a trigger writes.
    audit (id) {
        /// The audited note.
        id -> Integer,
    }
}

diesel::table! {
    /// The `TEMP` table written through a `TEMP` view.
    scratch (id) {
        /// The row.
        id -> Integer,
    }
}

fn omitted() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_seed_rows_omitted()
}

fn report(pg: &str) -> TranslationReport {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(&omitted())
        .unwrap_or_else(|error| panic!("{error}"))
}

/// Each write the report names as left to the server, as its keyword and
/// table.
fn writes_left_to_server(report: &TranslationReport) -> Vec<(&str, &str)> {
    report
        .warnings
        .iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { construct, table, .. }
                    if construct != "FOREIGN KEY" && construct != "TRIGGER" =>
                {
                    Some((construct.as_str(), table.as_str()))
                }
                _ => None,
            }
        })
        .collect()
}

#[test]
fn every_top_level_write_leaves_and_names_its_table() {
    let pg = "CREATE TABLE kinds (id INT PRIMARY KEY, name TEXT);
         INSERT INTO kinds VALUES (1, 'everyone'), (2, NULL);
         UPDATE kinds SET name = 'signed_in' WHERE name IS NULL;
         DELETE FROM kinds WHERE id = 1;
         WITH fresh AS (SELECT 3 AS id) INSERT INTO kinds SELECT id, 'other' FROM fresh;
         TRUNCATE kinds;
         COPY kinds (id, name) FROM stdin;\n4\tcopied\n\\.\n
         MERGE INTO kinds USING (SELECT 5 AS id) AS source ON kinds.id = source.id
           WHEN NOT MATCHED THEN INSERT VALUES (source.id, 'merged');";

    assert_eq!(
        writes_left_to_server(
            &Pg2Sqlite::default()
                .sql(pg)
                .expect("parse")
                .translate_with_report(&omitted())
                .expect("translate"),
        ),
        [
            ("INSERT", "kinds"),
            ("UPDATE", "kinds"),
            ("DELETE", "kinds"),
            ("INSERT", "kinds"),
            ("TRUNCATE", "kinds"),
            ("COPY", "kinds"),
            ("MERGE", "kinds"),
        ]
    );
    let mut connection = helpers::apply_with_options_parserdb(pg, &omitted()).expect("apply");
    let held: i64 = kinds::table.count().get_result(&mut connection).expect("kinds");
    assert_eq!(held, 0);
    diesel::insert_into(kinds::table)
        .values((kinds::id.eq(1), kinds::name.eq("everyone")))
        .execute(&mut connection)
        .expect("the server's row arrives without a clash");
}

#[test]
fn trigger_bodies_and_temp_relations_keep_their_writes() {
    let pg = "CREATE TABLE notes (id INT PRIMARY KEY);
         CREATE TABLE audit (id INT PRIMARY KEY);
         CREATE FUNCTION audit_note() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO audit VALUES (NEW.id);
           RETURN NULL;
         END
         $$;
         CREATE TRIGGER notes_audit AFTER INSERT ON notes
           FOR EACH ROW EXECUTE FUNCTION audit_note();
         INSERT INTO notes VALUES (1);
         CREATE TEMP TABLE scratch (id INT PRIMARY KEY);
         CREATE TEMP VIEW chosen AS SELECT scratch.id FROM scratch;
         CREATE FUNCTION put_row() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO scratch VALUES (NEW.id);
           RETURN NEW;
         END
         $$;
         CREATE TRIGGER put_row INSTEAD OF INSERT ON chosen
           FOR EACH ROW EXECUTE FUNCTION put_row();
         INSERT INTO scratch VALUES (7);
         INSERT INTO chosen VALUES (8);";

    assert_eq!(writes_left_to_server(&report(pg)), [("INSERT", "notes")]);
    let mut connection = helpers::apply_with_options(pg, &omitted()).expect("apply");
    let held: Vec<i32> = scratch::table
        .select(scratch::id)
        .order(scratch::id)
        .load(&mut connection)
        .expect("scratch");
    assert_eq!(held, [7, 8]);
    let audited: Vec<i32> = audit::table.select(audit::id).load(&mut connection).expect("audit");
    assert!(audited.is_empty(), "{audited:?}");
    connection.batch_execute("INSERT INTO notes VALUES (2)").expect("the replica's own write");
    let audited: Vec<i32> = audit::table.select(audit::id).load(&mut connection).expect("audit");
    assert_eq!(audited, [2]);
}
