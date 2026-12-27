//! Translation of PostgreSQL arrays onto the SQLite `json1` extension.
//!
//! Diesel executes the emitted SQL against in-memory SQLite.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions};
use run_translated_helper::run_translated_with;

use crate::helpers::{
    apply_translated_ddl, case_fold_functions, catalogs::BothCatalogs, postgres::ServerDatabase,
    run_translated as run_translated_helper,
};

/// Options with JSON-backed arrays enabled.
fn json_arrays() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json)
}

/// Translate `pg` into the emitted SQLite statements.
fn translate_all(
    pg: &str,
    options: &Pg2SqliteOptions,
) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default()
        .sql(pg)?
        .translate_to_sql(options)
        .map(pg2sqlite::script::Script::into_vec)
}

/// Translate under JSON arrays and join the statements, for shape assertions.
fn translate_json(pg: &str) -> String {
    translate_all(pg, &json_arrays())
        .expect("translation should succeed under JSON arrays")
        .join(";\n")
}

/// Translate under JSON arrays, expecting the message of a rejection.
fn reject_json(pg: &str) -> String {
    translate_all(pg, &json_arrays()).expect_err("translation should be rejected").to_string()
}

/// Translate with no array representation, expecting the message of a
/// rejection.
fn reject_default(pg: &str) -> String {
    translate_all(pg, &Pg2SqliteOptions::default())
        .expect_err("translation should be rejected")
        .to_string()
}

/// Translate a whole PostgreSQL script under JSON arrays and return the first
/// column of its last statement, having applied the rest.
fn run_translated(pg: &str) -> Vec<Option<String>> {
    run_translated_with(pg, &case_fold_functions::with_functions(json_arrays()))
}

/// A table with an array column plus the seed rows every function test shares.
const TAGS_FIXTURE: &str = "CREATE TABLE t (id INT PRIMARY KEY, tags TEXT[]);
INSERT INTO t (id, tags) VALUES (1, ARRAY['a', 'b', 'a']);
INSERT INTO t (id, tags) VALUES (2, ARRAY[]::TEXT[]);
";

/// Assert that `shape`'s script translates to SQL containing its fragment,
/// and that `query` run after `fixture` answers `expected`.
fn check_case(
    name: &str,
    fixture: &str,
    query: &str,
    shape: Option<(&str, &str)>,
    expected: &[Option<&str>],
) {
    if let Some((script, fragment)) = shape {
        let output = translate_json(script);
        assert!(output.contains(fragment), "{name} {output}");
    }
    let rows = run_translated(&format!("{fixture}{query}"));
    assert_eq!(rows.iter().map(Option::as_deref).collect::<Vec<_>>(), expected, "{name}");
}

#[test]
fn array_column_needs_a_representation() {
    let err = reject_default("CREATE TABLE t (id INT PRIMARY KEY, tags TEXT[]);");
    assert!(err.contains("with_array_representation"), "error should name the opt-in: {err}");
}

#[test]
fn nested_array_literals_translate_elementwise() {
    let out = translate_json("SELECT ARRAY[ARRAY[1], ARRAY[2]];");
    assert!(out.contains("json_array(json_array(1), json_array(2))"), "got: {out}");
    run_translated("SELECT ARRAY[ARRAY[1], ARRAY[2]];");
}

#[test]
fn computed_subscript_runs_for_in_range_and_out_of_range_indexes() {
    let rows = run_translated(
        "CREATE TABLE t (id INT PRIMARY KEY, i INT, tags TEXT[]);
         INSERT INTO t (id, i, tags) VALUES (1, 2, ARRAY['a', 'b']);
         INSERT INTO t (id, i, tags) VALUES (2, 0, ARRAY['a', 'b']);
         SELECT tags[i] FROM t ORDER BY id;",
    );
    assert_eq!(rows, vec![Some("b".to_string()), None]);
}

