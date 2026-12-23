//! Parity for columns of an enum type: the labels a column admits, the
//! declaration order every comparison, sort and extremum follows, and the
//! label a read returns.
//!
//! The probes are PostgreSQL text the translator reads and SQLite text it
//! writes, so both sides run through `sql_query`. Binds are untyped, since a
//! diesel `Text` bind is a `text` parameter to PostgreSQL, which has no
//! operator against an enum.

use diesel::{
    prelude::*,
    sql_types::{Nullable, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite::prelude::{ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

/// Two enums whose text order differs from their declaration order, a
/// composite key reaching an enum column, a CHECK and a generated column
/// comparing by declaration order, and a partial unique index filtered by a
/// label.
const SOURCE: &str = "
CREATE TYPE role AS ENUM ('reader', 'writer', 'admin');
CREATE TYPE kind AS ENUM ('organization', 'folder', 'project');
CREATE TABLE resources (id INTEGER PRIMARY KEY, kind kind NOT NULL, UNIQUE (id, kind));
CREATE TABLE grants (
    id INTEGER PRIMARY KEY,
    resource_id INTEGER NOT NULL,
    resource_kind kind NOT NULL CHECK (resource_kind IN ('folder', 'project')),
    role role NOT NULL,
    max_role role,
    shareable BOOLEAN GENERATED ALWAYS AS (role < 'admin') STORED,
    FOREIGN KEY (resource_id, resource_kind) REFERENCES resources (id, kind),
    CHECK (resource_kind = 'folder' OR role < 'admin')
);
CREATE UNIQUE INDEX one_admin_per_resource ON grants (resource_id) WHERE role = 'admin';
INSERT INTO resources (id, kind) VALUES (1, 'folder'), (2, 'project'), (3, 'organization');
INSERT INTO grants (id, resource_id, resource_kind, role, max_role) VALUES
    (1, 1, 'folder', 'admin', 'admin'),
    (2, 1, 'folder', 'reader', 'writer'),
    (3, 2, 'project', 'writer', NULL),
    (4, 2, 'project', 'reader', 'admin'),
    (5, 1, 'folder', 'writer', 'reader');
";

/// One text column of a probe's row.
#[derive(QueryableByName)]
struct Cell {
    #[diesel(sql_type = Nullable<Text>)]
    v: Option<String>,
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json)
}

/// The same source applied to both engines, and the schema the SQLite side
/// translates later statements against.
struct Replicas {
    postgres: postgres_harness::ServerDatabase,
    sqlite: SqliteConnection,
    schema: ParserDB,
}

impl Replicas {
    fn new(source: &str) -> Self {
        let mut postgres = postgres_harness::fresh_database();
        postgres_harness::apply(postgres.connection(), source)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the source: {error}"));
        let parsed = Pg2Sqlite::default().sql(source).expect("parse");
        let mut sqlite = establish_connection();
        // The translator's own output, which no typed query builder expresses.
        for statement in parsed.translate(&options()).expect("translate").into_vec() {
            diesel::sql_query(statement.to_string())
                .execute(&mut sqlite)
                .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
        }
        let schema = parsed.build_schema().expect("schema");
        Self { postgres, sqlite, schema }
    }

    /// The SQLite statement one PostgreSQL statement translates to.
    fn translated(&self, statement: &str) -> Result<String, pg2sqlite::errors::Error> {
        let translated = Pg2Sqlite::default()
            .sql(statement)?
            .translate_with_schema(&self.schema, &options())?
            .into_vec();
        Ok(translated.last().expect("one statement").to_string())
    }

    /// Runs `probe`, whose one column is `v`, on both engines with `bound`
    /// as its text parameters, and asserts they answer the same rows.
    fn assert_same_rows(&mut self, probe: &str, bound: &[&str]) -> Vec<Option<String>> {
        let postgres = bound
            .iter()
            .fold(diesel::sql_query(probe).into_boxed(), |query, value| {
                query.bind::<Text, _>(value.to_string())
            })
            .load::<Cell>(self.postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {probe}: {error}"));
        let translated = self
            .translated(probe)
            .unwrap_or_else(|error| panic!("translating {probe} failed: {error}"));
        let sqlite = bound
            .iter()
            .fold(diesel::sql_query(&translated).into_boxed(), |query, value| {
                query.bind::<Text, _>(value.to_string())
            })
            .load::<Cell>(&mut self.sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {translated}: {error}"));
        let postgres: Vec<_> = postgres.into_iter().map(|cell| cell.v).collect();
        let sqlite: Vec<_> = sqlite.into_iter().map(|cell| cell.v).collect();
        assert_eq!(sqlite, postgres, "{probe}\ntranslated: {translated}");
        postgres
    }

    /// Asserts PostgreSQL rejects `statement` and the translator refuses it.
    fn assert_refused(&mut self, statement: &str) {
        let postgres = diesel::sql_query(statement).execute(self.postgres.connection());
        assert!(postgres.is_err(), "PostgreSQL ran {statement}");
        let translated = self.translated(statement);
        assert!(translated.is_err(), "{statement} translated to {translated:?}");
    }

    /// Runs the write `statement` on both engines and asserts both accept it
    /// or both refuse it, the translator's refusal counting as a refusal.
    fn assert_same_write(&mut self, statement: &str, accepted: bool) {
        let postgres = diesel::sql_query(statement).execute(self.postgres.connection());
        let sqlite = self.translated(statement).map(|translated| {
            let executed = diesel::sql_query(&translated).execute(&mut self.sqlite);
            (translated, executed)
        });
        let sqlite_accepted = matches!(&sqlite, Ok((_, Ok(_))));
        assert_eq!(
            (postgres.is_ok(), sqlite_accepted),
            (accepted, accepted),
            "{statement}\nPostgreSQL: {postgres:?}\nSQLite: {sqlite:?}"
        );
    }
}

fn labels(rows: &[&str]) -> Vec<Option<String>> {
    rows.iter().map(|row| Some((*row).to_string())).collect()
}

/// Dropping an unused enum leaves unrelated stored rows intact.
#[test]
fn dropping_an_unused_type_keeps_the_rows() {
    let mut replicas = Replicas::new(
        "CREATE TYPE unused AS ENUM ('reader', 'admin');
         CREATE TABLE retained (id INTEGER PRIMARY KEY);
         INSERT INTO retained VALUES (7);
         DROP TYPE unused CASCADE;",
    );
    assert_eq!(
        replicas.assert_same_rows("SELECT id::text AS v FROM retained", &[]),
        labels(&["7"])
    );
}

#[test]
fn sorts_and_extremes_follow_declaration_order() {
    let mut replicas = Replicas::new(SOURCE);
    for (probe, expected) in [
        (
            "SELECT role AS v FROM grants ORDER BY role, id",
            &["reader", "reader", "writer", "writer", "admin"][..],
        ),
        (
            "SELECT role AS v FROM grants ORDER BY role DESC, id",
            &["admin", "writer", "writer", "reader", "reader"],
        ),
        (
            "SELECT role AS v FROM grants ORDER BY 1, id",
            &["reader", "reader", "writer", "writer", "admin"],
        ),
        (
            "SELECT r AS v FROM (SELECT role AS r, id FROM grants) AS s ORDER BY r DESC, id",
            &["admin", "writer", "writer", "reader", "reader"],
        ),
        (
            "SELECT v FROM (SELECT role AS v FROM grants WHERE id < 3 \
             UNION SELECT role FROM grants WHERE id >= 3) AS labels ORDER BY v",
            &["reader", "writer", "admin"],
        ),
        (
            "SELECT role AS v FROM grants WHERE id < 3 UNION SELECT role FROM grants WHERE id >= 3 \
             ORDER BY v DESC",
            &["admin", "writer", "reader"],
        ),
        (
            "SELECT role AS v FROM grants WHERE id < 3 UNION SELECT role FROM grants ORDER BY 1 \
             LIMIT 2",
            &["reader", "writer"],
        ),
        (
            "SELECT id::text AS v, role FROM grants WHERE id < 3 \
             UNION SELECT id::text, role FROM grants WHERE id > 3 ORDER BY v",
            &["1", "2", "4", "5"],
        ),
        (
            "SELECT DISTINCT ON (role) role AS v FROM grants ORDER BY role DESC, id",
            &["admin", "writer", "reader"],
        ),
        ("SELECT min(role) AS v FROM grants", &["reader"]),
        ("SELECT max(role) AS v FROM grants", &["admin"]),
        ("SELECT max(max_role) AS v FROM grants WHERE id > 1", &["admin"]),
        ("SELECT min(max_role) AS v FROM grants", &["reader"]),
        (
            "SELECT max(role) AS v FROM grants GROUP BY resource_id ORDER BY resource_id",
            &["admin", "writer"],
        ),
        (
            "SELECT max(role) OVER (PARTITION BY resource_id) AS v FROM grants ORDER BY id",
            &["admin", "admin", "writer", "writer", "admin"],
        ),
        (
            "SELECT (row_number() OVER (ORDER BY role, id))::text AS v FROM grants ORDER BY id",
            &["5", "1", "3", "2", "4"],
        ),
        (
            "SELECT string_agg(role::text, ',' ORDER BY role, id) AS v FROM grants",
            &["reader,reader,writer,writer,admin"],
        ),
    ] {
        assert_eq!(replicas.assert_same_rows(probe, &[]), labels(expected), "{probe}");
    }
    let greatest = replicas
        .assert_same_rows("SELECT greatest(role, max_role) AS v FROM grants ORDER BY id", &[]);
    assert_eq!(greatest, labels(&["admin", "writer", "writer", "admin", "writer"]));
    let least =
        replicas.assert_same_rows("SELECT least(role, max_role) AS v FROM grants ORDER BY id", &[]);
    assert_eq!(least, labels(&["admin", "reader", "writer", "reader", "reader"]));
    // The count keeps the grand-total branch to one row, which the empty
    // grouping set without an aggregate does not.
    let rolled_up = replicas.assert_same_rows(
        "SELECT role AS v, count(*) AS n FROM grants GROUP BY ROLLUP (role) ORDER BY v",
        &[],
    );
    assert_eq!(rolled_up, [labels(&["reader", "writer", "admin"]), vec![None]].concat());
}

#[test]
fn casts_ranges_and_generated_columns_read_labels() {
    let mut replicas = Replicas::new(SOURCE);
    for (probe, expected) in [
        ("SELECT 'writer'::role AS v", &["writer"][..]),
        ("SELECT CAST(NULL AS role) AS v", &[][..]),
        (
            "SELECT CAST(column1 AS role) AS v FROM (VALUES ('admin'), ('reader')) AS given \
             ORDER BY 1",
            &["reader", "admin"],
        ),
        (
            "SELECT x AS v FROM unnest(enum_range(NULL::role)) AS allowed(x)",
            &["reader", "writer", "admin"],
        ),
        (
            "SELECT x AS v FROM unnest(enum_range(NULL::role)) AS allowed(x) ORDER BY x DESC",
            &["admin", "writer", "reader"],
        ),
        (
            "SELECT column1 AS v FROM (VALUES ('writer'::role), ('reader'::role)) AS given \
             ORDER BY column1",
            &["reader", "writer"],
        ),
        (
            "SELECT x AS v FROM unnest(enum_range(NULL::role)) AS allowed(x) WHERE x <> 'admin' \
             UNION SELECT column1 FROM (VALUES ('admin'::role)) AS given ORDER BY v DESC",
            &["admin", "writer", "reader"],
        ),
        (
            "SELECT CASE WHEN shareable THEN 'yes' ELSE 'no' END AS v FROM grants ORDER BY id",
            &["no", "yes", "yes", "yes", "yes"],
        ),
    ] {
        let rows = replicas.assert_same_rows(probe, &[]);
        if expected.is_empty() {
            assert_eq!(rows, vec![None], "{probe}");
        } else {
            assert_eq!(rows, labels(expected), "{probe}");
        }
    }
}

/// A cast of a value that is no label raises on PostgreSQL and reads NULL on
/// SQLite, as every other failing cast does there.
#[test]
fn a_cast_of_an_undeclared_value_reads_null() {
    let mut replicas = Replicas::new(SOURCE);
    let probe = "SELECT CAST(column1 AS role) AS v FROM (VALUES ('owner')) AS given";
    assert!(diesel::sql_query(probe).load::<Cell>(replicas.postgres.connection()).is_err());
    let translated = replicas.translated(probe).expect("translate");
    let sqlite = diesel::sql_query(&translated)
        .load::<Cell>(&mut replicas.sqlite)
        .unwrap_or_else(|error| panic!("SQLite refused {translated}: {error}"));
    assert_eq!(sqlite.into_iter().map(|cell| cell.v).collect::<Vec<_>>(), vec![None]);
}

/// Invalid enum comparisons and labels are refused before execution.
#[test]
fn statements_postgresql_rejects_are_refused() {
    let mut replicas = Replicas::new(SOURCE);
    for statement in [
        "SELECT id FROM grants WHERE role = 'owner'",
        "SELECT id FROM grants WHERE role >= 'owner'",
        "SELECT id FROM grants WHERE role IN ('reader', 'owner')",
        "SELECT 'owner'::role",
        "SELECT id FROM grants WHERE role = resource_kind",
        "SELECT id FROM grants WHERE role < resource_kind",
    ] {
        replicas.assert_refused(statement);
    }
    for (statement, problem) in [
        ("SELECT enum_range(1)", "enum_range"),
        ("SELECT role < missing_enum_value() FROM grants", "missing_enum_value"),
        (
            "SELECT id FROM grants WHERE role < 'folder'::kind",
            "operator does not exist: role < kind",
        ),
        ("VALUES ('owner'::role) ORDER BY 1", "invalid input value for enum role"),
        (
            "SELECT role FROM too.many.schema.parts UNION ALL SELECT role FROM grants ORDER BY 1",
            "too.many.schema.parts",
        ),
    ] {
        replicas.assert_refused(statement);
        let error = replicas.translated(statement).expect_err(problem);
        assert!(error.to_string().contains(problem), "{statement}\n{error}");
    }
}

/// Orderings whose sort SQLite would run on the stored text are refused
/// rather than answered in text order.
#[test]
fn orderings_sqlite_cannot_key_are_refused() {
    let replicas = Replicas::new(SOURCE);
    for (statement, problem) in [
        ("SELECT id FROM grants WHERE role > ANY (ARRAY['reader'::role])", "ANY"),
        ("SELECT id FROM grants WHERE (role, id) > ('reader', 1)", "row values"),
        ("SELECT enum_range('reader'::role, 'admin'::role)", "two bounds"),
        (
            "SELECT (SELECT * FROM (SELECT role FROM grants LIMIT 1) AS chosen) UNION ALL SELECT role FROM grants ORDER BY 1",
            "unnamed",
        ),
        (
            "SELECT role, count(*) FROM grants GROUP BY ROLLUP(role) ORDER BY role, count(*) + 1",
            "expression",
        ),
        (
            "SELECT * FROM unknown_relation UNION ALL SELECT * FROM unknown_relation ORDER BY 1",
            "columns a * hides",
        ),
        (
            "SELECT *, CASE WHEN id = 1 THEN role ELSE max_role END FROM grants UNION ALL SELECT *, role FROM grants ORDER BY 4",
            "Alias the column or list the columns",
        ),
    ] {
        let error = replicas.translated(statement).expect_err(statement);
        assert!(error.to_string().contains(problem), "{statement}\n{error}");
    }
    let error = replicas.translated("SELECT CURRENT_DATE").expect_err("deployment required");
    assert!(error.to_string().contains("with_deployment"), "{error}");
    let error = replicas
        .translated("SELECT role < 'admin'::unknown FROM grants")
        .expect_err("unsupported pseudo-type")
        .to_string();
    assert!(error.contains("unknown has no SQLite equivalent"), "{error}");
    assert!(!error.contains("operator does not exist"), "{error}");
}

/// `ADD VALUE` places a label before or after another, and every column of
/// the type admits it and orders by the final declaration.
#[test]
fn added_values_take_their_declared_place() {
    let mut replicas = Replicas::new(
        "CREATE TYPE level AS ENUM ('low', 'high');
         CREATE TABLE readings (id INTEGER PRIMARY KEY, level level NOT NULL);
         ALTER TYPE level ADD VALUE 'medium' BEFORE 'high';
         ALTER TYPE level ADD VALUE 'extreme' AFTER 'high';",
    );
    replicas.assert_same_write(
        "INSERT INTO readings (id, level) VALUES (1, 'extreme'), (2, 'low'), (3, 'high'), (4, 'medium')",
        true,
    );
    let sorted = replicas.assert_same_rows("SELECT level AS v FROM readings ORDER BY level", &[]);
    assert_eq!(sorted, labels(&["low", "medium", "high", "extreme"]));
    let above = replicas.assert_same_rows(
        "SELECT level AS v FROM readings WHERE level > 'medium' ORDER BY level",
        &[],
    );
    assert_eq!(above, labels(&["high", "extreme"]));
}

/// Dropping a type a column uses is refused, naming the column PostgreSQL's
/// `CASCADE` drops.
#[test]
fn dropping_a_type_a_column_uses_is_refused() {
    let cascade = BothCatalogs::default()
        .sql(
            "CREATE TYPE level AS ENUM ('low', 'high');
             CREATE TABLE readings (id INTEGER PRIMARY KEY, level level NOT NULL);
             DROP TYPE level CASCADE;",
        )
        .expect("parse")
        .translate(&options())
        .expect_err("PostgreSQL drops readings.level");
    assert!(cascade.to_string().contains("readings.level"), "{cascade}");
}
