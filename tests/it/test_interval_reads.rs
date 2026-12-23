//! The comparison family over interval columns runs on the comparison key,
//! and the value reads the key cannot express are refused at translation
//! time.
//!
//! Every row assertion is a runtime execution proof: the translated script
//! runs on a real in-memory SQLite, and the answers are PostgreSQL 18.6's.
//! A drift between the shape the translator emits and what SQLite accepts
//! fails here.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use run_translated_helper::{first_column_text, run_translated_with};

use crate::helpers::{run_translated as run_translated_helper, translate::assert_refused};

const SCHEMA: &str = "
CREATE TABLE t (id int, iv interval, iv2 interval, ts timestamptz);
INSERT INTO t VALUES
    (1, '1 day', '24:00:00', '2026-01-01 00:00:00+00'),
    (2, '1 mon', '30 days', '2026-01-01 00:00:00+00'),
    (3, '10 days', '2 days', '2026-01-01 00:00:00+00');
CREATE TABLE n (id int, iv interval);
INSERT INTO n VALUES
    (-1, '-1 day'),
    (0, '00:00:00'),
    (1, '1 day'),
    (2, NULL),
    (3, '-1 days +02:00:00');
CREATE TABLE ty (id int, iv interval day to second(3));
INSERT INTO ty VALUES
    (1, '1 day 2:30:00.123456'),
    (2, '1 mon 3 days 4:00:00.9');
CREATE TABLE s (id int, s text);
INSERT INTO s VALUES (1, '1 day'), (2, 'nope');
CREATE TABLE t2 (id int, iv interval);
INSERT INTO t2 VALUES
    (1, '1 day -02:00:00'),
    (2, '1 day'),
    (3, '24:00:00');
CREATE TABLE t3 (x text PRIMARY KEY, iv interval);
INSERT INTO t3 VALUES
    ('a', '1 month'),
    ('b', '1 month'),
    ('c', '2 mons');
CREATE TABLE t4 (id int, iv interval);
INSERT INTO t4 VALUES
    (1, '1 month'),
    (2, '3 days'),
    (3, '2 mons');
";

fn ids(query: &str) -> Vec<String> {
    run_translated_with(&format!("{SCHEMA}\n{query}"), &Pg2SqliteOptions::default())
        .into_iter()
        .map(|cell| cell.expect("id column is never NULL"))
        .collect()
}

/// Asserts that translating `pg` is refused, and that the refusal names
/// `needle`.
fn refused(pg: &str, needle: &str) {
    assert_refused(&format!("{SCHEMA}\n{pg}"), needle);
}

fn refused_parserdb(pg: &str, needle: &str) {
    crate::helpers::translate::assert_refused_parserdb(&format!("{SCHEMA}\n{pg}"), needle);
}

#[test]
fn interval_predicates_compare_durations_and_preserve_null_semantics() {
    let cases: &[(&str, &[&str])] = &[
        ("SELECT id FROM t WHERE iv = '24:00:00' ORDER BY id", &["1"]),
        ("SELECT id FROM t WHERE iv = '30 days' ORDER BY id", &["2"]),
        ("SELECT id FROM t WHERE iv = iv2 ORDER BY id", &["1", "2"]),
        ("SELECT id FROM t WHERE iv <> iv2 ORDER BY id", &["3"]),
        ("SELECT id FROM t WHERE iv < iv2 ORDER BY id", &[]),
        ("SELECT id FROM t WHERE iv <= iv2 ORDER BY id", &["1", "2"]),
        ("SELECT id FROM t WHERE iv > '3 days' ORDER BY id", &["2", "3"]),
        ("SELECT id FROM t WHERE iv >= '3 days' ORDER BY id", &["2", "3"]),
        ("SELECT id FROM t WHERE iv IN ('24:00:00', '30 days') ORDER BY id", &["1", "2"]),
        ("SELECT id FROM t WHERE iv NOT IN ('24:00:00', '30 days') ORDER BY id", &["3"]),
        ("SELECT id FROM t WHERE iv BETWEEN '1 day' AND '20 days' ORDER BY id", &["1", "3"]),
        ("SELECT id FROM t WHERE iv NOT BETWEEN '1 day' AND '20 days' ORDER BY id", &["2"]),
        ("SELECT id FROM n WHERE iv = NULL", &[]),
        ("SELECT id FROM n WHERE iv IN (NULL, '1 day') ORDER BY id", &["1"]),
    ];
    for (query, expected) in cases {
        assert_eq!(ids(query), *expected, "{query}");
    }
}

