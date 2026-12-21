//! Initialization order and fresh-file selection across attached databases.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::*;

use crate::helpers::{catalogs::BothCatalogs, replay::run};

mod schema {
    diesel::table! {
        shared.papers (id) {
            id -> Integer,
            body -> Text,
        }
    }
    diesel::table! {
        shared.papers_fts (rowid) {
            rowid -> BigInt,
            body -> Text,
        }
    }
    diesel::table! {
        notes (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        main.sqlite_schema (name) {
            name -> Text,
        }
    }
    diesel::table! {
        shared.sqlite_master (name) {
            name -> Text,
        }
    }
    diesel::infix_operator!(Matches, " MATCH ", backend: diesel::sqlite::Sqlite);
}

fn translated(sql: &str) -> Script<String> {
    BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default().with_attached_tables("shared", ["papers"]))
        .expect("translate")
}

fn translated_parserdb(sql: &str) -> Script<String> {
    Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default().with_attached_tables("shared", ["papers"]))
        .expect("translate")
}

/// A connection to the `main_file` file with the existing shared file attached.
fn connection(files: &tempfile::TempDir, main_file: &str) -> SqliteConnection {
    let mut connection =
        SqliteConnection::establish(files.path().join(main_file).to_str().expect("path"))
            .expect("open main");
    // `ATTACH` is SQLite DDL the diesel DSL cannot express.
    diesel::sql_query("ATTACH DATABASE ? AS shared")
        .bind::<diesel::sql_types::Text, _>(files.path().join("shared.db").to_str().expect("path"))
        .execute(&mut connection)
        .expect("attach shared");
    connection
}

/// A connection to a new main file with the existing shared file attached.
fn second_connection(files: &tempfile::TempDir) -> SqliteConnection {
    connection(files, "second-main.db")
}

/// Opens a fresh store and runs `script`'s `mode` initializer on it.
fn initialized(
    files: &tempfile::TempDir,
    script: &Script<String>,
    mode: FreshFiles,
) -> SqliteConnection {
    let mut connection = connection(files, "main.db");
    run(&mut connection, script.initialize(mode).expect("initialize"));
    connection
}

#[test]
fn a_statement_emitting_nothing_leaves_the_script_unchanged() {
    let translate = |sql: &str| {
        Pg2Sqlite::default()
            .sql(sql)
            .expect("parse")
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect("translate")
    };
    assert_eq!(
        translate("CREATE ROLE reader; CREATE TABLE notes (id INT PRIMARY KEY);"),
        translate("CREATE TABLE notes (id INT PRIMARY KEY);"),
    );
}

#[test]
fn a_failed_source_transaction_rolls_back_both_file_initializers() {
    let sql = "BEGIN;
        CREATE TABLE notes(id INT PRIMARY KEY);
        CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
        INSERT INTO notes VALUES(1);
        INSERT INTO papers VALUES(1, 'first');
        INSERT INTO papers VALUES(1, 'duplicate');
        COMMIT;";
    let script = translated_parserdb(sql);
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = connection(&files, "main.db");
    let failure = script
        .initialize(FreshFiles::Both)
        .expect("initialization mode")
        .find_map(|statement| connection.batch_execute(statement).err())
        .expect("duplicate key fails");
    assert!(matches!(
        failure,
        diesel::result::Error::DatabaseError(diesel::result::DatabaseErrorKind::UniqueViolation, _)
    ));
    connection.batch_execute("ROLLBACK").expect("the source transaction remains active");
    let main_tables = schema::sqlite_schema::table
        .filter(schema::sqlite_schema::name.eq("notes"))
        .count()
        .get_result::<i64>(&mut connection)
        .expect("main catalogue");
    let attached_tables = schema::sqlite_master::table
        .filter(schema::sqlite_master::name.eq("papers"))
        .count()
        .get_result::<i64>(&mut connection)
        .expect("attached catalogue");
    assert_eq!((main_tables, attached_tables), (0, 0));
}

