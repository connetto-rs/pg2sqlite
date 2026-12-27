//! Tables placed in an attached database, with every view and trigger that
//! reads them emitted `TEMP` so it can read across databases.

use std::{cell::Cell, path::PathBuf};

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{
    Error, FreshFiles, Pg2Sqlite, Pg2SqliteOptions, Placement, Script, SessionVariableMapping,
};

use crate::helpers::{
    acting::ActingAs,
    catalogs::BothCatalogs,
    deployment::{caller, deployment},
    replay::run,
};

diesel::define_sql_function! {
    /// The caller the connection serves.
    fn current_app_user() -> diesel::sql_types::Text;
}

diesel::define_sql_function! {
    /// Reports whether generated write guards are exempt.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

thread_local! {
    static WRITE_IS_EXEMPT: Cell<bool> = const { Cell::new(false) };
}

mod schema {
    diesel::table! {
        papers (id) {
            id -> Integer,
            title -> Text,
        }
    }

    diesel::table! {
        shared.papers_rls (id) {
            id -> Integer,
            title -> Text,
        }
    }

    diesel::table! {
        paper_shares (id) {
            id -> Integer,
            paper_id -> Integer,
            grantee -> Text,
        }
    }

    diesel::table! {
        shared.sqlite_master (name) {
            name -> Text,
        }
    }
}

mod main_catalogue {
    diesel::table! {
        main.sqlite_master (name) {
            name -> Text,
        }
    }
}

use schema::{paper_shares, papers, papers_rls, sqlite_master};

const PAPERS: &str = "
    CREATE TABLE paper_shares (id INT PRIMARY KEY, paper_id INT NOT NULL, grantee TEXT NOT NULL);
    CREATE TABLE papers (id INT PRIMARY KEY, title TEXT NOT NULL);
    ALTER TABLE papers ENABLE ROW LEVEL SECURITY;
    CREATE POLICY papers_read ON papers FOR SELECT USING (
        EXISTS (SELECT 1 FROM paper_shares s WHERE s.paper_id = papers.id
                AND s.grantee = current_setting('app.user_id', true)));
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment([], [caller("app.user_id", "text")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
        .with_rls_audit_table_name("_rls_audit")
        .with_rls_exemption_function("write_is_exempt")
}

fn placed_options() -> Pg2SqliteOptions {
    options().with_attached_tables("shared", ["papers"])
}

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Result<Script<String>, Error> {
    BothCatalogs::default().sql(pg)?.translate_to_sql(options)
}

/// Two main database files sharing one attached file, removed when dropped.
struct Files {
    main: PathBuf,
    shared: PathBuf,
}

impl Files {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir();
        let stem = format!("pg2sqlite-attached-{}-{name}", std::process::id());
        let files = Self {
            main: directory.join(format!("{stem}-main.db")),
            shared: directory.join(format!("{stem}-shared.db")),
        };
        files.remove();
        files
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.main);
        let _ = std::fs::remove_file(&self.shared);
    }

    /// A connection serving `caller`, with the shared file attached.
    fn connect(&self, caller: &str) -> SqliteConnection {
        self.open(&self.main, caller)
    }

    fn open(&self, main: &std::path::Path, caller: &str) -> SqliteConnection {
        let mut connection =
            SqliteConnection::establish(main.to_str().expect("utf-8 path")).expect("open");
        let caller = caller.to_owned();
        current_app_user_utils::register_impl(&mut connection, move || caller.clone())
            .expect("register the caller function");
        write_is_exempt_utils::register_nondeterministic_impl(&mut connection, || {
            WRITE_IS_EXEMPT.with(Cell::get)
        })
        .expect("register the RLS exemption");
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

fn set_write_exempt(exempt: bool) {
    WRITE_IS_EXEMPT.with(|value| value.set(exempt));
}

/// Seeds the backing storage with the write guards exempt, the way a trusted
/// sync bypasses the generated enforcement.
fn seed_papers(connection: &mut SqliteConnection) {
    set_write_exempt(true);
    diesel::insert_into(paper_shares::table)
        .values(&[
            (
                paper_shares::id.eq(1),
                paper_shares::paper_id.eq(10),
                paper_shares::grantee.eq("alice"),
            ),
            (
                paper_shares::id.eq(2),
                paper_shares::paper_id.eq(11),
                paper_shares::grantee.eq("bob"),
            ),
        ])
        .execute(connection)
        .expect("seed shares");
    diesel::insert_into(papers_rls::table)
        .values(&[
            (papers_rls::id.eq(10), papers_rls::title.eq("shared to alice")),
            (papers_rls::id.eq(11), papers_rls::title.eq("shared to bob")),
        ])
        .execute(connection)
        .expect("seed papers");
    set_write_exempt(false);
}

fn visible_papers(connection: &mut SqliteConnection) -> Vec<(i32, String)> {
    papers::table.order(papers::id).load(connection).expect("read papers")
}

#[test]
fn listed_table_storage_moves_and_its_policy_objects_go_temp() {
    let script = translate(PAPERS, &placed_options()).expect("translate");
    let files = Files::new("reproduction");
    let mut alice = files.connect("alice");
    run(&mut alice, script.initialize(FreshFiles::Both).expect("initialize"));
    seed_papers(&mut alice);

    assert_eq!(visible_papers(&mut alice), [(10, "shared to alice".to_owned())]);
    let refused = diesel::insert_into(papers::table)
        .values((papers::id.eq(12), papers::title.eq("new")))
        .execute(&mut alice)
        .expect_err("no INSERT policy, so the write is refused");
    assert!(
        refused.to_string().contains("permission denied: no INSERT policy on papers"),
        "{refused}"
    );
    let shared_objects: Vec<String> =
        sqlite_master::table.select(sqlite_master::name).load(&mut alice).expect("catalogue");
    assert_eq!(shared_objects, ["papers_rls"]);
    let main_objects: Vec<String> = main_catalogue::sqlite_master::table
        .select(main_catalogue::sqlite_master::name)
        .load(&mut alice)
        .expect("main catalogue");
    assert!(
        !main_objects.contains(&"papers".to_owned())
            && !main_objects.contains(&"papers_rls".to_owned()),
        "{main_objects:?}"
    );
}

#[test]
fn a_second_connection_running_the_connection_program_sees_its_own_caller_rows() {
    let script = translate(PAPERS, &placed_options()).expect("translate");
    let files = Files::new("second-connection");
    {
        let mut alice = files.connect("alice");
        run(&mut alice, script.initialize(FreshFiles::Both).expect("initialize"));
        seed_papers(&mut alice);
    }

    let mut bob = files.connect("bob");
    run(&mut bob, script.connect().expect("connection program"));
    assert_eq!(visible_papers(&mut bob), [(11, "shared to bob".to_owned())]);
}

#[test]
fn the_manifest_says_where_each_object_lives() {
    let manifest = BothCatalogs::default()
        .sql(PAPERS)
        .expect("parse")
        .translation_manifest(&placed_options())
        .expect("manifest")
        .tables;
    let entry = |name: &str| {
        let entry = manifest.iter().find(|entry| entry.logical == name).expect("an entry");
        (entry.logical_placement, entry.physical_placement)
    };
    assert_eq!(entry("papers"), (Placement::Temp, Placement::Attached));
    assert_eq!(entry("paper_shares"), (Placement::Main, Placement::Main));
}

fn refusal(pg: &str, options: &Pg2SqliteOptions) -> String {
    match translate(pg, options) {
        Err(Error::UnusableAttachedTables { reason }) => reason,
        other => panic!("expected an attached table refusal, got {other:?}"),
    }
}

#[test]
fn a_foreign_key_across_databases_is_refused_in_either_direction() {
    let into_attached = "
        CREATE TABLE owners (id INT PRIMARY KEY);
        CREATE TABLE notes (id INT PRIMARY KEY, owner INT REFERENCES owners (id));
    ";
    let options = Pg2SqliteOptions::default().with_attached_tables("shared", ["notes"]);
    assert!(refusal(into_attached, &options).contains("foreign key"));

    let options = Pg2SqliteOptions::default().with_attached_tables("shared", ["owners"]);
    assert!(refusal(into_attached, &options).contains("foreign key"));

    let options = Pg2SqliteOptions::default().with_attached_tables("shared", ["owners", "notes"]);
    let script = translate(into_attached, &options).expect("both listed");
    let files = Files::new("foreign-key-both");
    let mut connection = files.connect("alice");
    run(&mut connection, script.initialize(FreshFiles::Both).expect("initialize"));
    let shared_objects: Vec<String> =
        sqlite_master::table.select(sqlite_master::name).load(&mut connection).expect("catalogue");
    assert!(shared_objects.contains(&"owners".to_owned()), "{shared_objects:?}");
    assert!(shared_objects.contains(&"notes".to_owned()), "{shared_objects:?}");
}

#[test]
fn a_reserved_schema_or_an_undeclared_table_is_refused() {
    let pg = "CREATE TABLE notes (id INT PRIMARY KEY);";
    let main = Pg2SqliteOptions::default().with_attached_tables("MAIN", ["notes"]);
    assert!(refusal(pg, &main).contains("`MAIN`"));
    let temp = Pg2SqliteOptions::default().with_attached_tables("temp", ["notes"]);
    assert!(refusal(pg, &temp).contains("`temp`"));
    let missing = Pg2SqliteOptions::default().with_attached_tables("shared", ["nots"]);
    assert!(refusal(pg, &missing).contains("`nots`"));
}

#[test]
fn a_later_batch_reads_a_quoted_view_in_an_earlier_schema() {
    #[derive(QueryableByName)]
    struct Title {
        #[diesel(sql_type = diesel::sql_types::Text)]
        title: String,
    }

    let earlier = format!(
        "{PAPERS}
         CREATE SCHEMA \"Reports\";
         CREATE VIEW \"Reports\".\"PaperTitles\" WITH (security_invoker = true)
             AS SELECT title FROM papers;"
    );
    let schema = Pg2Sqlite::default().sql(&earlier).expect("parse").build_schema().expect("schema");
    let initial = translate(&earlier, &placed_options()).expect("translate the earlier view");
    assert!(
        initial
            .iter()
            .any(|statement| statement.starts_with("CREATE TEMPORARY VIEW \"PaperTitles\" AS ")),
        "{initial:?}"
    );
    let later = Pg2Sqlite::default()
        .sql("SELECT title FROM \"Reports\".\"PaperTitles\";")
        .expect("parse")
        .translate_to_sql_with_schema(&schema, &placed_options())
        .expect("translate the later read");
    let query = later.iter().find(|statement| statement.starts_with("SELECT ")).expect("query");
    let files = Files::new("earlier-quoted-view");
    let mut connection = files.connect("alice");
    run(&mut connection, initial.initialize(FreshFiles::Both).expect("initialize"));
    seed_papers(&mut connection);
    // The emitted query is the artifact under test.
    let titles = diesel::sql_query(query)
        .load::<Title>(&mut connection)
        .expect("read the earlier view")
        .into_iter()
        .map(|row| row.title)
        .collect::<Vec<_>>();
    assert_eq!(titles, ["shared to alice"]);
}

#[test]
fn a_later_batch_reads_declared_columns_of_an_earlier_qualified_invoker_view() {
    #[derive(Debug, PartialEq, QueryableByName)]
    struct Paper {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        paper_id: i32,
        #[diesel(sql_type = diesel::sql_types::Text)]
        title: String,
    }

    let earlier = format!(
        "{PAPERS}
         CREATE SCHEMA \"Reports\";
         CREATE VIEW \"Reports\".\"PaperColumns\" (paper_id, \"Title\")
             WITH (security_invoker = true) AS SELECT id, title FROM papers;"
    );
    let schema = Pg2Sqlite::default().sql(&earlier).expect("parse").build_schema().expect("schema");
    let initial = translate(&earlier, &placed_options()).expect("translate the earlier view");
    let later = Pg2Sqlite::default()
        .sql("SELECT paper_id, \"Title\" AS title FROM \"Reports\".\"PaperColumns\" ORDER BY paper_id;")
        .expect("parse")
        .translate_to_sql_with_schema(&schema, &placed_options())
        .expect("translate the later read");
    let query = later.iter().find(|statement| statement.starts_with("SELECT ")).expect("query");
    let files = Files::new("earlier-invoker-view-columns");
    let mut alice = files.connect("alice");
    run(&mut alice, initial.initialize(FreshFiles::Both).expect("initialize"));
    seed_papers(&mut alice);
    // The emitted query is the artifact under test.
    let rows = diesel::sql_query(query).load::<Paper>(&mut alice).expect("read as alice");
    assert_eq!(rows, [Paper { paper_id: 10, title: "shared to alice".to_owned() }]);

    let mut bob = files.connect("bob");
    run(&mut bob, initial.connect().expect("connection program"));
    let rows = diesel::sql_query(query).load::<Paper>(&mut bob).expect("read as bob");
    assert_eq!(rows, [Paper { paper_id: 11, title: "shared to bob".to_owned() }]);
}

#[test]
fn a_later_batch_reads_an_earlier_unqualified_owner_view() {
    #[derive(QueryableByName)]
    struct Reader {
        #[diesel(sql_type = diesel::sql_types::Text)]
        grantee: String,
    }

    let earlier =
        format!("{PAPERS} CREATE VIEW paper_readers AS SELECT grantee FROM paper_shares;");
    let schema = Pg2Sqlite::default().sql(&earlier).expect("parse").build_schema().expect("schema");
    let initial = translate(&earlier, &placed_options()).expect("translate the earlier view");
    let later = Pg2Sqlite::default()
        .sql("SELECT grantee FROM paper_readers ORDER BY grantee;")
        .expect("parse")
        .translate_to_sql_with_schema(&schema, &placed_options())
        .expect("translate the later read");
    let query = later.iter().find(|statement| statement.starts_with("SELECT ")).expect("query");
    let files = Files::new("earlier-owner-view");
    let mut connection = files.connect("alice");
    run(&mut connection, initial.initialize(FreshFiles::Both).expect("initialize"));
    seed_papers(&mut connection);
    // The emitted query is the artifact under test.
    let readers = diesel::sql_query(query)
        .load::<Reader>(&mut connection)
        .expect("read the earlier view")
        .into_iter()
        .map(|row| row.grantee)
        .collect::<Vec<_>>();
    assert_eq!(readers, ["alice", "bob"]);
}

const ITEMS: &str = "
    CREATE ROLE app;
    CREATE TABLE items (id INT PRIMARY KEY, parent_id INT);
    GRANT SELECT, UPDATE (parent_id) ON items TO app;
    CREATE VIEW item_view AS SELECT id, parent_id FROM items;
    GRANT SELECT, UPDATE ON item_view TO app;
";

fn items_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment(["app"], []))
        .acting_as("app")
        .with_rls_audit_table_name("_rls_audit")
        .with_rls_exemption_function("write_is_exempt")
        .with_attached_tables("shared", ["items"])
}