#[test]
fn interval_ordering_uses_signed_durations_and_null_placement() {
    let cases: &[(&str, &[&str])] = &[
        ("SELECT id FROM n ORDER BY iv", &["-1", "3", "0", "1", "2"]),
        ("SELECT id FROM n ORDER BY iv DESC", &["2", "1", "0", "3", "-1"]),
        ("SELECT id FROM n ORDER BY iv ASC NULLS FIRST", &["2", "-1", "3", "0", "1"]),
        ("SELECT id FROM n ORDER BY iv DESC NULLS LAST", &["1", "0", "3", "-1", "2"]),
    ];
    for (query, expected) in cases {
        assert_eq!(ids(query), *expected, "{query}");
    }
}

#[test]
fn only_explicit_interval_literal_typmods_round_comparison_values() {
    let cases: &[(&str, &[&str])] = &[
        (
            "SELECT id FROM ty WHERE iv = '1 day 2:30:00.123456'::interval day to second(3) \
             ORDER BY id",
            &["1"],
        ),
        ("SELECT id FROM ty WHERE iv = '1 day 2:30:00.123456' ORDER BY id", &[]),
        ("SELECT id FROM ty WHERE iv = '1 day 2:30:00.123' ORDER BY id", &["1"]),
    ];
    for (query, expected) in cases {
        assert_eq!(ids(query), *expected, "{query}");
    }
}

#[test]
fn interval_array_quantifiers_preserve_duration_and_null_semantics() {
    enum Expected {
        First(&'static str),
        Ids(&'static [&'static str]),
    }
    let cases = &[
        (
            "SELECT id FROM t WHERE iv = ANY(ARRAY['24:00:00'::interval, '30 days'::interval]) \
             ORDER BY id",
            Expected::Ids(&["1", "2"]),
        ),
        (
            "SELECT id FROM t WHERE iv <> ALL(ARRAY['24:00:00'::interval, '30 days'::interval]) \
             ORDER BY id",
            Expected::Ids(&["3"]),
        ),
        (
            "SELECT id FROM t2 WHERE iv > ANY(ARRAY['2 days'::interval]) ORDER BY id",
            Expected::Ids(&[]),
        ),
        (
            "SELECT id FROM t2 WHERE iv <= ANY(ARRAY['24:00:00'::interval]) ORDER BY id",
            Expected::Ids(&["1", "2", "3"]),
        ),
        (
            "SELECT id FROM t2 WHERE iv < ANY(ARRAY['2 days'::interval]) ORDER BY id",
            Expected::Ids(&["1", "2", "3"]),
        ),
        (
            "SELECT id FROM t2 WHERE iv < ALL(ARRAY['24:00:00'::interval]) ORDER BY id",
            Expected::Ids(&["1"]),
        ),
        (
            "SELECT id FROM t2 WHERE iv >= ALL(ARRAY['24:00:00'::interval]) ORDER BY id",
            Expected::Ids(&["2", "3"]),
        ),
        (
            "SELECT id FROM t2 WHERE iv = ALL(ARRAY['24:00:00'::interval]) ORDER BY id",
            Expected::Ids(&["2", "3"]),
        ),
        (
            "SELECT id FROM t2 WHERE iv <> ANY(ARRAY['24:00:00'::interval]) ORDER BY id",
            Expected::Ids(&["1"]),
        ),
        ("SELECT id FROM t WHERE iv = NULL::interval ORDER BY id", Expected::Ids(&[])),
        ("SELECT id FROM t WHERE iv > NULL::interval ORDER BY id", Expected::Ids(&[])),
        (
            "SELECT id FROM t2 WHERE iv > ANY(ARRAY[NULL::interval, '24:00:00'::interval]) \
             ORDER BY id",
            Expected::Ids(&[]),
        ),
        (
            "SELECT id FROM t2 WHERE iv <= ANY(ARRAY[NULL::interval, '24:00:00'::interval]) \
             ORDER BY id",
            Expected::Ids(&["1", "2", "3"]),
        ),
        ("SELECT id FROM t2 WHERE iv > ANY(ARRAY[]::interval[]) ORDER BY id", Expected::Ids(&[])),
        (
            "SELECT id FROM n WHERE iv > ALL(ARRAY[]::interval[]) ORDER BY id",
            Expected::Ids(&["-1", "0", "1", "2", "3"]),
        ),
        (
            "SELECT id FROM n WHERE iv <> ALL(ARRAY[]::interval[]) ORDER BY id",
            Expected::Ids(&["-1", "0", "1", "2", "3"]),
        ),
        ("SELECT '1 day'::interval = ANY(ARRAY['1 day']::interval[])", Expected::First("1")),
        (
            "SELECT id FROM n WHERE iv = ANY(ARRAY['1 day'::interval, NULL::interval]) ORDER BY id",
            Expected::Ids(&["1"]),
        ),
    ];
    for (query, expected) in cases {
        match expected {
            Expected::First(expected) => assert_eq!(first(query), *expected, "{query}"),
            Expected::Ids(expected) => assert_eq!(ids(query), *expected, "{query}"),
        }
    }
}