#[test]
fn slice_subscript_is_rejected() {
    let err = reject_json("CREATE TABLE t (tags TEXT[]);\nSELECT tags[1:2] FROM t;");
    assert!(err.contains("slice"), "got: {err}");
}

#[test]
fn array_agg_collects_rows_and_preserves_empty_and_filtered_results() {
    for (name, fixture, query, expected) in &[
        (
            "rows",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t (id, v) VALUES (1, 1); INSERT INTO t (id, v) VALUES (2, 2);",
            "SELECT array_agg(v) FROM t;",
            &[Some("[1,2]")][..],
        ),
        (
            "empty",
            "CREATE TABLE t (x INT);",
            "SELECT array_agg(x) FROM t WHERE false;",
            &[None][..],
        ),
        (
            "filtered",
            "CREATE TABLE t (x INT); INSERT INTO t VALUES (1), (-1);",
            "SELECT array_agg(x) FILTER (WHERE x > 0) FROM t;",
            &[Some("[1]")][..],
        ),
    ] {
        check_case(name, fixture, query, None, expected);
    }
}

/// PostgreSQL counts an empty array as zero elements.
#[test]
fn cardinality_counts_elements() {
    assert_eq!(
        run_translated(&format!("{TAGS_FIXTURE}SELECT cardinality(tags) FROM t ORDER BY id;")),
        vec![Some("3".to_string()), Some("0".to_string())]
    );
}

/// PostgreSQL reports no upper bound for an empty array while
/// `json_array_length` reports zero, so `array_length` needs the `nullif`
/// guard that `cardinality` does not.
#[test]
fn array_length_reports_null_for_an_empty_array() {
    let out = translate_json("CREATE TABLE t (tags TEXT[]);\nSELECT array_length(tags, 1) FROM t;");
    assert!(out.contains("nullif(json_array_length(tags), 0)"), "got: {out}");

    assert_eq!(
        run_translated(&format!("{TAGS_FIXTURE}SELECT array_length(tags, 1) FROM t ORDER BY id;")),
        vec![Some("3".to_string()), None]
    );
}

#[test]
fn array_lower_is_one_for_a_non_empty_array() {
    assert_eq!(
        run_translated(&format!("{TAGS_FIXTURE}SELECT array_lower(tags, 1) FROM t ORDER BY id;")),
        vec![Some("1".to_string()), None]
    );
}

#[test]
fn array_to_string_joins_in_element_order() {
    let out =
        translate_json("CREATE TABLE t (tags TEXT[]);\nSELECT array_to_string(tags, ',') FROM t;");
    assert!(out.contains("group_concat(value, ',' ORDER BY key)"), "got: {out}");
    assert!(out.contains("json_each(tags)"), "got: {out}");

    assert_eq!(
        run_translated(&format!(
            "{TAGS_FIXTURE}SELECT array_to_string(tags, ',') FROM t ORDER BY id;"
        )),
        vec![Some("a,b,a".to_string()), Some(String::new())],
        "an empty array joins to the empty string, as PostgreSQL does"
    );
}

#[test]
fn array_append_extends_populated_empty_and_null_arrays() {
    for (name, fixture, query, shape, expected) in &[
        (
            "populated and empty",
            TAGS_FIXTURE,
            "SELECT array_append(tags, 'z') FROM t ORDER BY id;",
            Some((
                "CREATE TABLE t (tags TEXT[]);\nSELECT array_append(tags, 'z') FROM t;",
                "json_insert(tags, '$[#]', 'z')",
            )),
            &[Some("[\"a\",\"b\",\"a\",\"z\"]"), Some("[\"z\"]")][..],
        ),
        (
            "null",
            "CREATE TABLE t (a INT[]); INSERT INTO t VALUES (NULL);",
            "SELECT array_append(a, 1) FROM t;",
            None,
            &[Some("[1]")][..],
        ),
    ] {
        check_case(name, fixture, query, *shape, expected);
    }
}

