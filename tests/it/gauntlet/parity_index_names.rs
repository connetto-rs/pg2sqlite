//! Parity for the names PostgreSQL gives an index written without one.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;

use super::harness::execute_ddl;
use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, postgres as postgres_harness, replay},
};

const SOURCE: &str = r#"
CREATE TABLE t (s TEXT, "Mixed Col" TEXT, n INTEGER);
CREATE TABLE t_n_idx (x INTEGER);
CREATE INDEX ON t (s);
CREATE UNIQUE INDEX ON t (s);
CREATE INDEX ON t ((s::varchar));
CREATE INDEX ON t ((CAST(s AS text)));
CREATE INDEX ON t ((s COLLATE "C"));
CREATE INDEX ON t (s) WHERE n > 0;
CREATE INDEX ON t (lower(s));
CREATE INDEX ON t (coalesce(s, 'a'));
CREATE INDEX ON t (nullif(s, ''));
CREATE INDEX ON t (greatest(n, 0));
CREATE INDEX ON t ((CASE WHEN n > 0 THEN 1 END));
CREATE INDEX ON t ((s || 'x'));
CREATE INDEX ON t ((-n));
CREATE INDEX ON t ((n + 1), n);
CREATE INDEX ON t (s, s);
CREATE INDEX ON t (lower(s), lower(s));
CREATE INDEX ON t ("Mixed Col");
CREATE INDEX ON t (n);
CREATE UNIQUE INDEX ON t (n) NULLS NOT DISTINCT;
CREATE TABLE "Tab" (a INTEGER);
CREATE INDEX ON "Tab" (a);
CREATE TABLE secured (s TEXT);
ALTER TABLE secured ENABLE ROW LEVEL SECURITY;
CREATE INDEX ON secured (s);
CREATE TABLE aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (
    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb INTEGER,
    c INTEGER
);
CREATE INDEX ON aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (
    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb, c
);
CREATE INDEX ON aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (
    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb, c
);
CREATE TABLE u (s TEXT);
CREATE INDEX ON u (s);
CREATE INDEX ON u (s);
DROP INDEX u_s_idx;
CREATE INDEX ON u (s);
"#;

/// The SQLite-only companion of the unnamed `NULLS NOT DISTINCT` index.
const COMPANION: &str = "t_n_idx2_nnd";

mod catalogue {
    diesel::table! {
        pg_indexes (indexname) {
            schemaname -> Text,
            tablename -> Text,
            indexname -> Text,
        }
    }

    diesel::table! {
        sqlite_master (name) {
            #[sql_name = "type"]
            kind -> Text,
            name -> Text,
            tbl_name -> Text,
        }
    }
}

fn postgres_names(connection: &mut PgConnection) -> Vec<String> {
    use catalogue::pg_indexes;
    pg_indexes::table
        .filter(pg_indexes::schemaname.eq("public"))
        .select(pg_indexes::indexname)
        .order(pg_indexes::indexname)
        .load(connection)
        .expect("read pg_indexes")
}

/// The replica's index names, leaving out the companion PostgreSQL has no
/// counterpart for.
fn sqlite_names(connection: &mut SqliteConnection) -> Vec<String> {
    use catalogue::sqlite_master;
    sqlite_master::table
        .filter(sqlite_master::kind.eq("index"))
        .filter(sqlite_master::name.not_like("sqlite_autoindex%"))
        .filter(sqlite_master::name.ne(COMPANION))
        .select(sqlite_master::name)
        .order(sqlite_master::name)
        .load(connection)
        .expect("read sqlite_master")
}

fn options() -> Pg2SqliteOptions {
    helpers::case_fold_functions::with_functions(Pg2SqliteOptions::default())
        .with_rls_audit_table_name("rls_audit")
}

fn has_companion(connection: &mut SqliteConnection) -> bool {
    use catalogue::sqlite_master;
    diesel::select(diesel::dsl::exists(
        sqlite_master::table.filter(sqlite_master::name.eq(COMPANION)),
    ))
    .get_result(connection)
    .expect("read sqlite_master")
}

#[test]
fn unnamed_indexes_take_postgresql_names() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SOURCE)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the source: {error}"));

    let translated = BothCatalogs::default()
        .sql(SOURCE)
        .unwrap()
        .translate(&options())
        .expect("translate the source")
        .into_vec();
    let mut sqlite = establish_connection();
    execute_ddl(&mut sqlite, &translated);

    assert_eq!(sqlite_names(&mut sqlite), postgres_names(postgres.connection()));
    assert!(has_companion(&mut sqlite), "missing {COMPANION}");
}