/// A script translated against a starting schema initializes no fresh file,
/// which would lack every object of that schema, and its refusal names the
/// translation that does.
#[test]
fn a_batch_against_a_starting_schema_initializes_no_fresh_file() {
    let schema = Pg2Sqlite::default().sql(ITEMS).expect("parse").build_schema().expect("schema");
    let reads = Pg2Sqlite::default()
        .sql("SELECT id FROM items;")
        .expect("parse")
        .translate_to_sql_with_schema(&schema, &items_options())
        .expect("translate the reads");
    for files in [FreshFiles::Main, FreshFiles::Attached] {
        let Err(error @ Error::Initialization(_)) = reads.initialize(files) else {
            panic!("{files:?} initializes a fresh file against a starting schema");
        };
        assert!(error.to_string().contains("whole history"), "{error}");
    }
}

/// The refusal translating `batch` against the starting schema `schema`
/// answers, with a plain table listed as attached.
fn starting_schema_refusal(schema: &str, batch: &str) -> String {
    let schema = Pg2Sqlite::default().sql(schema).expect("parse").build_schema().expect("schema");
    Pg2Sqlite::default()
        .sql(batch)
        .expect("parse")
        .translate_with_schema(&schema, &options().with_attached_tables("shared", ["notes"]))
        .expect_err("the starting schema table is refused")
        .to_string()
}

#[test]
fn a_starting_schema_partitioned_table_a_batch_reads_is_refused() {
    let refusal = starting_schema_refusal(
        "CREATE TABLE notes (id INT PRIMARY KEY);
         CREATE TABLE readings (id INT, taken DATE NOT NULL) PARTITION BY RANGE (taken);
         ALTER TABLE readings ENABLE ROW LEVEL SECURITY;",
        "SELECT id FROM readings",
    );
    assert!(refusal.contains("PARTITION BY cannot be translated"), "{refusal}");
}
