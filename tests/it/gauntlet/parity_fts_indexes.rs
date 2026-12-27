//! Parity for a full-text search over a table with several full-text indexes.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

/// `notes` is keyed by the FTS5 rowid and `papers` through a keys table. One
/// index of each takes the name PostgreSQL gives it.
const SCHEMA: &str = "
CREATE TABLE notes (id INT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE TABLE papers (slug TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE INDEX notes_whole ON notes USING GIN (to_tsvector('english', title || ' ' || body));
CREATE INDEX notes_title ON notes USING GIN (to_tsvector('english', title));
CREATE INDEX ON notes USING GIN (to_tsvector('english', body));
CREATE INDEX papers_title ON papers USING GIN (to_tsvector('english', title));
CREATE INDEX ON papers USING GIN (to_tsvector('english', body));
";

diesel::table! {
    notes (id) {
        id -> Integer,
        title -> Text,
        body -> Text,
    }
}

diesel::table! {
    papers (slug) {
        slug -> Text,
        title -> Text,
        body -> Text,
    }
}

/// Inserts, rewrites, moves and deletes rows. The diesel is the same either
/// way, but each connection type needs its own copy.
macro_rules! writes {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            let texts = [
                (1, "garden", "lamp"),
                (2, "lamp", "garden"),
                (3, "kettle", "garden lamp"),
                (4, "garden", "garden"),
            ];
            for (id, title, body) in texts {
                diesel::insert_into(notes::table)
                    .values((notes::id.eq(id), notes::title.eq(title), notes::body.eq(body)))
                    .execute(connection)
                    .expect("insert a note");
                diesel::insert_into(papers::table)
                    .values((
                        papers::slug.eq(id.to_string()),
                        papers::title.eq(title),
                        papers::body.eq(body),
                    ))
                    .execute(connection)
                    .expect("insert a paper");
            }
            diesel::update(notes::table.find(1))
                .set(notes::title.eq("kettle"))
                .execute(connection)
                .expect("rewrite a note");
            diesel::update(papers::table.find("1"))
                .set((papers::slug.eq("9"), papers::title.eq("kettle")))
                .execute(connection)
                .expect("move a paper");
            diesel::delete(notes::table.find(4)).execute(connection).expect("delete a note");
            diesel::delete(papers::table.find("4")).execute(connection).expect("delete a paper");
        }
    };
}

writes!(write_postgres, PgConnection);
writes!(write_sqlite, SqliteConnection);

#[derive(QueryableByName, PartialEq, Eq, Debug)]
struct Found {
    #[diesel(sql_type = diesel::sql_types::Text)]
    key: String,
}

fn translate(source: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {source}: {error}"))
        .into_vec()
}

/// A search of `document`, an expression over the columns of `table`, for
/// `query`. `@@` and `to_tsquery` have no typed form.
fn search(table: &str, key: &str, document: &str, query: &str) -> String {
    format!(
        "SELECT CAST({key} AS TEXT) AS key FROM {table} \
         WHERE to_tsvector('english', {document}) @@ to_tsquery('english', '{query}') \
         ORDER BY {key}"
    )
}

/// Runs `script` on both databases, writes the rows, and compares what the
/// searches of each table's documents find. Answers the SQLite connection.
fn agrees_after(script: &str, searched: &[(&str, &str, &[&str])]) -> SqliteConnection {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), script).expect("create the PostgreSQL tables");
    write_postgres(postgres.connection());
    let mut sqlite = establish_connection();
    for statement in translate(script) {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    write_sqlite(&mut sqlite);

    for (table, key, documents) in searched {
        for document in *documents {
            for query in ["garden", "lamp", "kettle | lamp"] {
                let search = search(table, key, document, query);
                let expected = diesel::sql_query(&search)
                    .load::<Found>(postgres.connection())
                    .unwrap_or_else(|error| panic!("PostgreSQL refused {search}: {error}"));
                let translated =
                    translate(&format!("{script}{search};")).pop().expect("the search is emitted");
                let actual = diesel::sql_query(&translated)
                    .load::<Found>(&mut sqlite)
                    .unwrap_or_else(|error| panic!("SQLite refused {translated}: {error}"));
                assert_eq!(actual, expected, "{search}\n{translated}");
            }
        }
    }
    sqlite
}

/// The objects of `connection` whose name starts with the one of `index`.
fn objects_of(connection: &mut SqliteConnection, index: &str) -> Vec<Found> {
    // `sqlite_master` is no table a schema declares.
    diesel::sql_query(format!(
        "SELECT name AS key FROM sqlite_master WHERE name GLOB '{index}*' ORDER BY name"
    ))
    .load(connection)
    .expect("list the objects")
}