#[test]
fn an_ordered_quantifier_over_an_interval_subquery_is_refused() {
    refused("SELECT id FROM t2 WHERE iv > ANY (SELECT iv FROM t2)", "subquery");
    refused("SELECT id FROM t2 WHERE iv > ALL (SELECT iv FROM t2)", "subquery");
}

#[test]
fn a_cast_to_interval_over_a_bound_parameter_keys_the_parameter() {
    assert_eq!(
        run_translated_bound(
            "SELECT id FROM t WHERE iv = CAST($1 AS interval) ORDER BY id",
            "24:00:00"
        ),
        vec!["1"]
    );
    assert_eq!(
        run_translated_bound(
            "SELECT id FROM t WHERE iv = CAST($1 AS interval) ORDER BY id",
            "1 mon"
        ),
        vec!["2"]
    );
    assert_eq!(
        run_translated_bound(
            "SELECT id FROM t WHERE iv = ANY(ARRAY[CAST($1 AS interval)]) ORDER BY id",
            "10 days"
        ),
        vec!["3"]
    );
}

#[test]
fn the_stored_text_is_unchanged_on_value_free_reads() {
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT iv FROM t WHERE id = 1;"),
            &Pg2SqliteOptions::default()
        ),
        vec![Some("1 day".to_string())]
    );
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT iv::text FROM t WHERE id = 2;"),
            &Pg2SqliteOptions::default()
        ),
        vec![Some("1 mon".to_string())]
    );
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT iv || '!' FROM t WHERE id = 3;"),
            &Pg2SqliteOptions::default()
        ),
        vec![Some("10 days!".to_string())]
    );
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT length(iv) FROM t WHERE id = 1;"),
            &Pg2SqliteOptions::default()
        ),
        vec![Some("5".to_string())]
    );
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT coalesce(iv, '0') FROM n WHERE id = 2;"),
            &Pg2SqliteOptions::default()
        ),
        vec![Some("0".to_string())]
    );
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT CASE WHEN id = 1 THEN iv ELSE 'x' END FROM t WHERE id = 1;"),
            &Pg2SqliteOptions::default(),
        ),
        vec![Some("1 day".to_string())]
    );
    assert_eq!(
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\nSELECT +iv FROM n WHERE id = 1;"),
            &Pg2SqliteOptions::default()
        ),
        vec![Some("1 day".to_string())]
    );
}

#[test]
fn interval_aggregates_answer_and_field_reads_are_refused() {
    let run = |query: &str| {
        crate::helpers::run_translated::run_translated_with_parserdb(
            &format!("{SCHEMA}\n{query}"),
            &Pg2SqliteOptions::default(),
        )
    };
    assert_eq!(run("SELECT sum(iv)::text FROM t;"), vec![Some("1 mon 11 days".to_string())]);
    assert_eq!(run("SELECT avg(iv)::text FROM t;"), vec![Some("13 days 16:00:00".to_string())]);
    refused_parserdb("SELECT extract(day FROM iv) FROM t;", "extract over an interval");
    refused_parserdb("SELECT date_part('day', iv) FROM t;", "date_part over an interval");
    refused_parserdb("SELECT to_char(iv, 'DD') FROM t;", "to_char over an interval");
    refused_parserdb("SELECT abs(iv) FROM t;", "function abs(interval) does not exist");
}

#[test]
fn a_number_or_text_beside_an_interval_is_refused_with_postgresqls_message() {
    refused_parserdb("SELECT id FROM t WHERE iv = 5;", "operator does not exist");
    refused_parserdb(
        "SELECT id FROM s WHERE s.s = (SELECT iv FROM t WHERE id = 1);",
        "operator does not exist",
    );
    let error = Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}\nSELECT id FROM s WHERE s.s = (SELECT iv FROM t WHERE id = 1);"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("the subquery side is text, so the read is refused")
        .to_string();
    assert!(
        error.contains("interval") && error.contains("text"),
        "refusal {error} should name both types"
    );
}

#[test]
fn a_literal_postgresql_refuses_is_refused_with_its_message() {
    refused_parserdb(
        "SELECT id FROM n WHERE iv = 'bad interval';",
        "invalid input syntax for type interval",
    );
}

#[test]
fn a_cast_over_a_non_literal_beside_an_interval_is_refused() {
    refused(
        "SELECT id FROM n WHERE iv = (n.id || ' day')::interval;",
        "any of PostgreSQL's spellings",
    );
}

/// The first result cell of a single-cell query.
fn first(query: &str) -> String {
    let mut cells =
        run_translated_with(&format!("{SCHEMA}\n{query}"), &Pg2SqliteOptions::default());
    assert_eq!(cells.len(), 1, "single-cell result: {query}");
    cells.remove(0).expect("non-NULL cell")
}

/// The first result cell, when PostgreSQL's answer is a tie between
/// equivalent spellings.
fn first_one_of(query: &str, members: &[&str]) {
    let value = first(query);
    assert!(
        members.iter().any(|member| *member == value),
        "{value:?} is not one of {members:?} for: {query}"
    );
}