#[test]
fn attached_seed_writes_run_with_their_full_text_maintenance_triggers() {
    use diesel::expression::IntoSql;

    let script = translated(
        "CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE INDEX papers_fts ON papers USING GIN(to_tsvector('english', body));
         INSERT INTO papers VALUES(1, 'needle');",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = initialized(&files, &script, FreshFiles::Both);
    let matches = schema::papers_fts::table
        .filter(schema::Matches::new(
            schema::papers_fts::body,
            "needle".into_sql::<diesel::sql_types::Text>(),
        ))
        .select(schema::papers_fts::rowid)
        .load::<i64>(&mut connection)
        .expect("full-text search");
    assert_eq!(matches, [1]);
}

#[test]
fn a_seed_write_fires_a_temporary_trigger_that_writes_the_attached_file() {
    let script = translated(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE FUNCTION copy_note() RETURNS trigger AS $$
         BEGIN INSERT INTO papers VALUES(NEW.id, 'copied'); RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER note_copy AFTER INSERT ON notes FOR EACH ROW
             EXECUTE FUNCTION copy_note();
         INSERT INTO notes VALUES(1);",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = initialized(&files, &script, FreshFiles::Both);
    let rows = schema::papers::table
        .select((schema::papers::id, schema::papers::body))
        .load::<(i32, String)>(&mut connection)
        .expect("trigger output");
    assert_eq!(rows, [(1, "copied".to_owned())]);
}

#[test]
fn an_existing_shared_file_is_not_initialized_for_a_second_main_file() {
    let script = translated(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         INSERT INTO notes VALUES(7);
         INSERT INTO papers VALUES(1, 'shared');",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        initialized(&files, &script, FreshFiles::Both);
    }
    let mut second = second_connection(&files);
    run(&mut second, script.initialize(FreshFiles::Main).expect("main-only initialization"));
    let notes =
        schema::notes::table.select(schema::notes::id).load::<i32>(&mut second).expect("notes");
    let papers =
        schema::papers::table.select(schema::papers::id).load::<i32>(&mut second).expect("papers");
    assert_eq!((notes, papers), (vec![7], vec![1]));
}

#[test]
fn a_second_main_file_maintains_full_text_search_in_an_existing_shared_file() {
    use diesel::expression::IntoSql;

    let script = translated(
        "CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE INDEX papers_fts ON papers USING GIN(to_tsvector('english', body));",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        initialized(&files, &script, FreshFiles::Both);
    }
    let mut second = second_connection(&files);
    run(&mut second, script.initialize(FreshFiles::Main).expect("main-only initialization"));
    diesel::insert_into(schema::papers::table)
        .values((schema::papers::id.eq(1), schema::papers::body.eq("needle")))
        .execute(&mut second)
        .expect("write the shared table");
    let matches = schema::papers_fts::table
        .filter(schema::Matches::new(
            schema::papers_fts::body,
            "needle".into_sql::<diesel::sql_types::Text>(),
        ))
        .select(schema::papers_fts::rowid)
        .load::<i64>(&mut second)
        .expect("full-text search");
    assert_eq!(matches, [1]);
}

#[test]
fn a_second_main_file_fires_a_trigger_on_an_existing_shared_table() {
    let script = translated(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE FUNCTION note_paper() RETURNS trigger AS $$
         BEGIN INSERT INTO notes VALUES(NEW.id); RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER paper_note AFTER INSERT ON papers FOR EACH ROW
             EXECUTE FUNCTION note_paper();",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        initialized(&files, &script, FreshFiles::Both);
    }
    let mut second = second_connection(&files);
    run(&mut second, script.initialize(FreshFiles::Main).expect("main-only initialization"));
    diesel::insert_into(schema::papers::table)
        .values((schema::papers::id.eq(3), schema::papers::body.eq("noted")))
        .execute(&mut second)
        .expect("write the shared table");
    let notes =
        schema::notes::table.select(schema::notes::id).load::<i32>(&mut second).expect("notes");
    assert_eq!(notes, [3]);
}

#[test]
fn a_second_main_file_initializes_a_script_that_creates_a_role() {
    let script = translated(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE ROLE reader;
         GRANT SELECT ON papers TO reader;
         INSERT INTO notes VALUES(7);
         INSERT INTO papers VALUES(1, 'shared');",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        initialized(&files, &script, FreshFiles::Both);
    }
    let mut second = second_connection(&files);
    run(&mut second, script.initialize(FreshFiles::Main).expect("main-only initialization"));
    let notes =
        schema::notes::table.select(schema::notes::id).load::<i32>(&mut second).expect("notes");
    let papers =
        schema::papers::table.select(schema::papers::id).load::<i32>(&mut second).expect("papers");
    assert_eq!((notes, papers), (vec![7], vec![1]));
}

/// A dropped attached index permits duplicate values when initializing a fresh
/// main file.
#[test]
fn a_dropped_attached_index_stays_absent_when_main_is_recreated() {
    let script = translated(
        "CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE UNIQUE INDEX unique_body ON papers(body);
         DROP INDEX unique_body;
         INSERT INTO papers VALUES(1, 'same'), (2, 'same');",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        let mut first = initialized(&files, &script, FreshFiles::Both);
        assert_eq!(
            schema::papers::table.count().get_result::<i64>(&mut first).expect("initial rows"),
            2
        );
    }
    let mut second = second_connection(&files);
    run(&mut second, script.initialize(FreshFiles::Main).expect("main-only initialization"));
    diesel::insert_into(schema::papers::table)
        .values((schema::papers::id.eq(3), schema::papers::body.eq("same")))
        .execute(&mut second)
        .expect("duplicate body remains admissible");
    assert_eq!(
        schema::papers::table
            .order(schema::papers::id)
            .select(schema::papers::id)
            .load::<i32>(&mut second)
            .expect("shared rows"),
        [1, 2, 3]
    );
}

#[test]
fn added_column_foreign_keys_cannot_cross_the_attached_boundary() {
    let sql = "CREATE TABLE parents(id INT PRIMARY KEY);
        CREATE TABLE children(id INT PRIMARY KEY);
        ALTER TABLE children ADD COLUMN parent INT REFERENCES parents(id);";
    for listed in [vec!["parents"], vec!["children"]] {
        let options = Pg2SqliteOptions::default().with_attached_tables("shared", listed);
        let error = Pg2Sqlite::default()
            .sql(sql)
            .expect("parse")
            .translate(&options)
            .expect_err("cross-database key refused");
        assert!(matches!(error, Error::UnusableAttachedTables { .. }), "{error}");
    }
    let options =
        Pg2SqliteOptions::default().with_attached_tables("shared", ["parents", "children"]);
    Pg2Sqlite::default().sql(sql).expect("parse").translate(&options).expect("same database");
}

#[test]
fn an_existing_main_file_can_initialize_a_fresh_attached_store() {
    let script = translated(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         INSERT INTO notes VALUES(7);
         INSERT INTO papers VALUES(1, 'shared');",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        initialized(&files, &script, FreshFiles::Both);
    }
    std::fs::remove_file(files.path().join("shared.db")).expect("remove the closed store");
    let mut existing = initialized(&files, &script, FreshFiles::Attached);
    let notes = schema::notes::table
        .select(schema::notes::id)
        .load::<i32>(&mut existing)
        .expect("existing main rows");
    let papers = schema::papers::table
        .select(schema::papers::id)
        .load::<i32>(&mut existing)
        .expect("new attached rows");
    assert_eq!((notes, papers), (vec![7], vec![1]));
}

#[test]
fn a_fresh_attached_store_next_to_an_existing_main_file_keeps_full_text_search() {
    use diesel::expression::IntoSql;

    let script = translated(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         CREATE INDEX papers_fts ON papers USING GIN(to_tsvector('english', body));
         INSERT INTO notes VALUES(7);
         INSERT INTO papers VALUES(1, 'needle');",
    );
    let files = tempfile::TempDir::new().expect("files");
    {
        initialized(&files, &script, FreshFiles::Both);
    }
    std::fs::remove_file(files.path().join("shared.db")).expect("remove the closed store");
    let mut existing = initialized(&files, &script, FreshFiles::Attached);
    let matches = schema::papers_fts::table
        .filter(schema::Matches::new(
            schema::papers_fts::body,
            "needle".into_sql::<diesel::sql_types::Text>(),
        ))
        .select(schema::papers_fts::rowid)
        .load::<i64>(&mut existing)
        .expect("full-text search");
    assert_eq!(matches, [1]);
}

#[test]
fn savepoints_keep_their_selected_writes_inside_the_source_transaction() {
    let script = translated(
        "BEGIN;
         CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         SAVEPOINT seed;
         INSERT INTO notes VALUES(1);
         INSERT INTO papers VALUES(1, 'discarded');
         ROLLBACK TO SAVEPOINT seed;
         INSERT INTO notes VALUES(2);
         INSERT INTO papers VALUES(2, 'retained');
         RELEASE SAVEPOINT seed;
         COMMIT;",
    );
    let files = tempfile::TempDir::new().expect("files");
    let mut connection = initialized(&files, &script, FreshFiles::Both);
    let notes = schema::notes::table
        .select(schema::notes::id)
        .load::<i32>(&mut connection)
        .expect("main rows");
    let papers = schema::papers::table
        .select(schema::papers::id)
        .load::<i32>(&mut connection)
        .expect("attached rows");
    assert_eq!((notes, papers), (vec![2], vec![2]));
}
