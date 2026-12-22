//! `COPY ... FROM STDIN` becomes the `INSERT` of its inline rows, and every
//! other `COPY` is refused rather than discarded.
//!
//! The emitted statements run as text because that text is the artifact under
//! test, and everything read back goes through the typed diesel DSL.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Error, Pg2Sqlite, Pg2SqliteOptions};

use crate::{helpers, helpers::catalogs::BothCatalogs};

diesel::define_sql_function! {
    /// Reports whether generated write guards are exempt, true for a restore.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

mod schema {
    diesel::table! {
        t (rowid) {
            rowid -> BigInt,
            a -> Nullable<Integer>,
            b -> Nullable<Text>,
        }
    }

    diesel::table! {
        g (id) {
            id -> Integer,
            flag -> Bool,
            twice -> Integer,
        }
    }

    diesel::table! {
        notes_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }
}

const BASE: &str = "CREATE TABLE t (a INTEGER, b TEXT);";

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    BothCatalogs::default()
        .sql(pg)
        .expect("the fixture must parse")
        .translate_to_sql(options)
        .map(pg2sqlite::script::Script::into_vec)
}

fn translate_parserdb(pg: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("the fixture must parse")
        .translate_to_sql(options)
        .map(pg2sqlite::script::Script::into_vec)
}

fn rows(connection: &mut SqliteConnection) -> Vec<(Option<i32>, Option<String>)> {
    schema::t::table
        .select((schema::t::a, schema::t::b))
        .order(schema::t::rowid)
        .load(connection)
        .expect("read t")
}

fn refused(pg: &str) {
    let translated = translate(pg, &Pg2SqliteOptions::default());
    assert!(matches!(translated, Err(Error::TranslationRefusal(_))), "{translated:?}");
}

fn refused_parserdb(pg: &str) {
    let translated = translate_parserdb(pg, &Pg2SqliteOptions::default());
    assert!(matches!(translated, Err(Error::TranslationRefusal(_))), "{translated:?}");
}

#[test]
fn text_escapes_decode_and_the_null_string_matches_before_them() {
    let mut connection = helpers::apply_default_parserdb(&format!(
        "{BASE} COPY t (a, b) FROM stdin;\n\
         1\ttab\\there\n\
         2\t\\101\\x42\\\\\\N\n\
         3\tsplit\\\tfield\n\
         4\t\\\\N\n\
         \\."
    ))
    .expect("apply");
    assert_eq!(
        rows(&mut connection),
        [
            (Some(1), Some("tab\there".to_owned())),
            (Some(2), Some("AB\\N".to_owned())),
            (Some(3), Some("split\tfield".to_owned())),
            (Some(4), Some("\\N".to_owned())),
        ]
    );
}

#[test]
fn a_custom_delimiter_and_null_string_apply() {
    let mut connection = helpers::apply_default_parserdb(&format!(
        "{BASE} COPY t (a, b) FROM stdin WITH (DELIMITER '|', NULL 'nil');\n1|nil\n2|x\n\\.\n"
    ))
    .expect("apply");
    assert_eq!(rows(&mut connection), [(Some(1), None), (Some(2), Some("x".to_owned()))]);
}

#[test]
fn csv_quotes_carry_delimiters_newlines_and_doubled_quotes() {
    let mut connection = helpers::apply_default_parserdb(&format!(
        "{BASE} COPY t (a, b) FROM stdin WITH (FORMAT csv, HEADER);\n\
         a,b\n\
         1,\"one, two\"\n\
         2,\"line\nbreak\"\n\
         3,\"say \"\"hi\"\"\"\n\
         4,\n\
         5,\"\"\n\
         \\.\n"
    ))
    .expect("apply");
    assert_eq!(
        rows(&mut connection),
        [
            (Some(1), Some("one, two".to_owned())),
            (Some(2), Some("line\nbreak".to_owned())),
            (Some(3), Some("say \"hi\"".to_owned())),
            (Some(4), None),
            (Some(5), Some(String::new())),
        ]
    );
}