/// The result cells of a query as the values they hold.
fn texts(query: &str) -> Vec<String> {
    run_translated_with(&format!("{SCHEMA}\n{query}"), &Pg2SqliteOptions::default())
        .into_iter()
        .map(|cell| cell.expect("cell is never NULL"))
        .collect()
}

/// Runs the emitted query with `binding` and renders its first column as text.
fn run_translated_bound(pg: &str, binding: &str) -> Vec<String> {
    let mut statements = Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}\n{pg}"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let probe = statements.pop().expect("script should emit at least one statement");
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted setup failed: {error}\n{statement}"));
    }
    crate::helpers::raw_query::query(&mut connection, &probe, crate::params![binding])
        .unwrap_or_else(|error| panic!("emitted probe failed to run: {error}\n{probe}"))
        .into_iter()
        .map(|row| {
            use crate::helpers::raw_query::Cell;
            match row.cell(0) {
                Cell::Integer(value) => Some(value.to_string()),
                Cell::Real(value) => Some(value.to_string()),
                Cell::Text(_) => Some(row.get::<String>(0)),
                _ => None,
            }
            .expect("bound probe cell is never NULL")
        })
        .collect()
}

#[test]
fn a_min_and_a_max_run_on_the_key() {
    first_one_of(
        "SELECT min(iv) FROM (SELECT iv FROM t UNION ALL SELECT iv2 FROM t) u",
        &["1 day", "24:00:00"],
    );
    first_one_of(
        "SELECT max(iv) FROM (SELECT iv FROM t UNION ALL SELECT iv2 FROM t) u",
        &["1 mon", "30 days"],
    );
    assert_eq!(first("SELECT min(iv) FROM t"), "1 day");
    assert_eq!(first("SELECT max(iv) FROM t"), "1 mon");
    first_one_of("SELECT min(iv) FROM n", &["-1 days", "-1 days +02:00:00"]);
    assert_eq!(first("SELECT max(iv) FROM n"), "1 day");
}

#[test]
fn a_group_by_and_a_count_distinct_run_on_the_key() {
    assert_eq!(
        first(
            "SELECT count(*) FROM (SELECT iv FROM (SELECT iv FROM t UNION ALL SELECT iv2 FROM \
             t) u GROUP BY iv) g",
        ),
        "4"
    );
    assert_eq!(
        first("SELECT count(DISTINCT iv) FROM (SELECT iv FROM t UNION ALL SELECT iv2 FROM t) u"),
        "4"
    );
    assert_eq!(first("SELECT count(*) FROM (SELECT iv FROM n GROUP BY iv) g"), "5");
}

/// PostgreSQL keeps the earlier argument among equal values, since its
/// `GREATEST` and `LEAST` replace the running answer only on a strict win.
#[test]
fn greatest_and_least_compare_the_values() {
    assert_eq!(
        texts("SELECT greatest(iv, iv2) FROM t ORDER BY id"),
        vec!["1 day", "1 mon", "10 days"]
    );
    assert_eq!(
        texts("SELECT greatest(iv2, iv) FROM t ORDER BY id"),
        vec!["24:00:00", "30 days", "10 days"]
    );
    assert_eq!(texts("SELECT least(iv, iv2) FROM t ORDER BY id"), vec!["1 day", "1 mon", "2 days"]);
    assert_eq!(
        texts("SELECT least(iv2, iv) FROM t ORDER BY id"),
        vec!["24:00:00", "30 days", "2 days"]
    );
    assert_eq!(
        texts("SELECT least(CAST('30 days' AS interval), NULL, '1 mon', '2 mons')"),
        vec!["30 days"]
    );
    assert_eq!(
        texts("SELECT greatest(iv, '3 days') FROM t ORDER BY id"),
        vec!["3 days", "1 mon", "10 days"]
    );
    assert_eq!(
        texts("SELECT least(iv, '3 days') FROM t ORDER BY id"),
        vec!["1 day", "3 days", "3 days"]
    );
}

#[test]
fn a_greatest_that_ignores_null_keeps_the_column() {
    assert_eq!(
        texts("SELECT greatest(iv, NULL) FROM t ORDER BY id"),
        vec!["1 day", "1 mon", "10 days"]
    );
}

// A SELECT DISTINCT over named interval items rewrites to a GROUP BY, so the
// row count is the assertion and a tied group's member text is plan-dependent.

#[test]
fn a_distinct_over_the_column_rewrites_to_a_group_by_the_key() {
    let rows = run_translated_with(
        &format!(
            "{SCHEMA}\nSELECT DISTINCT iv FROM (SELECT iv FROM t UNION ALL SELECT iv2 FROM t)"
        ),
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows.len(), 4, "PostgreSQL answers 4 distinct interval values");
}

#[test]
fn a_distinct_wildcard_over_an_interval_column_is_refused() {
    refused("SELECT DISTINCT * FROM t", "DISTINCT *");
}

