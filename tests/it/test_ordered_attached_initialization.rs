//! Initialization order and fresh-file selection across attached databases.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::*;

use crate::helpers::replay::run;

mod schema {
    diesel::table! {
        shared.papers (id) {
            id -> Integer,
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
}

fn translated(sql: &str) -> Script<String> {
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
    let script = translated(sql);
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
fn initializing_a_fresh_database_preserves_the_existing_database() {
    for (name, fresh, expected) in [
        ("fresh main", FreshFiles::Main, (vec![7], vec![1])),
        ("fresh attached", FreshFiles::Attached, (vec![7], vec![1])),
    ] {
        std::panic::catch_unwind(|| {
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
            let mut connection = if matches!(fresh, FreshFiles::Main) {
                let mut connection = second_connection(&files);
                run(
                    &mut connection,
                    script.initialize(FreshFiles::Main).expect("main-only initialization"),
                );
                connection
            } else {
                std::fs::remove_file(files.path().join("shared.db"))
                    .expect("remove the closed store");
                initialized(&files, &script, FreshFiles::Attached)
            };
            let notes = schema::notes::table
                .select(schema::notes::id)
                .load::<i32>(&mut connection)
                .expect("notes");
            let papers = schema::papers::table
                .select(schema::papers::id)
                .load::<i32>(&mut connection)
                .expect("papers");
            assert_eq!((notes, papers), expected, "{name}");
        })
        .unwrap_or_else(|failure| panic!("{name} failed {failure:?}"));
    }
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

/// However the files are opened, a trigger on a shared table runs the last
/// body its function was given.
#[test]
fn every_opening_fires_the_last_version_of_a_trigger_on_a_shared_table() {
    let noting = |factor: i32| {
        format!(
            "CREATE OR REPLACE FUNCTION note_paper() RETURNS trigger AS $$
             BEGIN INSERT INTO notes VALUES(NEW.id * {factor}); RETURN NEW; END;
             $$ LANGUAGE plpgsql;"
        )
    };
    let script = translated(&format!(
        "CREATE TABLE notes(id INT PRIMARY KEY);
         CREATE TABLE papers(id INT PRIMARY KEY, body TEXT NOT NULL);
         {}
         CREATE TRIGGER paper_note AFTER INSERT ON papers FOR EACH ROW
             EXECUTE FUNCTION note_paper();
         {}
         INSERT INTO papers VALUES(1, 'seed');
         {}",
        noting(1),
        noting(10),
        noting(100),
    ));
    let files = tempfile::TempDir::new().expect("files");
    let noted_after = |connection: &mut SqliteConnection, id: i32| {
        diesel::insert_into(schema::papers::table)
            .values((schema::papers::id.eq(id), schema::papers::body.eq("later")))
            .execute(connection)
            .expect("write the shared table");
        schema::notes::table
            .select(schema::notes::id)
            .order(schema::notes::id)
            .load::<i32>(connection)
            .expect("notes")
    };
    {
        let mut both = initialized(&files, &script, FreshFiles::Both);
        assert_eq!(noted_after(&mut both, 2), [10, 200]);
    }
    {
        let mut reopened = connection(&files, "main.db");
        run(&mut reopened, script.connect().expect("connection part"));
        assert_eq!(noted_after(&mut reopened, 3), [10, 200, 300]);
    }
    let mut second = second_connection(&files);
    run(&mut second, script.initialize(FreshFiles::Main).expect("main-only initialization"));
    assert_eq!(noted_after(&mut second, 4), [400]);
}
