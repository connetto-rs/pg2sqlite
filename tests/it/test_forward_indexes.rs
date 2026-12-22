//! Tests for forward index translation covering FTS and other index types
//! in `src/impls/translator_impls/create_index.rs`.

use helpers::translate_default_statements as translate_result;
use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated_helper::run_translated_with;
use translate_helpers::translate_default as translate;

use crate::{
    helpers,
    helpers::{
        catalogs::BothCatalogs, run_translated as run_translated_helper,
        translate as translate_helpers,
    },
};

/// Executes all statements emitted by translating `sql` against real in-memory
/// SQLite. Used after substring asserts to prove the translated output runs
/// without error.
fn execute_translated(sql: &str) {
    helpers::execute_all(sql, &Pg2SqliteOptions::default());
}

#[test]
fn index_if_not_exists() {
    let sql = "
        CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
        CREATE INDEX IF NOT EXISTS idx_name ON users (name);
    ";
    let output = translate(sql);
    assert!(output.contains("IF NOT EXISTS"), "Expected IF NOT EXISTS: {output}");
    execute_translated(sql);
}

#[test]
fn expression_index() {
    let sql = "
        CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
        CREATE INDEX idx_lower_name ON users ((lower(name)));
    ";
    let options = helpers::case_fold_functions::with_functions(Pg2SqliteOptions::default());
    let output = helpers::translate_sql(sql, &options).expect("translates");
    assert!(output.contains("pg_lower(name)"), "Expected output: {output}");
    helpers::execute_all(sql, &options);
}

enum Expectation {
    Output { present: &'static str, absent: Option<&'static str>, uppercase: bool },
    Rows(&'static [&'static str]),
    OrderedRows { query: &'static str, expected: &'static [&'static str] },
}

/// Checks one index clause case against what its translation does.
fn check_index_case(name: &str, input: &str, expected: &Expectation) {
    match expected {
        Expectation::Output { present, absent, uppercase } => {
            let output = translate(input);
            let uppercase_output;
            let checked = if *uppercase {
                uppercase_output = output.to_uppercase();
                uppercase_output.as_str()
            } else {
                output.as_str()
            };
            if !present.is_empty() {
                assert!(checked.contains(*present), "{name} {output}");
            }
            if let Some(absent) = absent {
                assert!(!checked.contains(*absent), "{name} {output}");
            }
            execute_translated(input);
        }
        Expectation::Rows(expected) => {
            let rows = run_translated_with(input, &Pg2SqliteOptions::default());
            assert_eq!(
                rows,
                expected.iter().map(|value| Some((*value).to_owned())).collect::<Vec<_>>(),
                "{name}"
            );
        }
        Expectation::OrderedRows { query, expected } => {
            let rows = run_translated_with(query, &Pg2SqliteOptions::default());
            assert_eq!(
                rows,
                expected.iter().map(|value| Some((*value).to_owned())).collect::<Vec<_>>(),
                "{name}"
            );
            let output = translate(input);
            assert!(output.to_uppercase().contains("DESC"), "{name} {output}");
        }
    }
}

#[test]
fn index_clauses_preserve_executable_keys_and_ordering() {
    for (name, input, expected) in &[
        (
            "btree",
            "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         CREATE INDEX idx_name ON users USING BTREE (name);",
            Expectation::Output { present: "idx_name", absent: Some("USING"), uppercase: false },
        ),
        (
            "only",
            "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         CREATE INDEX idx_users_name ON ONLY users (name);",
            Expectation::Output {
                present: "CREATE INDEX idx_users_name ON users",
                absent: None,
                uppercase: false,
            },
        ),
        (
            "concurrently",
            "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         CREATE INDEX CONCURRENTLY idx_name ON users (name);",
            Expectation::Output {
                present: "idx_name",
                absent: Some("CONCURRENTLY"),
                uppercase: false,
            },
        ),
        (
            "include",
            "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
         CREATE INDEX idx_name ON users (name) INCLUDE (age);",
            Expectation::Output { present: "idx_name", absent: Some("INCLUDE"), uppercase: false },
        ),
        (
            "nulls distinct",
            "CREATE TABLE t (id INT PRIMARY KEY, s TEXT);
         CREATE UNIQUE INDEX i ON t (s) NULLS DISTINCT;",
            Expectation::Output { present: "", absent: Some("NULLS"), uppercase: true },
        ),
        (
            "null ordering",
            "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         CREATE INDEX i ON t (n DESC NULLS LAST);",
            Expectation::OrderedRows {
                query: "CREATE TABLE t (id INT PRIMARY KEY, n INT);
                     CREATE INDEX i ON t (n DESC NULLS LAST);
                     INSERT INTO t VALUES (1, 5), (2, NULL);
                     SELECT count(*) FROM t;",
                expected: &["2"],
            },
        ),
        (
            "operator class",
            "CREATE TABLE t (id INT PRIMARY KEY, s TEXT);
         CREATE UNIQUE INDEX i ON t (s text_pattern_ops);
         INSERT INTO t VALUES (1, 'a'), (2, 'A');
         SELECT count(*) FROM t;",
            Expectation::Rows(&["2"]),
        ),
    ] {
        let outcome = std::panic::catch_unwind(|| check_index_case(name, input, expected));
        if let Err(failure) = outcome {
            panic!("{name} {failure:?}");
        }
    }
}

#[test]
fn gin_index_without_to_tsvector_causes_error() {
    let sql = "
        CREATE TABLE documents (id SERIAL PRIMARY KEY, search TSVECTOR);
        CREATE INDEX idx_search ON documents USING GIN (search);
    ";
    let result = translate_result(sql);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.contains("to_tsvector"), "Error should mention to_tsvector: {}", err);
}