#[test]
fn a_distinct_with_a_window_over_an_interval_item_is_refused() {
    refused("SELECT DISTINCT iv, row_number() OVER (ORDER BY id) FROM t", "window");
}

#[test]
fn a_distinct_alongside_a_group_by_over_an_interval_item_is_refused() {
    refused("SELECT DISTINCT iv, iv2 FROM t GROUP BY iv, iv2", "GROUP BY");
}

#[test]
fn a_distinct_wildcard_over_a_relation_without_interval_columns_translates() {
    assert_eq!(ids("SELECT DISTINCT * FROM s ORDER BY id"), vec!["1", "2"]);
}

/// Translates `pg` and runs it with the statements naming `failing` expected
/// to fail, PostgreSQL's duplicate and check violations included.
///
/// # Panics
///
/// Panics when translation fails, when an expected statement succeeds, or
/// when a needle names no failing statement.
fn run_with_failures(pg: &str, failing: &[&str]) -> Vec<Option<String>> {
    use diesel::RunQueryDsl;
    use diesel_dynamic_schema::dynamic_value::{DynamicRow, NamedField};
    use run_translated_helper::TextCell;
    let statements = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut connection = crate::helpers::establish_connection();
    let mut seen = vec![false; failing.len()];
    for statement in &statements[..statements.len() - 1] {
        let result = diesel::sql_query(statement).execute(&mut connection);
        match failing.iter().position(|needle| statement.contains(needle)) {
            Some(index) => {
                assert!(result.is_err(), "the statement naming {statement:?} should fail");
                seen[index] = true;
            }
            None => {
                result.unwrap_or_else(|error| panic!("setup failed: {error}\n{statement}"));
            }
        }
    }
    for (needle, hit) in failing.iter().zip(&seen) {
        assert!(*hit, "no statement failed naming {needle}");
    }
    diesel::sql_query(statements.last().expect("the script ends in a probe"))
        .load::<DynamicRow<NamedField<TextCell>>>(&mut connection)
        .unwrap_or_else(|error| panic!("probe failed: {error}"))
        .into_iter()
        .map(first_column_text)
        .collect()
}

