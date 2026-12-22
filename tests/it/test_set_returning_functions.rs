//! A PostgreSQL set-returning function used where a table goes,
//! `SELECT ... FROM f(...)`.
//!
//! SQLite has almost none of these. The translator used to refuse exactly one
//! name, `generate_series`, and copy every other function out with its name and
//! arguments intact, so `SELECT * FROM json_array_elements('[1,2]')` translated
//! successfully and SQLite answered `no such table: json_array_elements`. The
//! guard was inside out: it read as though functions in `FROM` were supported
//! apart from one, when the truth is the reverse.
//!
//! The JSON family is the part that has a translation rather than only a
//! refusal, because every member is a projection over SQLite's `json_each`. The
//! quoting split is the trap, measured on PostgreSQL 16 and SQLite 3.51.1 over
//! `'["a",1]'`:
//!
//! | PostgreSQL | answers | SQLite |
//! |---|---|---|
//! | `json_array_elements` | `"a"`, `1` | `json_quote(value)` |
//! | `json_array_elements_text` | `a`, `1` | `value` |
//!
//! So the json-returning variants need the requote and the `_text` variants
//! must not have it, which is the opposite of what the shorter expression
//! suggests. `json_quote` is also correct for a nested element: over
//! `'[{"a":1}]'` both databases answer `{"a":1}` rather than a doubly quoted
//! string, because SQLite tracks the JSON subtype through `json_each`.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

const FIXTURE: &str = "CREATE TABLE t (id INT PRIMARY KEY, payload JSONB);
     INSERT INTO t VALUES (1, '[10,20]');";

/// Runs `query` against the fixture and returns the first column of every row.
fn rows(query: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!("{FIXTURE} {query};"),
        &crate::helpers::case_fold_functions::with_functions(
            crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
        ),
    )
}

