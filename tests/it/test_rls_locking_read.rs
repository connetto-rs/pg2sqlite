//! A locking read, `SELECT ... FOR UPDATE` and its siblings, of a table with
//! row-level security reads the rows the `SELECT` policies and the `USING`
//! clauses of the `UPDATE` policies both admit. Every expected answer below is
//! PostgreSQL 18's for the same schema, rows and statement.

use diesel::{prelude::*, sql_types::Integer};
use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};

use crate::helpers::{
    acting::ActingAs, catalogs::BothCatalogs, deployment::deployment, establish_connection,
};

mod schema {
    diesel::table! {
        /// The backing table of `docs`, seeded past its policies.
        docs_rls (id) {
            id -> Integer,
            owner_id -> Integer,
            dept -> Text,
        }
    }

    diesel::table! {
        other (id) {
            id -> Integer,
            doc -> Integer,
        }
    }
}

use schema::{docs_rls, other};

const SCHEMA: &str = "
    CREATE TABLE docs (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL, dept TEXT NOT NULL);
    ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
    CREATE POLICY ins ON docs FOR INSERT WITH CHECK (true);
    CREATE POLICY sel ON docs FOR SELECT USING (owner_id = 7 OR dept = 'eng');
    CREATE POLICY upd ON docs FOR UPDATE USING (dept = 'eng');
    CREATE TABLE other (id INTEGER PRIMARY KEY, doc INTEGER NOT NULL);
    CREATE VIEW invoker_docs WITH (security_invoker = true) AS SELECT id, dept FROM docs;
    CREATE VIEW nested_docs WITH (security_invoker = true) AS
        SELECT id FROM (SELECT id, dept FROM docs) AS d;
    CREATE VIEW fenced_docs WITH (security_invoker = true, security_barrier = true) AS
        SELECT id, owner_id FROM docs WHERE EXISTS (SELECT 1 FROM other WHERE other.doc = docs.id);
";