#[test]
fn a_conflict_on_the_constraint_keeps_one_row() {
    let rows = run_translated_with(
        "CREATE TABLE u1 (iv interval UNIQUE);
         INSERT INTO u1 VALUES ('1 day');
         INSERT INTO u1 VALUES ('24:00:00') ON CONFLICT ON CONSTRAINT u1_iv_key DO NOTHING;
         SELECT count(*) FROM u1;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".into())]);
}

#[test]
fn a_composite_unique_runs_on_the_key() {
    let rows = run_with_failures(
        "CREATE TABLE c1 (id int, iv interval, UNIQUE (id, iv));
         INSERT INTO c1 VALUES (1, '1 day');
         INSERT INTO c1 VALUES (1, '24:00:00');
         INSERT INTO c1 VALUES (2, '24:00:00');
         SELECT count(*) FROM c1;",
        &["VALUES (1, '24:00:00')"],
    );
    assert_eq!(rows, vec![Some("2".into())]);
}

#[test]
fn interval_primary_keys_remain_declared_and_reject_equal_durations_and_null() {
    enum Expected {
        PrimaryKey { position: i64, rejected_insert: &'static str },
        Unique(i64),
        Rows { failing: &'static [&'static str], rows: Vec<Option<String>> },
    }
    let cases = [
        (
            "column primary key",
            "CREATE TABLE shifts (span interval PRIMARY KEY, crew text);
             INSERT INTO shifts VALUES ('1 day', 'a');",
            Expected::PrimaryKey {
                position: 1,
                rejected_insert: "INSERT INTO shifts VALUES ('24:00:00', 'b');",
            },
        ),
        (
            "table primary key",
            "CREATE TABLE shifts (span interval, crew text, PRIMARY KEY (span));
             INSERT INTO shifts VALUES ('1 day', 'a');",
            Expected::PrimaryKey {
                position: 1,
                rejected_insert: "INSERT INTO shifts VALUES ('24:00:00', 'b');",
            },
        ),
        (
            "declared uniqueness",
            "CREATE TABLE crews (id int, span interval UNIQUE);",
            Expected::Unique(1),
        ),
        (
            "equal duration and null rejection",
            "CREATE TABLE pk1 (iv interval PRIMARY KEY);
             INSERT INTO pk1 VALUES ('1 day');
             INSERT INTO pk1 VALUES ('24:00:00');
             INSERT INTO pk1 VALUES (NULL);
             SELECT count(*) FROM pk1;",
            Expected::Rows {
                failing: &["VALUES ('24:00:00')", "VALUES (NULL)"],
                rows: vec![Some("1".into())],
            },
        ),
    ];
    for (name, input, expected) in &cases {
        match expected {
            Expected::PrimaryKey { position, rejected_insert } => {
                let mut connection = run_script(input);
                let primary_key: i64 = crate::helpers::raw_query::query_value(
                    &mut connection,
                    "SELECT pk FROM pragma_table_info('shifts') WHERE name = 'span'",
                    [],
                )
                .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(primary_key, *position, "{name}");
                assert!(connection.batch_execute(rejected_insert).is_err(), "{name}");
            }
            Expected::Unique(expected) => {
                let mut connection = run_script(input);
                let unique: i64 = crate::helpers::raw_query::query_value(
                    &mut connection,
                    "SELECT count(*) FROM pragma_index_list('crews') WHERE origin = 'u'",
                    [],
                )
                .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(unique, *expected, "{name}");
            }
            Expected::Rows { failing, rows } => {
                assert_eq!(&run_with_failures(input, failing), rows, "{name}");
            }
        }
    }
}

/// Runs every statement translated from `pg` on a fresh in-memory SQLite and
/// hands the connection back for raw probes of the replica.
fn run_script(pg: &str) -> diesel::SqliteConnection {
    let statements = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

#[test]
fn a_check_over_an_interval_column_runs_on_the_key() {
    let rows = run_with_failures(
        "CREATE TABLE ck1 (id int, iv interval, CHECK (iv > '1 day'));
         INSERT INTO ck1 VALUES (1, '10 hours');
         INSERT INTO ck1 VALUES (2, '2 days');
         INSERT INTO ck1 VALUES (3, '24:00:00');
         SELECT id FROM ck1;",
        &["VALUES (1, '10:00:00')", "VALUES (3, '24:00:00')"],
    );
    assert_eq!(rows, vec![Some("2".into())]);
}

#[test]
fn a_generated_column_comparing_an_interval_runs_on_the_key() {
    let rows = run_translated_with(
        "CREATE TABLE gc1 (id int, iv interval, bigger boolean GENERATED ALWAYS AS (iv > '1 day') STORED);
         INSERT INTO gc1 VALUES (1, '10 hours');
         INSERT INTO gc1 VALUES (2, '2 days');
         INSERT INTO gc1 VALUES (3, '24:00:00');
         INSERT INTO gc1 VALUES (4, NULL);
         SELECT bigger FROM gc1 ORDER BY id;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("0".into()), Some("1".into()), Some("0".into()), None]);
}

#[test]
fn a_foreign_key_over_an_interval_column_is_refused() {
    refused(
        "CREATE TABLE fk_p (iv interval, PRIMARY KEY (iv));
         CREATE TABLE fk_c (iv interval, FOREIGN KEY (iv) REFERENCES fk_p (iv));",
        "stored values",
    );
}

// The conflict target's predicate picks the partial unique index as the
// arbiter, and SQLite matches it against the index predicate structurally,
// so the predicate the insert carries is the index's own.

#[test]
fn a_conflict_predicate_over_an_interval_runs_on_the_key() {
    let rows = run_translated_with(
        "CREATE TABLE u2 (id int, iv interval);
         CREATE UNIQUE INDEX u2_u ON u2 (iv) WHERE iv > '1 day';
         INSERT INTO u2 VALUES (1, '2 days');
         INSERT INTO u2 VALUES (2, '48:00:00') ON CONFLICT (iv) WHERE iv > '1 day' DO NOTHING;
         SELECT count(*) FROM u2;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".into())]);
}

#[test]
fn a_conflict_do_update_with_a_predicate_over_an_interval_runs_on_the_key() {
    let rows = run_translated_with(
        "CREATE TABLE u3 (id int, iv interval);
         CREATE UNIQUE INDEX u3_u ON u3 (iv) WHERE iv > '1 day';
         INSERT INTO u3 VALUES (1, '2 days');
         INSERT INTO u3 VALUES (2, '2 days') ON CONFLICT (iv) WHERE iv > '1 day' \
         DO UPDATE SET id = EXCLUDED.id;
         SELECT id FROM u3;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("2".into())]);
}

/// A call whose arguments never settle the `interval` type is text, and
/// PostgreSQL's text `GREATEST` and `LEAST` run on the stored order.

#[test]
fn interval_distinctness_compares_durations_and_nulls() {
    let cases: &[(&str, &[&str])] = &[
        ("SELECT id FROM t2 WHERE iv IS NOT DISTINCT FROM '1 day' ORDER BY id", &["2", "3"]),
        ("SELECT id FROM t2 WHERE iv IS DISTINCT FROM '24:00:00' ORDER BY id", &["1"]),
        ("SELECT id FROM t2 WHERE iv IS DISTINCT FROM NULL ORDER BY id", &["1", "2", "3"]),
        ("SELECT id FROM t2 WHERE iv IS NOT DISTINCT FROM NULL ORDER BY id", &[]),
    ];
    for (query, expected) in cases {
        assert_eq!(ids(query), *expected, "{query}");
    }
}

// An `ORDER BY` or `GROUP BY` item that names the select's own output alias
// or ordinal is the output column's expression, and the key decides it when
// that expression is an interval.

#[test]
fn interval_ordering_and_grouping_resolve_aliases_and_ordinals() {
    enum Expected {
        First(&'static str),
        Ids(&'static [&'static str]),
        Texts(&'static [&'static str]),
    }
    let cases = &[
        ("SELECT id, iv AS d FROM t2 ORDER BY d", Expected::Ids(&["1", "2", "3"])),
        ("SELECT id, iv AS d FROM t2 ORDER BY 2", Expected::Ids(&["1", "2", "3"])),
        (
            "SELECT c FROM (SELECT iv, count(*) AS c FROM t2 GROUP BY 1 ORDER BY 1) g ORDER BY c",
            Expected::Texts(&["1", "2"]),
        ),
        (
            "SELECT c FROM (SELECT iv AS d, count(*) AS c FROM t2 GROUP BY d) g ORDER BY c",
            Expected::Texts(&["1", "2"]),
        ),
        ("SELECT x, iv FROM t3 GROUP BY x ORDER BY x", Expected::Texts(&["a", "b", "c"])),
        (
            "SELECT count(*) FROM (SELECT iv AS x, count(*) AS c FROM t3 GROUP BY x) g",
            Expected::First("3"),
        ),
        ("SELECT iv AS x FROM t3 ORDER BY x", Expected::Texts(&["1 mon", "1 mon", "2 mons"])),
        (
            "SELECT iv AS \"Iv\", id AS \"iv\" FROM t4 ORDER BY iv",
            Expected::Texts(&["1 mon", "3 days", "2 mons"]),
        ),
        (
            "SELECT iv AS \"Iv\", id AS \"iv\" FROM t4 ORDER BY \"iv\"",
            Expected::Texts(&["1 mon", "3 days", "2 mons"]),
        ),
        (
            "CREATE TABLE t1 (i int);
             INSERT INTO t1 VALUES (1), (2), (3);
             SELECT count(*) FROM (SELECT i AS d, (i % 2) AS \"D\" FROM t1 GROUP BY d) g",
            Expected::First("3"),
        ),
    ];
    for (query, expected) in cases {
        match expected {
            Expected::First(expected) => assert_eq!(first(query), *expected, "{query}"),
            Expected::Ids(expected) => assert_eq!(ids(query), *expected, "{query}"),
            Expected::Texts(expected) => assert_eq!(texts(query), *expected, "{query}"),
        }
    }
}

// An `ORDER BY` or `GROUP BY` name is the folded name PostgreSQL compares: an
// unquoted spelling folded to lower case, a quoted one as written, matched
// against the output columns' names folded the same way.

#[test]
fn a_name_that_names_two_unequal_outputs_is_refused_like_postgresql() {
    refused_parserdb(
        "CREATE TABLE t1 (i int);
         INSERT INTO t1 VALUES (1), (2), (3);
         SELECT i AS d, (4-i) AS d FROM t1 ORDER BY d",
        "ORDER BY \"d\" is ambiguous",
    );
    refused_parserdb(
        "CREATE TABLE t1 (i int);
         INSERT INTO t1 VALUES (1), (2), (3);
         SELECT i AS D, (4-i) AS D, count(*) FROM t1 GROUP BY D",
        "GROUP BY \"d\" is ambiguous",
    );
}

// A deduplicating set operation runs on the stored text, where equivalent
// spellings of one interval are not one row, so the replica refuses it.

#[test]
fn a_union_over_an_interval_column_is_refused() {
    refused("SELECT iv FROM t2 UNION SELECT iv FROM t2", "UNION");
}

#[test]
fn a_union_all_over_an_interval_column_keeps_every_row() {
    assert_eq!(
        first("SELECT count(*) FROM (SELECT iv FROM t2 UNION ALL SELECT iv FROM t2) u"),
        "6"
    );
}

#[test]
fn a_union_over_bare_literal_values_branches_keeps_translating() {
    assert_eq!(
        first(
            "SELECT count(*) FROM (VALUES ('1 day'), ('1 day') UNION \
             VALUES ('2 days'), ('2 days')) u"
        ),
        "2"
    );
}

/// Translates `pg` and executes every emitted statement, returning the error
/// the last statement to fail answers, or `None` when every statement runs.
fn execution_error(pg: &str) -> Option<String> {
    let statements = Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}\n{pg}"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    let mut error = None;
    for statement in &statements {
        if let Err(e) =
            crate::helpers::raw_query::execute(&mut connection, &format!("{statement};"), [])
        {
            error = Some(e.to_string());
        }
    }
    error
}