#[test]
fn force_null_and_force_not_null_flip_the_null_match() {
    let mut connection = helpers::apply_default_parserdb(&format!(
        "{BASE} COPY t (a, b) FROM stdin WITH (FORMAT csv, FORCE_NOT_NULL (b));\n1,\n\\.\n\
         COPY t (a, b) FROM stdin WITH (FORMAT csv, FORCE_NULL (b));\n2,\"\"\n\\.\n"
    ))
    .expect("apply");
    assert_eq!(rows(&mut connection), [(Some(1), Some(String::new())), (Some(2), None)]);
}

#[test]
fn a_copy_without_columns_fills_every_column_but_the_generated_ones() {
    let mut connection = helpers::apply_default_parserdb(
        "CREATE TABLE g (id INT PRIMARY KEY, flag BOOLEAN NOT NULL, \
         twice INT GENERATED ALWAYS AS (id * 2) STORED);\n\
         COPY g FROM stdin;\n3\tt\n4\tf\n\\.\n",
    )
    .expect("apply");
    let loaded: Vec<(i32, bool, i32)> = schema::g::table
        .select((schema::g::id, schema::g::flag, schema::g::twice))
        .order(schema::g::id)
        .load(&mut connection)
        .expect("read g");
    assert_eq!(loaded, [(3, true, 6), (4, false, 8)]);
}

#[test]
fn a_secured_table_receives_its_rows_in_the_backing_table() {
    let pg = "CREATE TABLE notes (id INT PRIMARY KEY, owner TEXT NOT NULL);
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         CREATE POLICY notes_read ON notes FOR SELECT USING (false);
         COPY notes (id, owner) FROM stdin;\n1\talice\n\\.\n";
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    write_is_exempt_utils::register_impl(&mut connection, || true)
        .expect("register the RLS exemption");
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("_rls_audit")
        .with_rls_exemption_function("write_is_exempt");
    for statement in translate_parserdb(pg, &options).expect("translate") {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let stored: Vec<(i32, String)> = schema::notes_rls::table
        .select((schema::notes_rls::id, schema::notes_rls::owner))
        .load(&mut connection)
        .expect("read the backing table");
    assert_eq!(stored, [(1, "alice".to_owned())]);
}

#[test]
fn a_row_with_the_wrong_field_count_is_refused() {
    refused_parserdb(&format!("{BASE} COPY t (a, b) FROM stdin;\n1\tx\textra\n\\.\n"));
    refused_parserdb(&format!("{BASE} COPY t (a, b) FROM stdin;\n1\n\\.\n"));
}

#[test]
fn options_postgresql_refuses_or_the_translator_cannot_decode_are_refused() {
    for options in [
        "(FORMAT binary)",
        "(FORMAT json)",
        "(FREEZE)",
        "(ENCODING 'LATIN1')",
        "(FORCE_QUOTE (a))",
        "(QUOTE '''')",
        "(ESCAPE '|')",
        "(FORCE_NOT_NULL (b))",
        "(FORMAT csv, DELIMITER '\"')",
        "(FORMAT csv, FORCE_NULL (missing))",
        "(FORMAT csv, NULL 'a\"b')",
        "(DELIMITER ',', DELIMITER ';')",
        "(DELIMITER 'a')",
        "(DELIMITER '\\')",
        "(DELIMITER '|', NULL 'a|b')",
    ] {
        refused_parserdb(&format!("{BASE} COPY t (a, b) FROM stdin WITH {options};\n\\.\n"));
    }
    for legacy in ["BINARY", "CSV FORCE QUOTE a"] {
        refused_parserdb(&format!("{BASE} COPY t (a, b) FROM stdin {legacy};\n\\.\n"));
    }
}

/// A file source cannot be read by the translator and SQLite has no equivalent
/// statement.
#[test]
fn copy_from_a_file_is_rejected() {
    refused_parserdb(&format!("{BASE} COPY t (a, b) FROM '/tmp/rows.csv';"));
}

/// `COPY ... TO` exports rows. Dropping it silently produces no export at all.
#[test]
fn copy_to_stdout_is_rejected() {
    refused(&format!("{BASE} COPY t TO stdout;"));
}