#[derive(QueryableByName)]
struct Id {
    #[diesel(sql_type = Integer)]
    id: i32,
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

/// The replica of `schema` with `docs` holding rows 1 to 4 and `other`
/// pointing at rows 1 and 3, and the translation of `statement` against it.
fn replica(
    schema: &str,
    statement: &str,
    options: &Pg2SqliteOptions,
) -> (SqliteConnection, String) {
    let mut emitted = BothCatalogs::default()
        .sql(&format!("{schema}{statement}"))
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec();
    let probe = emitted.pop().expect("the statement translates to SQL");
    let mut connection = establish_connection();
    // The emitted DDL is the artifact under test, which no typed query states.
    for ddl in &emitted {
        diesel::sql_query(ddl).execute(&mut connection).expect("apply the emitted schema");
    }
    diesel::insert_into(docs_rls::table)
        .values([(1, 7, "eng"), (2, 9, "eng"), (3, 7, "sales"), (4, 9, "sales")].map(
            |(id, owner_id, dept)| {
                (docs_rls::id.eq(id), docs_rls::owner_id.eq(owner_id), docs_rls::dept.eq(dept))
            },
        ))
        .execute(&mut connection)
        .expect("seed docs");
    diesel::insert_into(other::table)
        .values([(10, 1), (11, 3)].map(|(id, doc)| (other::id.eq(id), other::doc.eq(doc))))
        .execute(&mut connection)
        .expect("seed other");
    (connection, probe)
}

/// The ids the translation of `query` answers on the replica of [`SCHEMA`].
fn ids(query: &str) -> Vec<i32> {
    let (mut connection, probe) = replica(SCHEMA, query, &options());
    // The translated query is the artifact under test.
    diesel::sql_query(&probe)
        .load::<Id>(&mut connection)
        .unwrap_or_else(|error| panic!("{probe}: {error}"))
        .into_iter()
        .map(|row| row.id)
        .collect()
}

#[test]
fn every_locking_strength_applies_the_update_policies_too() {
    for lock in ["FOR UPDATE", "FOR NO KEY UPDATE", "FOR SHARE", "FOR KEY SHARE"] {
        assert_eq!(ids(&format!("SELECT id FROM docs ORDER BY id {lock}")), [1, 2], "{lock}");
    }
}

#[test]
fn lock_scope_follows_relation_and_query_boundaries() {
    for (name, query, expected) in [
        (
            "join",
            "SELECT d.id FROM docs d JOIN other o ON o.doc = d.id ORDER BY d.id FOR UPDATE",
            &[1][..],
        ),
        (
            "other table",
            "SELECT d.id FROM docs d JOIN other o ON o.doc = d.id ORDER BY d.id FOR UPDATE OF o",
            &[1, 3][..],
        ),
        ("alias", "SELECT id FROM docs AS d ORDER BY id FOR UPDATE OF d", &[1, 2][..]),
        (
            "from subquery",
            "SELECT id FROM (SELECT id FROM docs) AS x ORDER BY id FOR UPDATE",
            &[1, 2][..],
        ),
        (
            "named from subquery",
            "SELECT id FROM (SELECT id FROM docs) AS x ORDER BY id FOR UPDATE OF x",
            &[1, 2][..],
        ),
        (
            "expression subquery",
            "SELECT o.doc AS id FROM other o WHERE o.doc IN (SELECT id FROM docs) ORDER BY o.doc FOR UPDATE",
            &[1, 3][..],
        ),
        (
            "with item",
            "WITH c AS (SELECT id FROM docs) SELECT id FROM c ORDER BY id FOR UPDATE",
            &[1, 2, 3][..],
        ),
    ] {
        assert_eq!(ids(query), expected, "{name}");
    }
}

#[test]
#[ignore = "the server catalog keeps the output aliases a view column list stores until P-VIEWCOLUMNALIASES (D293) passes the stored view body through sqlparser-expr-eval's view column alias rewrite"]
fn a_lock_completes_a_partial_view_alias_with_quoted_columns() {
    let schema = format!(
        "{SCHEMA}
         CREATE VIEW named_docs (identifier, \"Department\") WITH (security_invoker = true)
         AS SELECT id, dept FROM docs;"
    );
    let (mut connection, probe) = replica(
        &schema,
        "SELECT renamed AS id FROM named_docs AS named (renamed)
         WHERE named.\"Department\" = 'eng' ORDER BY renamed FOR UPDATE",
        &options(),
    );
    assert!(probe.contains("(renamed, \"Department\")"), "{probe}");
    // The emitted query is the artifact under test.
    let rows = diesel::sql_query(&probe)
        .load::<Id>(&mut connection)
        .expect("the locked view reads")
        .into_iter()
        .map(|row| row.id)
        .collect::<Vec<_>>();
    assert_eq!(rows, [1, 2]);
}

/// Row 2 passes both policies of a lock, so only the view's condition keeps
/// it from the caller's `abs`, which overflows on its owner.
#[test]
fn a_lock_through_a_security_barrier_view_tests_the_view_condition_first() {
    let query = "SELECT id FROM fenced_docs
                 WHERE abs(-9223372036854775807 - (owner_id - 8)) > 0 ORDER BY id";
    assert_eq!(ids(query), [1, 3]);
    assert_eq!(ids(&format!("{query} FOR UPDATE")), [1]);
    assert_eq!(
        ids("SELECT x AS id FROM fenced_docs AS f (x, o)
             WHERE abs(-9223372036854775807 - (o - 8)) > 0 ORDER BY x FOR UPDATE"),
        [1]
    );
}

#[test]
fn a_lock_needs_the_update_privilege() {
    let options = options().with_deployment(deployment(["reader"], [])).acting_as("reader");
    let script = |grant: &str| {
        format!("CREATE ROLE reader; {SCHEMA} {grant} SELECT id FROM docs FOR SHARE;")
    };
    let refused = BothCatalogs::default()
        .sql(&script("GRANT SELECT ON docs TO reader;"))
        .expect("parse")
        .translate_to_sql(&options)
        .expect_err("a lock without UPDATE is refused");
    assert!(
        matches!(&refused, Error::Postgres { message, .. } if message == "permission denied for table docs"),
        "{refused}"
    );
    BothCatalogs::default()
        .sql(&script("GRANT SELECT, UPDATE ON docs TO reader;"))
        .expect("parse")
        .translate_to_sql(&options)
        .expect("a lock with UPDATE translates");
}