#[test]
fn array_positions_preserve_one_based_matches_missing_matches_and_nulls() {
    for (name, fixture, query, shape, expected) in &[
        (
            "first match and miss",
            TAGS_FIXTURE,
            "SELECT array_position(tags, 'b') FROM t ORDER BY id;",
            Some((
                "CREATE TABLE t (tags TEXT[]);\nSELECT array_position(tags, 'b') FROM t;",
                "min(key) + 1",
            )),
            &[Some("2"), None][..],
        ),
        (
            "all matches",
            TAGS_FIXTURE,
            "SELECT array_positions(tags, 'a') FROM t ORDER BY id;",
            None,
            &[Some("[1,3]"), Some("[]")][..],
        ),
        (
            "first null",
            "CREATE TABLE t (id INT PRIMARY KEY, tags TEXT[]); INSERT INTO t (id, tags) VALUES (1, ARRAY['a', NULL, 'b', NULL]);",
            " SELECT array_position(tags, NULL) FROM t;",
            None,
            &[Some("2")][..],
        ),
        (
            "all nulls",
            "CREATE TABLE t (id INT PRIMARY KEY, tags TEXT[]); INSERT INTO t (id, tags) VALUES (1, ARRAY['a', NULL, 'b', NULL]);",
            " SELECT array_positions(tags, NULL) FROM t;",
            None,
            &[Some("[2,4]")][..],
        ),
        (
            "null array",
            "CREATE TABLE t (a INT[]); INSERT INTO t VALUES (NULL);",
            "SELECT array_positions(a, 1) FROM t;",
            None,
            &[None][..],
        ),
    ] {
        check_case(name, fixture, query, *shape, expected);
    }
}

#[test]
fn array_remove_uses_null_safe_equality_and_propagates_null_arrays() {
    for (name, fixture, query, shape, expected) in &[
        (
            "null element",
            "CREATE TABLE t (id INT PRIMARY KEY, tags TEXT[]); INSERT INTO t (id, tags) VALUES (1, ARRAY['a', NULL, 'b']);",
            "SELECT array_remove(tags, NULL) FROM t;",
            Some((
                "CREATE TABLE t (tags TEXT[]);\nSELECT array_remove(tags, NULL) FROM t;",
                "value IS DISTINCT FROM NULL",
            )),
            &[Some("[\"a\",\"b\"]")][..],
        ),
        (
            "matching elements",
            TAGS_FIXTURE,
            "SELECT array_remove(tags, 'a') FROM t ORDER BY id;",
            None,
            &[Some("[\"b\"]"), Some("[]")][..],
        ),
        (
            "null array",
            "CREATE TABLE t (a TEXT[]); INSERT INTO t VALUES (NULL);",
            "SELECT array_remove(a, 'x') FROM t;",
            None,
            &[None][..],
        ),
    ] {
        check_case(name, fixture, query, *shape, expected);
    }
}

#[test]
fn dimension_functions_are_rejected() {
    for call in ["array_dims(tags)", "array_ndims(tags)"] {
        let err = reject_json(&format!("CREATE TABLE t (tags TEXT[]);\nSELECT {call} FROM t;"));
        assert!(err.contains("dimension"), "got: {err}");
    }
}

#[test]
fn unnest_output_column_keeps_the_postgres_name() {
    assert_eq!(
        run_translated("SELECT x FROM unnest(ARRAY['a', 'b']) AS x;"),
        vec![Some("a".to_string()), Some("b".to_string())]
    );
}

#[test]
fn unnest_with_ordinality_numbers_from_one() {
    let out = translate_json("SELECT v, i FROM unnest(ARRAY['a']) WITH ORDINALITY AS t(v, i);");
    assert!(out.contains("key + 1 AS i"), "got: {out}");

    assert_eq!(
        run_translated("SELECT i FROM unnest(ARRAY['a', 'b']) WITH ORDINALITY AS t(v, i);"),
        vec![Some("1".to_string()), Some("2".to_string())]
    );
}