fn refuse(query: &str) -> String {
    BothCatalogs::default()
        .sql(&format!("{FIXTURE} {query};"))
        .expect("parse")
        .translate(&crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect_err("this function has no SQLite table-valued form")
        .to_string()
}

fn refuse_parserdb(query: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{FIXTURE} {query};"))
        .expect("parse")
        .translate(&crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect_err("this function has no SQLite table-valued form")
        .to_string()
}

fn texts(values: &[&str]) -> Vec<Option<String>> {
    values.iter().map(|value| Some((*value).to_string())).collect()
}

/// A view reads the columns of a declared function called in `FROM`, whether
/// the function returns a `TABLE` or declares output arguments, through a
/// derived table too.
#[test]
fn a_view_reads_the_columns_of_a_declared_function() {
    let functions = "
        CREATE TABLE items (id INT PRIMARY KEY, flag BOOLEAN, doc JSONB);
        CREATE FUNCTION rows_of() RETURNS TABLE (id INT, flag BOOLEAN, doc JSONB)
        LANGUAGE sql STABLE AS $$ SELECT id, flag, doc FROM items $$;
        CREATE FUNCTION pair_of(OUT id INT, OUT flag BOOLEAN)
        LANGUAGE sql STABLE AS $$ SELECT 1, true $$;";
    let options = crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_user_defined_functions(["rows_of", "pair_of"]);
    for (view, expected) in [
        (
            "CREATE VIEW v AS SELECT r.id, r.doc ->> 'a' AS a FROM rows_of() AS r WHERE r.flag",
            "CREATE VIEW v AS SELECT r.id AS id, pg_jsonb_text(r.doc -> '$.\"a\"') AS a \
             FROM rows_of() AS r WHERE r.flag",
        ),
        (
            "CREATE VIEW v AS SELECT x.flag FROM (SELECT p.flag FROM pair_of() AS p) AS x \
             WHERE x.flag",
            "CREATE VIEW v AS SELECT x.flag AS flag FROM (SELECT p.flag AS flag FROM pair_of() AS p) AS x \
             WHERE x.flag",
        ),
    ] {
        let translated = BothCatalogs::default()
            .sql(&format!("{functions}{view};"))
            .expect("parse")
            .translate_to_sql(&options)
            .expect("a declared function's columns translate")
            .into_vec();
        let emitted = translated.iter().find(|statement| statement.starts_with("CREATE VIEW"));
        assert_eq!(emitted.map(String::as_str), Some(expected), "{view}");
    }
}

/// PostgreSQL's `json_each` exposes exactly `key` and `value`. SQLite's exposes
/// eight columns, so a passthrough silently widened the row: accepted by
/// SQLite, wrong against the source.
///
/// Proven by inserting the result into a two column table, which fails outright
/// if the relation carries more, rather than by reading columns by name, which
/// would ignore the extra ones and pass.
#[test]
fn each_exposes_only_key_and_value() {
    assert_eq!(
        run_translated_with(
            &format!(
                "{FIXTURE}
                 CREATE TABLE pairs (k TEXT, v TEXT);
                 INSERT INTO pairs SELECT * FROM json_each('{{\"a\":1}}');
                 SELECT k || '=' || v FROM pairs;"
            ),
            &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
        ),
        vec![Some("a=1".to_string())]
    );
}

/// PostgreSQL resolves a name that no column answers as the row of the
/// relation it names, and the row of a one-column function is its value. So a
/// bare alias reads the element, measured on PostgreSQL 18.6 for every query
/// here. The membership test answers `t` there and `1` in SQLite.
#[test]
fn a_bare_alias_reads_the_value_of_a_one_column_function() {
    for (query, expected) in [
        ("SELECT e FROM jsonb_array_elements_text('[\"a\",\"b\"]'::jsonb) AS e", &["a", "b"][..]),
        ("SELECT e FROM json_array_elements_text('[\"a\",\"b\"]'::json) AS e", &["a", "b"]),
        ("SELECT e FROM jsonb_array_elements('[1,2]'::jsonb) AS e", &["1", "2"]),
        ("SELECT e FROM json_array_elements('[1,\"x\"]') AS e", &["1", "\"x\""]),
        ("SELECT e FROM json_object_keys('{\"a\":1}'::json) AS e", &["a"]),
        ("SELECT e FROM jsonb_object_keys('{\"b\":1,\"a\":2}'::jsonb) AS e", &["a", "b"]),
        (
            "SELECT 'a' IN (SELECT e FROM jsonb_array_elements_text('[\"a\",\"b\"]'::jsonb) AS e)",
            &["1"],
        ),
        ("SELECT E FROM jsonb_array_elements_text('[\"a\"]'::jsonb) AS e", &["a"]),
        (
            "SELECT jsonb_array_elements_text FROM jsonb_array_elements_text('[\"a\"]'::jsonb)",
            &["a"],
        ),
        ("SELECT r FROM jsonb_array_elements_text('[\"a\",\"b\"]'::jsonb) AS r(e)", &["a", "b"]),
        ("SELECT e FROM jsonb_array_elements_text('[\"a\",\"b\"]'::jsonb) AS r(e)", &["a", "b"]),
    ] {
        assert_eq!(rows(query), texts(expected), "{query}");
    }
}

/// A column of that name wins over the whole row, at the same level and at an
/// enclosing one, as in PostgreSQL 18.6.
#[test]
fn a_column_named_like_the_alias_wins_over_the_whole_row() {
    for (query, expected) in [
        (
            "SELECT e FROM (SELECT 'z' AS e) AS x, jsonb_array_elements_text('[\"a\"]'::jsonb) AS e",
            &["z"][..],
        ),
        (
            "SELECT (SELECT e FROM jsonb_array_elements_text('[\"a\"]'::jsonb) AS e) \
             FROM (SELECT 'z' AS e) AS o",
            &["z"],
        ),
    ] {
        assert_eq!(rows(query), texts(expected), "{query}");
    }
}

/// The body of a derived table that is not `LATERAL` cannot see the other
/// `FROM` items of the query holding it, so a sibling's column named like the
/// alias does not win over the whole row. Measured on PostgreSQL 18.6, which
/// refuses `SELECT x.v FROM (SELECT 1 AS a) t, (SELECT t.a AS v) x` with
/// `invalid reference to FROM-clause entry for table "t"`.
#[test]
fn a_derived_table_does_not_see_its_siblings() {
    assert_eq!(
        rows(
            "SELECT x.e FROM (SELECT 'z' AS e) AS y, \
             (SELECT e FROM jsonb_array_elements_text('[\"a\"]'::jsonb) AS e) AS x"
        ),
        texts(&["a"])
    );
}

/// A one-column function keeps PostgreSQL's naming under an alias. The
/// `value` functions declare their output, so the column stays `value`. The
/// keys functions declare none, so the column takes the alias's name. Measured
/// on PostgreSQL 18.6.
#[test]
fn an_alias_names_only_an_undeclared_column() {
    for (query, expected) in [
        ("SELECT e.value FROM jsonb_array_elements_text('[\"a\"]'::jsonb) AS e", &["a"][..]),
        ("SELECT value FROM jsonb_array_elements_text('[\"a\"]'::jsonb) AS e", &["a"]),
        ("SELECT e.value FROM json_array_elements('[1]') AS e", &["1"]),
        ("SELECT e.e FROM json_object_keys('{\"a\":1}') AS e", &["a"]),
        ("SELECT json_object_keys.json_object_keys FROM json_object_keys('{\"a\":1}')", &["a"]),
    ] {
        assert_eq!(rows(query), texts(expected), "{query}");
    }
}

/// The references PostgreSQL 18.6 answers with `column ... does not exist`
/// are refused with its message.
#[test]
fn a_column_the_function_does_not_have_stays_missing() {
    for (query, column) in [
        ("SELECT e.e FROM jsonb_array_elements_text('[\"a\"]'::jsonb) AS e", "e.e"),
        ("SELECT e.e FROM json_array_elements('[1]') AS e", "e.e"),
        ("SELECT e.value FROM json_object_keys('{\"a\":1}') AS e", "e.value"),
        ("SELECT e.json_object_keys FROM json_object_keys('{\"a\":1}') AS e", "e.json_object_keys"),
    ] {
        assert_eq!(refuse_parserdb(query), format!("column {column} does not exist"), "{query}");
    }
}

/// The row of a two-column function is a record, `(a,1)` on PostgreSQL 18.6,
/// and SQLite has no record value, so a bare alias is refused naming it.
#[test]
fn a_bare_alias_of_a_two_column_function_is_refused_naming_it() {
    for query in [
        "SELECT e FROM jsonb_each('{\"a\":1}') AS e",
        "SELECT e FROM json_each_text('{\"a\":1}') AS e",
        "SELECT e.key FROM jsonb_each('{\"a\":1}') AS e WHERE e IS NOT NULL",
    ] {
        let error = refuse(query);
        assert!(error.contains("`e`"), "{query}: the refusal must name the alias, got: {error}");
        assert!(error.contains("e.key"), "{query}: the advice must name the columns, got: {error}");
    }
}

/// A call whose arity is not PostgreSQL's is refused, and the message reports
/// the count it saw rather than assuming there were too many.
#[test]
fn a_call_with_the_wrong_arity_is_refused() {
    crate::helpers::translate::assert_refused_parserdb(
        &format!("{FIXTURE} SELECT * FROM json_each();"),
        "0 arguments",
    );
}