#[test]
fn every_full_text_index_of_a_table_answers_as_postgresql_does() {
    agrees_after(
        SCHEMA,
        &[
            ("notes", "id", &["title", "body", "title || ' ' || body"]),
            ("papers", "slug", &["title", "body"]),
        ],
    );
}

#[test]
fn a_dropped_full_text_index_leaves_the_others_answering() {
    let script = format!("{SCHEMA} DROP INDEX notes_whole, papers_title;");
    let mut sqlite = agrees_after(
        &script,
        &[("notes", "id", &["title", "body"]), ("papers", "slug", &["body"])],
    );
    for index in ["notes_whole", "papers_title"] {
        assert_eq!(objects_of(&mut sqlite, index), [], "{index}");
    }
}

/// Rows of the permanent tables, some under a key whose text differs in the
/// temporary ones.
const PERMANENT_ROWS: &str = "
INSERT INTO notes VALUES (2, 'kettle', 'kettle'), (7, 'garden', 'lamp');
INSERT INTO papers VALUES ('2', 'kettle', 'kettle'), ('7', 'garden', 'lamp');
";

/// Temporary tables shadowing the permanent ones, each with an index named as
/// one of theirs.
const SHADOWING: &str = "
CREATE TEMPORARY TABLE notes (id INT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE TEMPORARY TABLE papers (slug TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE INDEX notes_whole ON notes USING GIN (to_tsvector('english', title || ' ' || body));
CREATE INDEX papers_title ON papers USING GIN (to_tsvector('english', title));
";

#[test]
fn a_temporary_table_is_searched_through_its_own_full_text_index() {
    let mut sqlite = agrees_after(
        &format!("{SCHEMA}{PERMANENT_ROWS}{SHADOWING}"),
        &[
            ("notes", "id", &["title || ' ' || body"]),
            ("papers", "slug", &["title"]),
            ("public.notes", "id", &["title", "title || ' ' || body"]),
            ("public.papers", "slug", &["title"]),
        ],
    );
    // The permanent table keeps its indexes, one shares no name.
    for index in ["notes_whole", "notes_title", "papers_title"] {
        assert_ne!(objects_of(&mut sqlite, index), [], "{index}");
    }
    let temporary = diesel::sql_query(
        "SELECT name AS key FROM temp.sqlite_master WHERE name GLOB 'notes_title*'",
    )
    .load::<Found>(&mut sqlite)
    .expect("list the temporary objects");
    assert_eq!(temporary, []);
}

#[test]
fn a_dropped_full_text_index_is_the_one_its_name_reaches() {
    for (index, namespace) in ["notes_whole", "papers_title"]
        .into_iter()
        .flat_map(|index| ["", "public.", "pg_temp."].map(|namespace| (index, namespace)))
    {
        let script = format!("{SCHEMA}{SHADOWING}DROP INDEX {namespace}{index};");
        let mut postgres = postgres_harness::fresh_database();
        postgres_harness::apply(postgres.connection(), &script).expect("run on PostgreSQL");
        // `pg_indexes` is no table a schema declares.
        let left = diesel::sql_query(format!(
            "SELECT CASE schemaname WHEN 'public' THEN 'main' ELSE 'temp' END AS key
             FROM pg_indexes WHERE indexname = '{index}'"
        ))
        .load::<Found>(postgres.connection())
        .expect("list the PostgreSQL indexes");

        let mut sqlite = establish_connection();
        let translated = translate(&script);
        for statement in &translated {
            diesel::sql_query(statement)
                .execute(&mut sqlite)
                .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
        }
        let standing = diesel::sql_query(format!(
            "SELECT DISTINCT key FROM (
                 SELECT 'main' AS key, name FROM main.sqlite_master
                 UNION ALL SELECT 'temp', name FROM temp.sqlite_master)
             WHERE name GLOB '{index}*'"
        ))
        .load::<Found>(&mut sqlite)
        .expect("list the SQLite objects");
        assert_eq!(standing, left, "DROP INDEX {namespace}{index}\n{}", translated.join("\n"));
    }
}

#[test]
fn a_full_text_index_created_again_under_its_name_answers() {
    let script = format!(
        "{SCHEMA} DROP INDEX papers_title;
         CREATE INDEX papers_title ON papers USING GIN (to_tsvector('english', title || ' ' || body));"
    );
    agrees_after(&script, &[("papers", "slug", &["title", "body", "title || ' ' || body"])]);
}

#[test]
fn a_search_reads_no_full_text_index_dropped_before_it() {
    let whole = search("notes", "id", "title || ' ' || body", "garden");
    translate(&format!("{SCHEMA} {whole}; DROP INDEX notes_whole;"));
    let refused = BothCatalogs::default()
        .sql(&format!("{SCHEMA} DROP INDEX notes_whole; {whole};"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default());
    assert!(refused.is_err(), "no index left holds both columns");
}