#[test]
fn unnest_in_a_select_list_is_rejected() {
    let err = reject_json("CREATE TABLE t (tags TEXT[]);\nSELECT unnest(tags) FROM t;");
    assert!(err.contains("FROM clause"), "got: {err}");
}

/// The correlation check has to see through function calls, or a wrapped column
/// reference would slip into the broken derived-table form.
#[test]
fn unnest_over_a_wrapped_column_reference_is_rejected() {
    let err = reject_json(
        "CREATE TABLE t (tags TEXT[]);\nSELECT * FROM t, unnest(coalesce(t.tags, tags)) AS tag;",
    );
    assert!(err.contains("LATERAL"), "got: {err}");
}

#[test]
fn array_cat_concatenates_elements_and_keeps_the_nonnull_operand() {
    for (name, fixture, query, expected) in &[
        ("elements", "", "SELECT array_cat(ARRAY[1,2], ARRAY[3]);", &[Some("[1,2,3]")][..]),
        (
            "null left operand",
            "CREATE TABLE t (a INT[], b INT[]); INSERT INTO t VALUES (NULL, ARRAY[3]);",
            "SELECT array_cat(a, b) FROM t;",
            &[Some("[3]")][..],
        ),
    ] {
        check_case(name, fixture, query, None, expected);
    }
}

/// Rows whose columns share their names with the columns of `json_each`,
/// which every array operation below walks in a subquery.
const SHADOWING_FIXTURE: &str = "CREATE TABLE r (id INT PRIMARY KEY, key TEXT, value TEXT, \
                                 ids INT[], keys TEXT[], patterns TEXT[]);
INSERT INTO r VALUES (7, 'x', 'yy', ARRAY[7], ARRAY['x'], ARRAY['y%']);
INSERT INTO r VALUES (2, 'z', 'ww', ARRAY[1], ARRAY['q'], ARRAY['y%']);
";

/// A column named like a column of `json_each` reads its own row inside the
/// subquery an array operation walks, never the element the walk is on.
#[test]
fn a_column_named_like_a_json_each_column_reads_its_own_row() {
    let some = |values: &[&str]| values.iter().map(|value| Some((*value).to_string())).collect();
    for (query, expected) in [
        ("SELECT id FROM r WHERE id = ANY (ids) ORDER BY id", some(&["7"])),
        ("SELECT id FROM r WHERE id <> ALL (ids) ORDER BY id", some(&["2"])),
        ("SELECT id FROM r WHERE key LIKE ANY (keys) ORDER BY id", some(&["7"])),
        ("SELECT id FROM r WHERE key ILIKE ANY (keys) ORDER BY id", some(&["7"])),
        ("SELECT id FROM r WHERE value LIKE ANY (patterns) ORDER BY id", some(&["7"])),
        ("SELECT id FROM r WHERE ids && ARRAY[id] ORDER BY id", some(&["7"])),
        ("SELECT array_position(ids, id) FROM r ORDER BY id", vec![None, Some("1".to_string())]),
        ("SELECT array_positions(ids, id) FROM r ORDER BY id", some(&["[]", "[1]"])),
        ("SELECT array_remove(ids, id) FROM r ORDER BY id", some(&["[1]", "[]"])),
        ("SELECT array_replace(ids, id, 0) FROM r ORDER BY id", some(&["[1]", "[0]"])),
    ] {
        assert_eq!(run_translated(&format!("{SHADOWING_FIXTURE}{query};")), expected, "{query}");
    }
}

const QUANTIFIED: &[&str] = &[
    "n = ANY (tags)",
    "n <> ANY (tags)",
    "n < ANY (tags)",
    "n = ALL (tags)",
    "n <> ALL (tags)",
    "n > ALL (tags)",
    "s LIKE ANY (words)",
    "s NOT LIKE ANY (words)",
    "s ILIKE ANY (words)",
    "s NOT ILIKE ANY (words)",
];