#[test]
fn a_partition_by_an_interval_column_settles_on_the_key() {
    assert_eq!(
        first(
            "SELECT count(*) FROM \
             (SELECT row_number() OVER (PARTITION BY iv ORDER BY id) rn FROM t) q"
        ),
        "3"
    );
}

#[test]
fn a_union_over_a_table_branch_keeps_the_table_refusal() {
    refused_parserdb("SELECT id FROM t UNION TABLE one", "TABLE and MERGE");
}

#[test]
fn greatest_beside_a_subquery_argument_is_refused() {
    refused(
        "SELECT greatest(iv, (SELECT iv FROM n LIMIT 1)) FROM t",
        "has no SQLite form that reads",
    );
}

#[test]
fn count_distinct_over_an_interval_with_a_filter_is_refused() {
    refused("SELECT count(DISTINCT iv) FILTER (WHERE id > 0) FROM t", "FILTER or WITHIN GROUP");
}

#[test]
fn min_over_no_arguments_answers_the_sqlite_error() {
    assert!(
        execution_error("SELECT min() FROM t").is_some(),
        "SQLite has no zero-argument min, as PostgreSQL has no min()"
    );
}

#[test]
fn min_over_an_interval_with_an_over_clause_is_refused() {
    refused_parserdb("SELECT id FROM t WHERE iv < min(iv) OVER ()", "OVER clause");
}

