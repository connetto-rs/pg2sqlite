//! What stays right for every role after the replica's first script: a record
//! an earlier translation left, a later batch, a second connection, and the
//! full-text index a role may not read.

use std::path::PathBuf;

use diesel::{Connection, SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::{
    helpers::raw_query::{execute, query, query_value},
    test_runtime_role::*,
};

/// The record as a translation wrote it when it held one acting role.
const SINGLE_ROLE_RECORD: &str = "
CREATE TABLE pg2sqlite_statement_refusals (
    id INTEGER PRIMARY KEY,
    database_name TEXT NOT NULL,
    relation TEXT NOT NULL,
    command TEXT NOT NULL CHECK (command IN ('INSERT', 'UPDATE', 'DELETE')),
    column_name TEXT,
    message TEXT NOT NULL
) STRICT;
INSERT INTO pg2sqlite_statement_refusals (database_name, relation, command, message)
VALUES ('main', 'items', 'DELETE', '42501: permission denied for table items');";

#[test]
fn a_record_of_one_role_becomes_a_record_of_every_role() {
    let script = batch(
        "CREATE TABLE IF NOT EXISTS items (id INT PRIMARY KEY, label TEXT);
         GRANT SELECT, DELETE ON items TO alice;
         GRANT SELECT ON items TO bob;",
    )
    .translate(&options())
    .expect("translate");
    let mut connection = crate::helpers::establish_connection();
    register(&mut connection);
    connection.batch_execute(SINGLE_ROLE_RECORD).expect("the earlier record");
    act_as(None);
    for statement in script.iter() {
        execute(&mut connection, &statement.to_string(), [])
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let delete = "DELETE FROM items WHERE id = 1";
    authorize(&mut connection, "alice");
    execute(&mut connection, delete, []).expect("alice may delete");
    let authorizer = authorize(&mut connection, "bob");
    let error = execute(&mut connection, delete, []).expect_err("bob may not delete");
    assert_eq!(
        authorizer.refusal(&error).as_deref(),
        Some("42501: permission denied for table items")
    );
}

const DOCS: &str = "
CREATE TABLE docs (id INT PRIMARY KEY, title TEXT, body TEXT);
CREATE INDEX docs_search ON docs USING GIN (to_tsvector('english', body));
GRANT SELECT, INSERT, UPDATE, DELETE ON docs TO alice;
GRANT SELECT (id, title), INSERT, UPDATE, DELETE ON docs TO bob;
CREATE VIEW found AS
  SELECT id FROM docs WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret');
CREATE VIEW found_as_caller WITH (security_invoker = true) AS
  SELECT id FROM docs WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret');
GRANT SELECT ON found, found_as_caller TO alice, bob;
CREATE FUNCTION matching() RETURNS BIGINT LANGUAGE sql STABLE SECURITY DEFINER
  SET search_path = '' AS $$
  SELECT count(*) FROM public.docs
  WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret') $$;
CREATE TABLE pages (slug TEXT PRIMARY KEY, body TEXT);
CREATE INDEX pages_search ON pages USING GIN (to_tsvector('english', body));
GRANT SELECT ON pages TO alice;
GRANT SELECT (slug) ON pages TO bob;
CREATE VIEW found_pages AS
  SELECT slug FROM pages WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret');
GRANT SELECT ON found_pages TO alice, bob;
CREATE TABLE sealed (id INT PRIMARY KEY);
GRANT SELECT ON sealed TO alice;";

const SEARCH: &str = "SELECT id FROM docs \
     WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret')";

/// A role refused the columns of one index still reads the other one.
#[test]
fn each_full_text_index_is_refused_for_its_own_columns() {
    let declared = "
CREATE TABLE letters (id INT PRIMARY KEY, title TEXT, body TEXT);
CREATE INDEX letters_title ON letters USING GIN (to_tsvector('english', title));
CREATE INDEX letters_body ON letters USING GIN (to_tsvector('english', body));
GRANT SELECT ON letters TO alice;
GRANT SELECT (id, title) ON letters TO bob;";
    let mut connection = replica(declared);
    deliver(&mut connection, "INSERT INTO letters VALUES (1, 'open', 'sealed')");
    let search = |column: &str, word: &str| {
        translated(
            declared,
            &format!(
                "SELECT id FROM letters \
                 WHERE to_tsvector('english', {column}) @@ to_tsquery('english', '{word}')"
            ),
        )
    };
    let (title, body) = (search("title", "open"), search("body", "sealed"));
    authorize(&mut connection, "alice");
    assert_eq!((rows(&mut connection, &title), rows(&mut connection, &body)), (1, 1));
    authorize(&mut connection, "bob");
    assert_eq!(rows(&mut connection, &title), 1);
    for refused in [body.as_str(), "SELECT rowid FROM letters_body_fts"] {
        query(&mut connection, refused, []).expect_err(refused);
    }
}

/// `sql` translated against the schema `declared` leaves.
fn later(declared: &str, sql: &str) -> Vec<String> {
    let schema = batch(declared).batch().build_schema().expect("schema");
    Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate_with_schema(&schema, &options())
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// The query `sql` translates to at the end of the batch `declared` starts,
/// which a search needs to find its index.
fn translated(declared: &str, sql: &str) -> String {
    batch(&format!("{declared} {sql};"))
        .translate(&options())
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .iter()
        .last()
        .expect("a query")
        .to_string()
}

fn rows(connection: &mut SqliteConnection, sql: &str) -> usize {
    query(connection, sql, []).unwrap_or_else(|error| panic!("{sql}: {error}")).len()
}

fn docs() -> SqliteConnection {
    let mut connection = replica(DOCS);
    for rows in [
        "INSERT INTO docs VALUES (1, 'first', 'a secret word'), (2, 'secret', 'plain')",
        "INSERT INTO pages VALUES ('one', 'secret'), ('two', 'plain')",
    ] {
        deliver(&mut connection, rows);
    }
    connection
}

#[test]
fn a_role_reads_no_index_holding_a_column_it_may_not_read() {
    let mut connection = docs();
    let reads = [
        ("docs", "SELECT count(*) FROM docs_search_fts".to_owned()),
        (
            "docs",
            "SELECT rowid FROM docs_search_fts WHERE docs_search_fts MATCH 'secret'".to_owned(),
        ),
        ("docs", "SELECT body FROM docs_search_fts".to_owned()),
        (
            "docs",
            "SELECT id FROM docs WHERE id IN (SELECT rowid FROM docs_search_fts('secret'))".into(),
        ),
        (
            "docs",
            "WITH kept AS (SELECT * FROM docs_search_fts) SELECT count(*) FROM kept".to_owned(),
        ),
        ("docs", translated(DOCS, SEARCH)),
        ("docs", "SELECT id FROM found_as_caller".to_owned()),
        (
            "pages",
            "SELECT rowid FROM pages_search_fts WHERE pages_search_fts MATCH 'secret'".to_owned(),
        ),
        ("sealed", "SELECT count(*) FROM sealed".to_owned()),
    ];
    authorize(&mut connection, "alice");
    for (_, read) in &reads {
        query(&mut connection, read, []).unwrap_or_else(|error| panic!("{read}: {error}"));
    }
    assert_eq!(rows(&mut connection, &translated(DOCS, SEARCH)), 1);
    let authorizer = authorize(&mut connection, "bob");
    for (table, read) in &reads {
        let error = query(&mut connection, read, []).err().unwrap_or_else(|| panic!("ran {read}"));
        let expected = format!("42501: permission denied for table {table}");
        assert_eq!(authorizer.refusal(&error).as_deref(), Some(&*expected), "{read}: {error}");
    }
}

#[test]
fn a_role_reads_what_its_columns_and_an_owner_s_search_answer() {
    let mut connection = docs();
    for role in ["alice", "bob"] {
        authorize(&mut connection, role);
        for (read, expected) in [
            ("SELECT id FROM found", 1),
            ("SELECT slug FROM found_pages", 1),
            ("SELECT title FROM docs", 2),
            ("SELECT key_slug FROM pages_search_pg2sqlite_fts_keys", 2),
        ] {
            assert_eq!(rows(&mut connection, read), expected, "{role}: {read}");
        }
        for (read, expected) in [("SELECT count(*) FROM docs", 2), ("SELECT * FROM matching()", 1)]
        {
            let answer = query_value::<i64>(&mut connection, read, []);
            assert_eq!(answer.expect(read), expected, "{role}: {read}");
        }
        for write in [
            "INSERT INTO docs (id, title, body) VALUES (3, 't', 'secret')",
            "UPDATE docs SET body = 'secret again' WHERE id = 3",
        ] {
            execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{role}: {error}"));
            assert_eq!(rows(&mut connection, "SELECT id FROM found"), 2, "{role}: {write}");
        }
        execute(&mut connection, "DELETE FROM docs WHERE id = 3", []).expect("a delete");
        assert_eq!(rows(&mut connection, "SELECT id FROM found"), 1, "{role}");
    }
}

#[test]
fn a_search_every_role_may_run_reads_the_index_directly() {
    let everyone = DOCS.replace("SELECT (id, title)", "SELECT");
    let search = translated(&everyone, SEARCH);
    assert!(!search.contains("pg2sqlite_full_text_search"), "{search}");
}

/// Tables whose key `bob` may not read and whose body `alice` may not.
const KEYLESS: &str = "
CREATE TABLE keyless (id INT PRIMARY KEY, body TEXT);
CREATE INDEX keyless_search ON keyless USING GIN (to_tsvector('english', body));
GRANT SELECT (id) ON keyless TO alice;
GRANT SELECT (body) ON keyless TO bob;
CREATE VIEW keyless_as_caller WITH (security_invoker = true) AS
  SELECT body FROM keyless WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret');
GRANT SELECT ON keyless_as_caller TO alice, bob;
CREATE TABLE halves (area TEXT, number INT, body TEXT, PRIMARY KEY (area, number));
CREATE INDEX halves_search ON halves USING GIN (to_tsvector('english', body));
GRANT SELECT (area, number) ON halves TO alice;
GRANT SELECT (number, body) ON halves TO bob;
CREATE TABLE owned (id INT PRIMARY KEY, author TEXT, body TEXT);
CREATE INDEX owned_search ON owned USING GIN (to_tsvector('english', body));
ALTER TABLE owned ENABLE ROW LEVEL SECURITY;
CREATE POLICY owned_own ON owned USING (author = current_user);
GRANT SELECT (id, author) ON owned TO alice;
GRANT SELECT (author, body) ON owned TO bob;";

#[test]
fn a_role_that_may_not_read_the_key_searches_the_columns_it_reads() {
    let mut connection = replica(KEYLESS);
    for rows in [
        "INSERT INTO keyless VALUES (1, 'a secret word'), (2, 'plain')",
        "INSERT INTO halves VALUES ('north', 1, 'secret'), ('south', 1, 'plain')",
        "INSERT INTO owned VALUES (1, 'bob', 'secret'), (2, 'bob', 'plain'), (3, 'alice', 'secret')",
    ] {
        deliver(&mut connection, rows);
    }
    let search = |table: &str, body: &str| {
        let sql = format!(
            "SELECT body FROM {table} \
             WHERE to_tsvector('english', {body}) @@ to_tsquery('english', 'secret')"
        );
        translated(KEYLESS, &sql)
    };
    let searches = [
        ("keyless", search("keyless", "body")),
        ("keyless", search("keyless", "BODY")),
        ("keyless", search("keyless AS k", "k.body")),
        ("keyless", "SELECT body FROM keyless_as_caller".to_owned()),
        ("halves", search("halves", "body")),
        ("owned", search("owned", "body")),
    ];
    let authorizer = authorize(&mut connection, "bob");
    for (table, search) in &searches {
        assert_eq!(rows(&mut connection, search), 1, "{search}");
        let error = query(&mut connection, &format!("SELECT * FROM {table}"), [])
            .expect_err("bob may not read the key");
        let expected = format!("42501: permission denied for table {table}");
        assert_eq!(authorizer.refusal(&error).as_deref(), Some(&*expected), "{error}");
    }
    let authorizer = authorize(&mut connection, "alice");
    for (table, search) in &searches {
        let error = query(&mut connection, search, []).err().unwrap_or_else(|| panic!("{search}"));
        let expected = format!("42501: permission denied for table {table}");
        assert_eq!(authorizer.refusal(&error).as_deref(), Some(&*expected), "{search}: {error}");
    }
}

#[test]
fn a_role_refused_the_searched_column_leaves_matches_found_by_key() {
    let keyed = KEYLESS
        .replace("GRANT SELECT (body) ON keyless TO bob;", "GRANT SELECT ON keyless TO bob;");
    let search = translated(
        &keyed,
        "SELECT body FROM keyless \
         WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret')",
    );
    assert!(search.contains("id IN (WITH pg2sqlite_full_text_search"), "{search}");
}

#[test]
fn a_source_may_not_take_the_name_of_the_search() {
    let schema = batch(DOCS).batch().build_schema().expect("schema");
    for sql in [
        "WITH pg2sqlite_full_text_search AS (SELECT id FROM docs) \
         SELECT id FROM pg2sqlite_full_text_search",
        "SELECT id FROM docs WHERE id IN (WITH \"PG2SQLITE_full_text_search\" AS \
         (SELECT rowid FROM docs_search_fts) SELECT * FROM \"PG2SQLITE_full_text_search\")",
        "INSERT INTO docs (id) WITH pg2sqlite_full_text_search AS (SELECT 9 AS id) \
         SELECT id FROM pg2sqlite_full_text_search",
    ] {
        let error = Pg2Sqlite::default()
            .sql(sql)
            .expect("parse")
            .translate_with_schema(&schema, &options())
            .expect_err(sql);
        assert!(error.to_string().contains("pg2sqlite_full_text_search"), "{sql}: {error}");
    }
    let view = format!("{DOCS} CREATE VIEW pg2sqlite_full_text_search AS SELECT id FROM docs;");
    let error = batch(&view).translate(&options()).expect_err("a reserved view name");
    assert!(error.to_string().contains("keeps the name"), "{error}");
}

const NOTES: &str = "
CREATE TABLE notes (id INT PRIMARY KEY, author TEXT NOT NULL, body TEXT NOT NULL);
CREATE INDEX notes_search ON notes USING GIN (to_tsvector('english', body));
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY notes_own ON notes USING (author = current_user) WITH CHECK (author = current_user);
GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO alice;
GRANT SELECT (id, author), INSERT, UPDATE, DELETE ON notes TO bob;";

/// The rows of the server, which both roles own one of.
const SEEDS: &str = "INSERT INTO notes VALUES (1, 'alice', 'secret'), (2, 'bob', 'secret');";

/// Checks that each role reads and writes its own row of [`NOTES`] alone and
/// that `bob` reads no body.
fn assert_each_role_holds_its_row(connection: &mut SqliteConnection) {
    let search = translated(
        NOTES,
        "SELECT id FROM notes \
         WHERE to_tsvector('english', body) @@ to_tsquery('english', 'secret')",
    );
    for (role, own) in [("alice", 1), ("bob", 2)] {
        let authorizer = authorize(connection, role);
        let ids = "SELECT group_concat(id) FROM notes";
        assert_eq!(query_value(connection, ids, []), Ok(own.to_string()), "{role}");
        let update = format!("UPDATE notes SET body = 'secret too' WHERE id = {own}");
        execute(connection, &update, []).unwrap_or_else(|error| panic!("{role}: {error}"));
        let foreign = "INSERT INTO notes (id, author, body) VALUES (9, 'mallory', 'x')";
        execute(connection, foreign, []).expect_err("another author's row");
        match (role, query(connection, &search, [])) {
            ("alice", found) => assert_eq!(found.expect("alice searches").len(), 1),
            (_, found) => {
                let error = found.expect_err("bob may not read the body");
                assert_eq!(
                    authorizer.refusal(&error).as_deref(),
                    Some("42501: permission denied for table notes")
                );
            }
        }
        connection.remove_authorizer();
    }
    act_as(None);
}

#[test]
fn a_batch_delivers_rows_of_every_role() {
    // The rows of the first script and of a later one, ahead of the policies
    // and after them.
    let after = format!("{NOTES} {SEEDS}");
    let before = NOTES.replacen("ALTER TABLE", &format!("{SEEDS} ALTER TABLE"), 1);
    for (sql, delivered) in
        [(&*after, Vec::new()), (&*before, Vec::new()), (NOTES, later(NOTES, SEEDS))]
    {
        exempt(true);
        let mut connection = replica(sql);
        for statement in delivered {
            connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}"));
        }
        exempt(false);
        assert_each_role_holds_its_row(&mut connection);
    }
}

/// A database file, removed when dropped.
struct File(PathBuf);

impl File {
    fn new(name: &str) -> Self {
        let name = format!("pg2sqlite-history-{}-{name}.db", std::process::id());
        let file = Self(std::env::temp_dir().join(name));
        let _ = std::fs::remove_file(&file.0);
        file
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn a_second_connection_serves_every_role_over_an_attached_table() {
    let (main, shared) = (File::new("main"), File::new("shared"));
    let options: Pg2SqliteOptions = options().with_attached_tables("shared", ["notes"]);
    let script = Pg2Sqlite::default()
        .sql(&format!("CREATE ROLE gateway; CREATE ROLE alice; CREATE ROLE bob; {NOTES} {SEEDS}"))
        .expect("parse")
        .translate(&options)
        .expect("translate");
    let open = || {
        let mut connection =
            SqliteConnection::establish(main.0.to_str().expect("a UTF-8 path")).expect("open");
        connection
            .batch_execute(&format!("ATTACH '{}' AS shared", shared.0.display()))
            .expect("attach");
        script.register_functions(&mut connection).expect("register the client functions");
        register(&mut connection);
        connection
    };
    let run = |connection: &mut SqliteConnection, statements: Vec<String>| {
        for statement in statements {
            connection
                .batch_execute(&statement)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
    };
    act_as(None);
    let mut first = open();
    exempt(true);
    run(&mut first, script.iter().map(ToString::to_string).collect());
    exempt(false);
    drop(first);
    let mut second = open();
    run(&mut second, script.connect().expect("connects").map(ToString::to_string).collect());
    assert_each_role_holds_its_row(&mut second);
    authorize(&mut second, "bob");
    query(&mut second, "SELECT body FROM shared.notes_search_fts", [])
        .expect_err("an attached index");
}