mod keyed {
    diesel::table! {
        t (id) {
            id -> Integer,
            s -> Nullable<Text>,
            live -> Integer,
        }
    }
}

const KEYED_TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT, live INT NOT NULL);";

/// Inserts one row into `t` of the translated schema.
fn insert_keyed(
    connection: &mut diesel::SqliteConnection,
    id: i32,
    s: Option<&str>,
    live: i32,
) -> diesel::QueryResult<usize> {
    use diesel::prelude::*;
    diesel::insert_into(keyed::t::table)
        .values((keyed::t::id.eq(id), keyed::t::s.eq(s), keyed::t::live.eq(live)))
        .execute(connection)
}

fn is_unique_violation(result: &diesel::QueryResult<usize>) -> bool {
    matches!(
        result,
        Err(diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            _
        ))
    )
}

/// A repeated NULL key is a unique violation, among predicate rows only.
#[test]
fn unique_index_nulls_not_distinct_refuses_a_repeated_null() {
    let mut connection = helpers::apply_translated_ddl(
        &format!("{KEYED_TABLE} CREATE UNIQUE INDEX i ON t (s) NULLS NOT DISTINCT WHERE live = 1;"),
        &Pg2SqliteOptions::default(),
    );
    insert_keyed(&mut connection, 1, None, 1).expect("the first NULL key is accepted");
    insert_keyed(&mut connection, 2, None, 0).expect("a NULL outside the predicate is accepted");
    let repeated = insert_keyed(&mut connection, 3, None, 1);
    assert!(is_unique_violation(&repeated), "a repeated NULL key must collide: {repeated:?}");
}

/// An unnamed index enforces the rule, and `DROP INDEX` under the name
/// PostgreSQL gives it lifts the rule with its companion.
#[test]
fn unnamed_unique_index_nulls_not_distinct_follows_its_postgresql_name() {
    let create = format!("{KEYED_TABLE} CREATE UNIQUE INDEX ON t (s) NULLS NOT DISTINCT;");
    let options = Pg2SqliteOptions::default();

    let mut created = helpers::apply_translated_ddl(&create, &options);
    insert_keyed(&mut created, 1, None, 1).expect("the first NULL key is accepted");
    let repeated = insert_keyed(&mut created, 2, None, 1);
    assert!(is_unique_violation(&repeated), "a repeated NULL key must collide: {repeated:?}");

    let mut dropped =
        helpers::apply_translated_ddl(&format!("{create} DROP INDEX t_s_idx;"), &options);
    insert_keyed(&mut dropped, 1, None, 1).expect("the first NULL key is accepted");
    insert_keyed(&mut dropped, 2, None, 1).expect("the index no longer collides NULLs");
}