#[test]
fn greatest_in_a_generated_column_is_refused() {
    refused(
        "CREATE TABLE gen_r (id INTEGER, g text GENERATED ALWAYS AS \
         (greatest(interval '1 day', interval '2 days')) STORED)",
        "scalar subquery",
    );
}

#[test]
fn a_check_with_a_subquery_beside_an_interval_column_is_refused() {
    refused_parserdb(
        "CREATE TABLE ck_s (iv interval, CHECK (iv = (SELECT max(iv) FROM n)))",
        "cannot use subquery in check constraint",
    );
}

#[test]
fn a_generated_column_with_an_aggregate_over_an_interval_is_refused() {
    refused_parserdb(
        "CREATE TABLE ck_g (iv interval, g text GENERATED ALWAYS AS (min(iv)) STORED)",
        "aggregate functions are not allowed in column generation expressions",
    );
}

#[test]
fn an_interval_compared_to_a_column_of_a_relation_outside_the_scope_is_refused() {
    refused_parserdb(
        "SELECT id FROM t WHERE iv = out_of_scope.iv",
        r#"missing FROM-clause entry for table "out_of_scope""#,
    );
}

#[test]
fn a_check_running_interval_arithmetic_is_refused() {
    refused(
        "CREATE TABLE q1 (iv interval, CHECK (iv + '1 day' < interval '10 days'))",
        "names an interval column outside a comparison",
    );
}

#[test]
fn a_check_on_a_plain_column_beside_an_interval_column_translates() {
    let script = "CREATE TABLE q2 (id int, iv interval, CHECK (id IN (1, 2))); INSERT INTO q2 VALUES (1, '1 day'), (2, '2 days'); SELECT id FROM q2 ORDER BY id";
    assert_eq!(ids(script), vec!["1", "2"]);
}

#[test]
fn a_foreign_key_naming_a_missing_referenced_column_is_refused() {
    refused_parserdb(
        "CREATE TABLE q5 (id int, iv interval, f int, FOREIGN KEY (f) REFERENCES t (nope))",
        "not found in table",
    );
}

#[test]
fn a_unique_on_a_plain_column_beside_an_interval_column_translates() {
    let script = "CREATE TABLE u11 (id int, iv interval, UNIQUE (id)); INSERT INTO u11 VALUES (1, '1 day'), (2, '2 days'); SELECT id FROM u11 ORDER BY id";
    assert_eq!(ids(script), vec!["1", "2"]);
}

#[test]
fn a_primary_key_on_a_plain_column_beside_an_interval_column_translates() {
    let script = "CREATE TABLE u22 (id int, iv interval, PRIMARY KEY (id)); INSERT INTO u22 VALUES (1, '1 day'), (2, '2 days'); SELECT id FROM u22 ORDER BY id";
    assert_eq!(ids(script), vec!["1", "2"]);
}

#[test]
fn an_order_by_over_equal_named_interval_outputs_keeps_the_rows() {
    let script = "SELECT count(*) FROM (SELECT greatest(iv, iv2) AS g, greatest(iv, iv2) AS g FROM t ORDER BY g)";
    assert_eq!(ids(script), vec!["3"]);
}

#[test]
fn a_foreign_key_referencing_a_plain_column_of_a_table_with_an_interval_translates() {
    let script = "CREATE TABLE u8 (id int PRIMARY KEY, iv interval); CREATE TABLE q7 (f int, FOREIGN KEY (f) REFERENCES u8 (id)); INSERT INTO u8 VALUES (1, '1 day'); INSERT INTO q7 VALUES (1); SELECT f FROM q7 ORDER BY f";
    assert_eq!(ids(script), vec!["1"]);
}