mod temporary_catalogue {
    diesel::table! {
        temp.sqlite_master (name) {
            #[sql_name = "type"]
            kind -> Text,
            name -> Text,
            tbl_name -> Text,
        }
    }
}

/// The tables whose index is named `shared_name`, each with whether the index
/// is temporary.
fn postgres_shared_indexes(connection: &mut PgConnection) -> Vec<(String, bool)> {
    use catalogue::pg_indexes;
    pg_indexes::table
        .filter(pg_indexes::indexname.eq("shared_name"))
        .select((pg_indexes::tablename, pg_indexes::schemaname.like("pg_temp%")))
        .order(pg_indexes::tablename)
        .load(connection)
        .expect("read pg_indexes")
}

/// [`postgres_shared_indexes`] on the replica.
fn sqlite_shared_indexes(connection: &mut SqliteConnection) -> Vec<(String, bool)> {
    use catalogue::sqlite_master;
    use temporary_catalogue::sqlite_master as temporary;
    let permanent: Vec<String> = sqlite_master::table
        .filter(sqlite_master::kind.eq("index"))
        .filter(sqlite_master::name.eq("shared_name"))
        .select(sqlite_master::tbl_name)
        .load(connection)
        .expect("read sqlite_master");
    let temporary: Vec<String> = temporary::table
        .filter(temporary::kind.eq("index"))
        .filter(temporary::name.eq("shared_name"))
        .select(temporary::tbl_name)
        .load(connection)
        .expect("read temp.sqlite_master");
    permanent
        .into_iter()
        .map(|table| (table, false))
        .chain(temporary.into_iter().map(|table| (table, true)))
        .collect()
}

/// Asserts the indexes `statements` leave named `shared_name` hang off the
/// same tables on PostgreSQL, on the connection creating the replica and on a
/// later one.
fn assert_shared_indexes_agree(statements: &str) {
    let source = format!(
        "CREATE TABLE lasting (id INTEGER, tag INTEGER);
         CREATE TEMP TABLE passing (id INTEGER, tag INTEGER);
         {statements}"
    );
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), &source)
        .unwrap_or_else(|error| panic!("PostgreSQL refused {source}: {error}"));
    let expected = postgres_shared_indexes(postgres.connection());

    let script = replay::script(&source);
    let files = tempfile::TempDir::new().expect("files");
    {
        let mut creating = replay::open(&files);
        replay::run(&mut creating, script.iter());
        assert_eq!(sqlite_shared_indexes(&mut creating), expected, "{source}");
    }
    let mut reopened = replay::open(&files);
    replay::run(&mut reopened, script.connect().expect("connection program"));
    assert_eq!(sqlite_shared_indexes(&mut reopened), expected, "reopened, {source}");
}

/// An index lives in its table's schema, so a permanent and a temporary one
/// may share a name, and a bare `DROP INDEX` drops the temporary one first.
#[test]
fn indexes_sharing_a_name_live_with_their_tables() {
    const PERMANENT: &str = "CREATE UNIQUE INDEX shared_name ON lasting(id);";
    const TEMPORARY: &str = "CREATE UNIQUE INDEX shared_name ON passing(tag);";
    for (first, second) in [(PERMANENT, TEMPORARY), (TEMPORARY, PERMANENT)] {
        for drops in [
            "",
            "DROP INDEX public.shared_name;",
            "DROP INDEX pg_temp.shared_name;",
            "DROP INDEX shared_name;",
            "DROP INDEX shared_name; DROP INDEX shared_name;",
            "DROP INDEX public.shared_name; DROP INDEX shared_name;",
        ] {
            assert_shared_indexes_agree(&format!("{first} {second} {drops}"));
        }
    }
}

/// An index and a table of another schema may share a name.
#[test]
fn an_index_shares_its_name_with_a_table_of_another_schema() {
    for statements in [
        "CREATE TEMP TABLE shared_name (id INTEGER);
         CREATE INDEX shared_name ON lasting(id);
         CREATE INDEX other ON shared_name(id);",
        "CREATE TABLE shared_name (id INTEGER);
         CREATE INDEX shared_name ON passing(id);
         CREATE INDEX other ON public.shared_name(id);",
    ] {
        assert_shared_indexes_agree(statements);
    }
}