/// An index whose PostgreSQL name cannot be predicted is refused rather than
/// emitted without one.
#[test]
fn unnamed_index_without_a_predictable_name_is_refused() {
    let error = helpers::translate_default_statements_parserdb(&format!(
        "{KEYED_TABLE} CREATE INDEX ON t (((s || 'x')::nvarchar));"
    ))
    .expect_err("an index SQLite would reject must be refused");
    assert!(error.contains("Name the index"), "expected the error to ask for a name: {error}");
}

/// Dropping it is reported, since the index then serves fewer orderings than
/// the one PostgreSQL would have built.
#[test]
fn dropping_an_index_nulls_qualifier_warns() {
    let warnings = BothCatalogs::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, n INT);
              CREATE INDEX i ON t (n DESC NULLS LAST);",
        )
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate")
        .warnings;

    assert!(
        warnings.iter().any(|warning| {
            matches!(
                warning,
                pg2sqlite::warnings::TranslationWarning::LossyDrop { construct, .. }
                    if *construct == "NULLS FIRST/LAST"
            )
        }),
        "expected a LossyDrop naming the qualifier, got {warnings:?}"
    );
}

/// An index without the qualifier loses nothing, so it must not warn. Guards
/// the warning from firing on every index.
#[test]
fn an_ordinary_index_does_not_warn() {
    let warnings = BothCatalogs::default()
        .sql(
            "CREATE TABLE t (id INT PRIMARY KEY, n INT);
              CREATE INDEX i ON t (n DESC);",
        )
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate")
        .warnings;

    assert!(warnings.is_empty(), "an ordinary index has nothing to report: {warnings:?}");
}

/// Applies `index` to `t (id, a, x)`, with row security when `secured`, and
/// answers whether each of `rows` is accepted in turn.
fn qualified_index_accepts(
    index: &str,
    secured: bool,
    rows: &[(i32, i32, Option<i32>)],
) -> Vec<bool> {
    use diesel::RunQueryDsl;

    let security = if secured {
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY anyone ON t USING (true) WITH CHECK (true);"
    } else {
        ""
    };
    let mut connection = helpers::apply_translated_ddl(
        &format!("CREATE TABLE t (id INT PRIMARY KEY, a INT, x INT); {security} {index}"),
        &Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
    );
    rows.iter()
        .map(|(id, a, x)| {
            let x = x.map_or_else(|| "NULL".to_owned(), |x| x.to_string());
            diesel::sql_query(format!("INSERT INTO t (id, a, x) VALUES ({id}, {a}, {x})"))
                .execute(&mut connection)
                .is_ok()
        })
        .collect()
}

/// SQLite refuses a qualified column in an index expression.
#[test]
fn an_index_expression_qualifying_its_column_holds() {
    let rows = [(1, 1, None), (2, 1, None), (3, 2, None)];
    for secured in [false, true] {
        assert_eq!(
            qualified_index_accepts("CREATE UNIQUE INDEX t_next ON t ((t.a + 1));", secured, &rows),
            [true, false, true],
            "secured: {secured}"
        );
    }
}

/// A secured table's index lands on its backing table, where the table's own
/// name names nothing.
#[test]
fn a_partial_index_qualifying_its_column_holds_on_a_secured_table() {
    let rows = [(1, 1, Some(1)), (2, 1, Some(2)), (3, 1, None)];
    for secured in [false, true] {
        assert_eq!(
            qualified_index_accepts(
                "CREATE UNIQUE INDEX t_a ON t (a) WHERE t.x IS NOT NULL;",
                secured,
                &rows
            ),
            [true, false, true],
            "secured: {secured}"
        );
    }
}