diesel::table! {
    answers (condition, id) {
        condition -> Integer,
        id -> Integer,
        answer -> Nullable<Bool>,
    }
}

/// The conditions the replica answers otherwise than PostgreSQL on a row of
/// `t`, which `table` creates and fills.
fn misread(table: &str, conditions: &[&str]) -> Vec<String> {
    let answers = conditions
        .iter()
        .enumerate()
        .map(|(index, condition)| {
            format!("SELECT {index} AS condition, id, ({condition}) AS answer FROM t")
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let batch = format!("{table} CREATE VIEW answers AS {answers};");
    let mut server = ServerDatabase::empty();
    server.connection().batch_execute(&batch).expect("PostgreSQL takes the batch");
    let mut replica =
        apply_translated_ddl(&batch, &case_fold_functions::with_functions(json_arrays()));

    let query = answers::table.order((answers::condition, answers::id));
    let on_server: Vec<(i32, i32, Option<bool>)> =
        query.load(server.connection()).expect("PostgreSQL reads");
    let on_replica: Vec<(i32, i32, Option<bool>)> =
        query.load(&mut replica).expect("the replica reads");
    assert!(on_server.len() >= conditions.len());
    assert_eq!(on_replica.len(), on_server.len());
    on_server
        .iter()
        .zip(&on_replica)
        .filter(|(expected, answered)| expected != answered)
        .map(|((condition, id, expected), (.., answered))| {
            let condition = conditions[usize::try_from(*condition).expect("an index")];
            format!("{condition} on row {id}: {answered:?}, not {expected:?}")
        })
        .collect()
}

#[test]
fn a_comparison_quantified_over_an_array_answers_as_postgres_does() {
    let misread = misread(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, tags INT[], s TEXT, words TEXT[]);
         INSERT INTO t VALUES
           (1, 3, ARRAY[2], 'a', ARRAY['b']),
           (2, NULL, ARRAY[2], NULL, ARRAY['b']),
           (3, 3, ARRAY[2, NULL], 'a', ARRAY['b', NULL]),
           (4, 3, NULL, 'a', NULL),
           (5, 3, ARRAY[]::INT[], 'a', ARRAY[]::TEXT[]),
           (6, NULL, ARRAY[]::INT[], NULL, ARRAY[]::TEXT[]),
           (7, 3, ARRAY[NULL, 3, 4], 'a', ARRAY[NULL, 'a', 'b']);",
        QUANTIFIED,
    );
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[test]
fn array_containment_and_overlap_answer_as_postgres_does() {
    // Columns named as those of `json_each`, which the rewrite walks.
    let misread = misread(
        "CREATE TABLE t (id INT PRIMARY KEY, key INT[], value INT[]);
         INSERT INTO t VALUES
           (1, ARRAY[1], ARRAY[1, NULL]),
           (2, ARRAY[1, NULL], ARRAY[2]),
           (3, ARRAY[1], NULL),
           (4, NULL, ARRAY[1]),
           (5, NULL, NULL),
           (6, ARRAY[1, 2], ARRAY[2, 2]),
           (7, ARRAY[1, NULL], ARRAY[1, NULL]),
           (8, ARRAY[NULL]::INT[], ARRAY[NULL]::INT[]),
           (9, ARRAY[]::INT[], ARRAY[]::INT[]),
           (10, ARRAY[]::INT[], NULL),
           (11, ARRAY[]::INT[], ARRAY[NULL]::INT[]),
           (12, ARRAY[1], ARRAY[2]);",
        &[
            "key @> value",
            "key <@ value",
            "key && value",
            "key @> ARRAY[1]",
            "ARRAY[1, NULL] <@ value",
            "key && ARRAY[1, NULL]",
        ],
    );
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}
