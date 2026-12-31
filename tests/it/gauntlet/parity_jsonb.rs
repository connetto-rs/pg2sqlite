//! Parity for `jsonb` values against PostgreSQL 18: the text a value is stored
//! as, its equality, the text read out of it, and its path writes.
//!
//! PostgreSQL stores `jsonb` as a normalised document and prints it with its
//! keys in `jsonb` order. The replica holds a literal as that text, and a
//! computed value as the text SQLite's JSON functions write.

use diesel::{
    prelude::*,
    sql_types::{Nullable, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_values::postgres::PgJsonb;

use crate::helpers::{
    catalogs::BothCatalogs,
    establish_connection,
    postgres::{self as postgres_harness, Outcome},
};

const TABLE: &str = "CREATE TABLE docs (id INTEGER PRIMARY KEY, body JSONB, raw TEXT, j JSON, \
                     n NUMERIC(10,2));";

/// One write a case runs on both engines.
enum Step {
    /// A statement written out.
    Sql(&'static str),
}

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = Nullable<Text>)]
    value: Option<String>,
}

/// What PostgreSQL does with `steps` over `schema`, and the rows `queries`
/// read after them.
fn postgres(schema: &str, steps: &[Step], queries: &[&str]) -> (Vec<Outcome>, Vec<Vec<String>>) {
    let mut connection = postgres_harness::fresh_database();
    postgres_harness::apply(connection.connection(), schema).expect("apply the schema");
    let outcomes = steps
        .iter()
        .map(|step| {
            let statement = match step {
                Step::Sql(statement) => (*statement).to_owned(),
            };
            match postgres_harness::apply(connection.connection(), &statement) {
                Ok(()) => Outcome::Accepted,
                Err(_) => Outcome::Refused,
            }
        })
        .collect();
    let rows = queries
        .iter()
        .map(|query| {
            // The query under test is runtime text no typed DSL carries.
            read(diesel::sql_query(*query).load::<Row>(connection.connection()), query)
        })
        .collect();
    (outcomes, rows)
}

/// The statements `source` adds to `schema`, translated under `options`, or
/// the refusal.
fn translated(
    parserdb_only: bool,
    schema: &str,
    source: &str,
    options: &Pg2SqliteOptions,
) -> Result<Vec<String>, String> {
    let translate = |sql: &str| {
        let batch = BothCatalogs::default().sql(sql)?;
        if parserdb_only {
            batch.batch().translate_to_sql(options)
        } else {
            batch.translate_to_sql(options)
        }
    };
    let before = translate(schema)
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"))
        .into_vec()
        .len();
    translate(&format!("{schema}{source}"))
        .map(|script| script.into_vec().split_off(before))
        .map_err(|error| error.to_string())
}

/// What the replica does with the same `steps` and `queries`.
fn sqlite(
    parserdb_only: bool,
    schema: &str,
    steps: &[Step],
    queries: &[&str],
) -> (Vec<Outcome>, Vec<Vec<String>>) {
    let options = Pg2SqliteOptions::default();
    let mut connection: SqliteConnection = establish_connection();
    for statement in translated(parserdb_only, "", schema, &options)
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"))
    {
        // The schema is translator output, a runtime string.
        diesel::sql_query(&statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    let outcomes = steps
        .iter()
        .map(|step| {
            let (source, value): (&str, Option<&str>) = match step {
                Step::Sql(statement) => (*statement, None),
            };
            let Ok(statements) = translated(parserdb_only, schema, &format!("{source};"), &options)
            else {
                return Outcome::Refused;
            };
            let applied = statements.iter().try_for_each(|statement| {
                // A translated statement is a runtime string, and the bound
                // value is what an application binds to it.
                let query = diesel::sql_query(statement);
                match value {
                    Some(value) => query.bind::<Text, _>(value).execute(&mut connection),
                    None => query.execute(&mut connection),
                }
                .map(drop)
            });
            Outcome::of(&applied)
        })
        .collect();
    let rows = queries
        .iter()
        .map(|query| {
            let mut statements = translated(parserdb_only, schema, &format!("{query};"), &options)
                .unwrap_or_else(|error| panic!("pg2sqlite refused {query}: {error}"));
            let statement = statements.pop().expect("the translated query");
            // The translated query is a runtime string.
            read(diesel::sql_query(&statement).load::<Row>(&mut connection), &statement)
        })
        .collect();
    (outcomes, rows)
}

fn read(rows: QueryResult<Vec<Row>>, query: &str) -> Vec<String> {
    rows.unwrap_or_else(|error| panic!("{query}: {error}"))
        .into_iter()
        .map(|row| row.value.unwrap_or_else(|| "NULL".to_owned()))
        .collect()
}

/// `row` as PostgreSQL prints it when it is a `jsonb` document, whose
/// whitespace and place of an added key the replica leaves as SQLite writes
/// them.
fn as_document(row: &str) -> String {
    PgJsonb::parse(row).map_or_else(|_| row.to_owned(), |document| document.to_string())
}

/// Runs `steps` and `queries` on both engines, asserts they agree once `read`
/// is applied to the replica's rows, and answers PostgreSQL's rows.
fn assert_parity(
    parserdb_only: bool,
    schema: &str,
    steps: &[Step],
    queries: &[&str],
    read: fn(&str) -> String,
) -> Vec<Vec<String>> {
    let (source_outcomes, source_rows) = postgres(schema, steps, queries);
    let (replica_outcomes, replica_rows) = sqlite(parserdb_only, schema, steps, queries);
    assert_eq!(replica_outcomes, source_outcomes, "the writes' outcomes differ");
    for ((query, replica), source) in queries.iter().zip(&replica_rows).zip(&source_rows) {
        let replica: Vec<String> = replica.iter().map(|row| read(row)).collect();
        assert_eq!(&replica, source, "{query}");
    }
    source_rows
}

#[test]
fn literals_are_stored_as_postgresql_prints_them() {
    let rows = assert_parity(
        true,
        TABLE,
        &[
            Step::Sql(r#"INSERT INTO docs (id, body) VALUES (1, '{"b":2,"a":1,"a":3}')"#),
            Step::Sql(
                r#"INSERT INTO docs (id, body) VALUES (2, ' [ 1 , {"bb" : null, "a": [true, false]} ] ')"#,
            ),
            Step::Sql(
                r#"INSERT INTO docs (id, body) VALUES (3, '{"n": [1.50, 1e2, 1E-2, -0.0, 0.000, 123456789012345678901234567890, 1e400]}')"#,
            ),
            Step::Sql(
                r#"INSERT INTO docs (id, body) VALUES (4, '{"é": "\u00e9\n\t\"\\\/\u0001", "\ud83d\ude00": "😀", "": 0, "q": "it''s"}')"#,
            ),
            Step::Sql(r#"INSERT INTO docs (id, body) VALUES (5, '"top"')"#),
            Step::Sql("INSERT INTO docs (id, body) VALUES (6, 'null')"),
            Step::Sql("INSERT INTO docs (id, body) VALUES (7, '[]'), (8, '{}'), (9, '-12.3400')"),
            Step::Sql(r#"INSERT INTO docs (id, body) VALUES (10, '{"a":1,}')"#),
            Step::Sql(r#"INSERT INTO docs (id, body) VALUES (11, '"\u0000"')"#),
        ],
        &["SELECT body::text AS value FROM docs ORDER BY id"],
        str::to_owned,
    );
    assert_eq!(rows[0][0], r#"{"a": 3, "b": 2}"#);
    assert_eq!(rows[0][1], r#"[1, {"a": [true, false], "bb": null}]"#);
    assert_eq!(rows[0][4], r#""top""#);
}

const VALUES: &[Step] = &[Step::Sql(
    r#"INSERT INTO docs (id, body) VALUES (1, '1'), (2, '2'), (3, '2.50'), (4, '"a"'), (5, '"B"'), (6, '[]'), (7, 'null'), (8, '{"a":1}'), (9, '{ "a" : 1 }'), (10, '[1, 2]'), (11, 'true'), (12, '[]'), (13, '{"b": 1}'), (14, '{"a": 1, "b": 2}'), (15, '{"b": 2, "a": 1}'), (16, NULL)"#,
)];

/// Every number of the fixture has one spelling, since the replica compares
/// the text of the documents.
#[test]
fn comparisons_follow_jsonb_equality_and_refuse_its_order() {
    assert_parity(
        false,
        TABLE,
        VALUES,
        &[
            "SELECT id::text AS value FROM docs WHERE body = '2.50' ORDER BY id",
            r#"SELECT id::text AS value FROM docs WHERE body = '{"b":2,"a":1}' ORDER BY id"#,
            r#"SELECT id::text AS value FROM docs WHERE body <> '{"a": 1}' ORDER BY id"#,
            r#"SELECT id::text AS value FROM docs WHERE body IS DISTINCT FROM '{"a":1}' ORDER BY id"#,
            r#"SELECT id::text AS value FROM docs WHERE body IN ('2', '{"a": 1}') ORDER BY id"#,
            "SELECT a.id::text AS value FROM docs a JOIN docs b ON a.body = b.body AND a.id < b.id \
         ORDER BY a.id, b.id",
            "SELECT CASE body WHEN '1' THEN 'one' ELSE 'other' END AS value FROM docs ORDER BY id",
        ],
        str::to_owned,
    );
    for condition in ["body < '2'", "body BETWEEN '1' AND '\"a\"'"] {
        let query = format!("SELECT id::text AS value FROM docs WHERE {condition};");
        let refusal =
            translated(false, TABLE, &query, &Pg2SqliteOptions::default()).expect_err(condition);
        assert!(refusal.contains("orders jsonb values"), "{condition}: {refusal}");
    }
}

/// Documents holding both keys, one and none, and an absent one.
const KEYED: &[Step] = &[Step::Sql(
    r#"INSERT INTO docs (id, body) VALUES (1, '{"b": 1, "c": null}'), (2, '{"b": {"c": 1}}'), (3, '{}'), (4, NULL)"#,
)];

/// PostgreSQL answers `NULL` for a key looked up in a `NULL` document, so
/// neither the test nor its negation holds.
#[test]
fn key_tests_over_a_null_document_answer_null() {
    let tests = [
        "body ? 'b'",
        "body ?| ARRAY['b', 'c']",
        "body ?| ARRAY['z']",
        "body ?& ARRAY['b', 'c']",
        "(body -> 'b') ? 'c'",
        "(SELECT d.body FROM docs d WHERE d.id = docs.id) ? 'b'",
        "(SELECT d.body FROM docs d WHERE d.id = docs.id) ?& ARRAY['b', 'c']",
    ];
    let queries: Vec<String> = tests
        .iter()
        .flat_map(|test| {
            [
                format!(
                    "SELECT CASE WHEN ({test}) IS NULL THEN 'null' WHEN {test} THEN 'yes' \
                     ELSE 'no' END AS value FROM docs ORDER BY id"
                ),
                format!("SELECT id::text AS value FROM docs WHERE NOT ({test}) ORDER BY id"),
            ]
        })
        .collect();
    let queries: Vec<&str> = queries.iter().map(String::as_str).collect();
    let rows = assert_parity(false, TABLE, KEYED, &queries, str::to_owned);
    assert_eq!(rows[0], ["yes", "yes", "no", "null"]);
}

/// Text found as a key, as an element and as the document, beside nested,
/// numeric and escaped look-alikes.
const HOLDING: &[Step] = &[Step::Sql(
    r#"INSERT INTO docs (id, body) VALUES (1, '{"k": 1}'), (2, '["k"]'), (3, '"k"'), (4, '{"a\"b": 1}'), (5, '["a\"b", "k"]'), (6, '[["k"], {"k": 1}]'), (7, '{"x": "k"}'), (8, '[1, null, true]'), (9, '1'), (10, 'null'), (11, '[]'), (12, '{"a\\b": null, "": 2}'), (13, NULL)"#,
)];

#[test]
fn key_tests_find_elements_strings_and_any_key() {
    let tests = [
        "body ? 'k'",
        r#"body ? 'a"b'"#,
        r"body ? 'a\b'",
        "body ? ''",
        "body ? '1'",
        "body ? 'null'",
        r#"body ?| ARRAY['z', 'a"b']"#,
        r#"body ?& ARRAY['k', 'a"b']"#,
        "(body -> 'x') ? 'k'",
    ];
    let mut queries: Vec<String> = tests
        .iter()
        .map(|test| {
            format!(
                "SELECT CASE WHEN ({test}) IS NULL THEN 'null' WHEN {test} THEN 'yes' ELSE 'no' \
                 END AS value FROM docs ORDER BY id"
            )
        })
        .collect();
    queries.extend(
        [
            // A document named like a column of the walk.
            "SELECT id::text AS value FROM (SELECT id, body AS value FROM docs) d \
             WHERE value ? 'k' ORDER BY id",
            "SELECT id::text AS value FROM (SELECT id, body AS json FROM docs) d \
             WHERE d.json ? 'k' ORDER BY id",
            // A document an aggregate computes.
            "SELECT CASE WHEN jsonb_agg(body ->> 'x') ? 'k' THEN 'yes' ELSE 'no' END AS value \
             FROM docs",
            "SELECT (id % 2)::text AS value FROM docs GROUP BY id % 2 \
             HAVING jsonb_agg(body ->> 'x') ? 'k' ORDER BY 1",
        ]
        .map(str::to_owned),
    );
    let queries: Vec<&str> = queries.iter().map(String::as_str).collect();
    let rows = assert_parity(false, TABLE, HOLDING, &queries, str::to_owned);
    assert_eq!(
        rows[0],
        ["yes", "yes", "yes", "no", "yes", "no", "no", "no", "no", "no", "no", "no", "null"]
    );
}

/// The table's own columns are named like those of the walk.
#[test]
fn a_key_check_judges_arrays_and_strings() {
    assert_parity(
        true,
        "CREATE TABLE docs (key INTEGER PRIMARY KEY, type JSONB CHECK (type ? 'k'), atom JSONB, \
         CONSTRAINT pair CHECK (atom ?& ARRAY['a', 'b'] OR key > 100));",
        &[
            Step::Sql(r#"INSERT INTO docs VALUES (1, '["k"]', '["b", "a"]')"#),
            Step::Sql(r#"INSERT INTO docs VALUES (2, '"k"', '{"a": 1, "b": 2}')"#),
            Step::Sql(r#"INSERT INTO docs VALUES (3, '[["k"]]', NULL)"#),
            Step::Sql(r#"INSERT INTO docs VALUES (4, NULL, '["a"]')"#),
            Step::Sql(r#"INSERT INTO docs VALUES (101, NULL, '["a"]')"#),
            Step::Sql(r#"UPDATE docs SET type = '["z"]' WHERE key = 1"#),
            Step::Sql(r#"UPDATE docs SET type = '{"k": 0}' WHERE key = 2"#),
        ],
        &[
            "SELECT key::text AS value FROM docs ORDER BY key",
            "SELECT type::text AS value FROM docs ORDER BY key",
        ],
        str::to_owned,
    );
}

/// The keys are written into the lookup and a document that is not a column is
/// read into it once.
#[test]
fn a_key_test_over_unknown_keys_or_a_volatile_document_is_refused() {
    for (test, reason) in [
        ("body ? id::text", "single-quoted string literal key"),
        ("body ?| ARRAY[id::text]", "ARRAY literal of string literals"),
        ("body ?& ARRAY['k', id::text]", "ARRAY literal of string literals"),
        ("(CASE WHEN random() > 0.5 THEN body END) ? 'k'", "random()"),
    ] {
        let query = format!("SELECT {test} FROM docs;");
        let refusal =
            translated(false, TABLE, &query, &Pg2SqliteOptions::default()).expect_err(test);
        assert!(refusal.contains(reason), "{test}: {refusal}");
    }
}

/// SQLite holds no subquery in these, so the key test has no form there.
#[test]
fn a_key_test_outside_a_query_is_refused() {
    for statement in [
        "CREATE INDEX held ON docs (id) WHERE body ? 'k';",
        "CREATE TABLE more (body JSONB, held BOOLEAN GENERATED ALWAYS AS (body ? 'k') STORED);",
        "ALTER TABLE docs ADD COLUMN more JSONB CHECK (more ? 'k');",
        "CREATE DOMAIN keyed AS JSONB CHECK (VALUE ? 'k'); CREATE TABLE more (body keyed);",
    ] {
        let refusal =
            translated(false, TABLE, statement, &Pg2SqliteOptions::default()).expect_err(statement);
        assert!(refusal.contains("subquery"), "{statement}: {refusal}");
    }
    let refusal = translated(
        false,
        TABLE,
        "SELECT (jsonb_agg(body) OVER ()) ? 'k' FROM docs;",
        &Pg2SqliteOptions::default(),
    )
    .expect_err("a window function");
    assert!(refusal.contains("derived table"), "{refusal}");
}

/// A `CHECK` refuses a row on false alone, so a `NULL` document passes.
#[test]
fn a_key_check_takes_a_null_document() {
    assert_parity(
        true,
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, body JSONB, CHECK (body ? 'b'), \
         CHECK ((body -> 'b') ?| ARRAY['c', 'd']));",
        &[
            Step::Sql("INSERT INTO docs (id, body) VALUES (1, NULL)"),
            Step::Sql(r#"INSERT INTO docs (id, body) VALUES (2, '{"b": {"c": 1}}')"#),
            Step::Sql(r#"INSERT INTO docs (id, body) VALUES (3, '{"b": {}}')"#),
            Step::Sql("INSERT INTO docs (id, body) VALUES (4, '{}')"),
        ],
        &["SELECT id::text AS value FROM docs ORDER BY id"],
        str::to_owned,
    );
}

/// `IS JSON` and its shapes answer `NULL` for a `NULL` text, negated or not.
#[test]
fn json_shape_tests_over_a_null_text_answer_null() {
    let mut queries = Vec::new();
    for shape in ["", " VALUE", " OBJECT", " ARRAY", " SCALAR"] {
        for test in [format!("IS JSON{shape}"), format!("IS NOT JSON{shape}")] {
            for text in ["raw", "(raw || '')", "(SELECT d.raw FROM docs d WHERE d.id = docs.id)"] {
                queries.push(format!(
                    "SELECT CASE WHEN {text} {test} IS NULL THEN 'null' WHEN {text} {test} \
                     THEN 'yes' ELSE 'no' END AS value FROM docs ORDER BY id"
                ));
            }
            queries
                .push(format!("SELECT id::text AS value FROM docs WHERE raw {test} ORDER BY id"));
        }
    }
    let queries: Vec<&str> = queries.iter().map(String::as_str).collect();
    assert_parity(
        false,
        TABLE,
        &[Step::Sql(
            r#"INSERT INTO docs (id, raw) VALUES (1, '{"a": 1}'), (2, '[1]'), (3, '7'), (4, 'null'), (5, 'not json'), (6, ''), (7, NULL)"#,
        )],
        &queries,
        str::to_owned,
    );
}

const COMPUTED_DEFAULTS: &str = r#"CREATE TABLE docs (id INTEGER PRIMARY KEY, j JSON, built JSONB DEFAULT json_build_object('b', 1, 'a', 2.0), converted JSONB DEFAULT '{"b":1,"a":2.50}'::json, mirrored JSONB GENERATED ALWAYS AS (j) STORED);"#;

/// SQLite runs a default or a generated column of an untrusted schema only over
/// functions it holds innocuous.
#[test]
fn computed_defaults_and_generated_columns_run_where_the_schema_is_untrusted() {
    let mut connection: SqliteConnection = establish_connection();
    diesel::sql_query("PRAGMA trusted_schema = OFF")
        .execute(&mut connection)
        .expect("distrust the schema");
    for statement in
        translated(false, "", COMPUTED_DEFAULTS, &Pg2SqliteOptions::default()).expect("translate")
    {
        // The schema is translator output, a runtime string.
        diesel::sql_query(&statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    diesel::sql_query(r#"INSERT INTO docs (id, j) VALUES (1, '{"b": 1}')"#)
        .execute(&mut connection)
        .expect("the defaults and the generated column run");
}

/// `->>`, `#>>` and `jsonb_extract_path_text` answer text for every value
/// kind: a string's contents, the printed value for a number, a boolean, an
/// object or an array, and NULL for `null` and for a missing key.
#[test]
fn text_extraction_answers_postgresql_text_for_every_value_kind() {
    let rows = assert_parity(
        false,
        TABLE,
        &[Step::Sql(
            r#"INSERT INTO docs (id, body) VALUES
                (1, '{"k": "a\nb \"q\" é"}'), (2, '{"k": "8"}'), (3, '{"k": 7}'),
                (4, '{"k": 1.50}'), (5, '{"k": 1e2}'), (6, '{"k": -0}'),
                (7, '{"k": 123456789012345678901234567890}'), (8, '{"k": 1e400}'),
                (9, '{"k": true}'), (10, '{"k": false}'), (11, '{"k": null}'),
                (12, '{"k": {"b": 1, "a": [1, 2]}}'), (13, '{"k": [1, "x"]}'), (14, '{}')"#,
        )],
        &[
            "SELECT body ->> 'k' AS value FROM docs ORDER BY id",
            "SELECT body #>> '{k}' AS value FROM docs ORDER BY id",
            "SELECT jsonb_build_object('w', body) #>> '{w,k}' AS value FROM docs ORDER BY id",
            "SELECT jsonb_build_array(body -> 'k') #>> '{0}' AS value FROM docs ORDER BY id",
            "SELECT (body -> 'k') #>> '{}' AS value FROM docs ORDER BY id",
            "SELECT jsonb_extract_path_text(body, 'k') AS value FROM docs ORDER BY id",
            "SELECT jsonb_build_object('w', body) ->> 'w' AS value FROM docs ORDER BY id",
            "SELECT id::text AS value FROM docs \
             WHERE body ->> 'k' IN ('7', 'true', 'false', '1.50', '100', '0') ORDER BY id",
            "SELECT id::text AS value FROM docs WHERE body #>> '{k}' = '7' ORDER BY id",
            "SELECT id::text AS value FROM docs \
             WHERE jsonb_extract_path_text(body, 'k') = '123456789012345678901234567890' \
             ORDER BY id",
        ],
        as_document,
    );
    assert_eq!(rows[0][0], "a\nb \"q\" é");
    assert_eq!(rows[0][3..5], ["1.50", "100"]);
    assert_eq!(
        rows[0][8..14],
        ["true", "false", "NULL", r#"{"a": [1, 2], "b": 1}"#, r#"[1, "x"]"#, "NULL"]
    );
    assert_eq!(rows[7], ["3", "4", "5", "6", "9", "10"]);
}

/// One document per value kind, in `body` as `jsonb` and in `j` as `json`
/// spelled without whitespace, which PostgreSQL's `json` keeps as written and
/// SQLite's JSON functions drop.
const KINDS: Step = Step::Sql(
    r#"INSERT INTO docs (id, body, j) VALUES
       (1, '{"a": "x"}', '{"a":"x"}'),
       (2, '{"a": 7}', '{"a":7}'),
       (3, '{"a": 1.50}', '{"a":1.50}'),
       (4, '{"a": true}', '{"a":true}'),
       (5, '{"a": null}', '{"a":null}'),
       (6, '{"a": {"c": [1, 2.0], "b": 1.50}}', '{"a":{"c":[1,2.0],"b":1.50}}'),
       (7, '{"a": [10, "y", null]}', '{"a":[10,"y",null]}'),
       (8, '{}', '{}'),
       (9, '[{"a": 1}]', '[{"a":1}]'),
       (10, '{"a.b": 1, "a\"b": 2, "$x": 3, "": 4, " 1": 5, "a\\b": 6}', '{"a.b":1,"a\"b":2,"$x":3,"":4," 1":5,"a\\b":6}')"#,
);

/// The keys of the `id = 10` document, one per spelling SQLite could read as
/// something other than that key, and the indexes of the `id = 7` array.
const KEYS: &str = r#"CREATE TABLE keys (id INTEGER PRIMARY KEY, k TEXT);
    INSERT INTO keys VALUES (0, 'a.b'), (1, 'a"b'), (2, '$x'), (3, ''), (4, ' 1'), (5, 'a\b');"#;

#[test]
fn json_paths_preserve_keys_and_write_failures() {
    let cases: &[(&str, &str, &[Step], &[&str])] = &[
        (
            "the_arrows_read_every_key_as_that_key",
            &format!("{TABLE}{KEYS}"),
            &[KINDS],
            &[
                "SELECT (body -> 'a.b')::text || (body -> 'a\"b')::text || (body -> '$x')::text \
             || (body -> '')::text || (body -> ' 1')::text || (body -> 'a\\b')::text AS value \
             FROM docs WHERE id = 10",
                "SELECT (body ->> 'a.b') || (body ->> 'a\"b') || (body ->> '$x') || (body ->> '') \
             || (body ->> ' 1') || (body ->> 'a\\b') AS value FROM docs WHERE id = 10",
                "SELECT (j -> 'a\"b')::text || (j -> '$x')::text || (j -> '')::text \
             || (j ->> 'a\\b') AS value FROM docs WHERE id = 10",
                "SELECT (body #> '{\"a\\\\b\"}')::text || jsonb_extract_path(body, 'a\\b')::text \
             AS value FROM docs WHERE id = 10",
                "SELECT k.id::text || ' ' || coalesce((d.body -> k.k)::text, 'NULL') || ' ' \
             || coalesce(d.body ->> k.k, 'NULL') AS value FROM docs d, keys k WHERE d.id = 10 \
             ORDER BY k.id",
                "SELECT coalesce((d.body -> 'a' -> k.id)::text, 'NULL') AS value FROM docs d, keys k \
             WHERE d.id = 7 ORDER BY k.id",
            ],
        ),
        (
            "path_literals_read_quoted_elements_as_postgresql_does",
            TABLE,
            &[KINDS],
            &[
                r#"SELECT jsonb_set(body, '{"a\\b"}', '9')::text AS value FROM docs WHERE id = 10"#,
                r#"SELECT jsonb_set(body, '{"a\"b"}', '9')::text AS value FROM docs WHERE id = 10"#,
                r#"SELECT jsonb_set(body, '{"a,b"}', '9')::text AS value FROM docs WHERE id = 10"#,
                r#"SELECT jsonb_set(body, '{" a "}', '9')::text AS value FROM docs WHERE id = 10"#,
                r#"SELECT (body #- '{"a\\b"}')::text AS value FROM docs WHERE id = 10"#,
                r#"SELECT (body #- '{"a\"b"}')::text AS value FROM docs WHERE id = 10"#,
                r#"SELECT (body #- '{"a.b"}')::text AS value FROM docs WHERE id = 10"#,
                "SELECT (body #- '{}')::text AS value FROM docs WHERE id = 10",
                "SELECT (body #> '{a,\"1\"}')::text || (body #>> '{a, \"0\"}') AS value FROM docs \
             WHERE id = 7",
            ],
        ),
        (
            "path_writes_fail_where_postgresql_fails",
            TABLE,
            &[
                KINDS,
                Step::Sql("UPDATE docs SET body = jsonb_set(body, '{a,x}', '9') WHERE id = 7"),
                Step::Sql(
                    "UPDATE docs SET body = jsonb_set(body, '{a,x}', '9', false) WHERE id = 7",
                ),
                Step::Sql("UPDATE docs SET body = jsonb_insert(body, '{a,x}', '9') WHERE id = 7"),
                Step::Sql("UPDATE docs SET body = body #- '{a,x}' WHERE id = 7"),
                Step::Sql("UPDATE docs SET body = jsonb_set(body, '{x}', '9') WHERE id = 9"),
                Step::Sql("UPDATE docs SET body = body #- '{x}' WHERE id = 9"),
                Step::Sql("UPDATE docs SET body = jsonb_set(body, '{a,c,x}', '9') WHERE id = 6"),
                Step::Sql("UPDATE docs SET body = jsonb_set(body -> 'a', '{x}', '9') WHERE id = 2"),
                Step::Sql(
                    "UPDATE docs SET body = jsonb_insert(body -> 'a', '{x}', '9') WHERE id = 2",
                ),
                Step::Sql("UPDATE docs SET body = (body -> 'a') #- '{x}' WHERE id = 2"),
                Step::Sql("UPDATE docs SET body = (body -> 'a') #- '{}' WHERE id = 2"),
                Step::Sql(
                    "UPDATE docs SET body = jsonb_set(body, '{a,x}', '9') WHERE id IN (1, 2, 8)",
                ),
                Step::Sql("UPDATE docs SET body = body #- '{a,b,x}' WHERE id IN (3, 6, 8)"),
                Step::Sql("UPDATE docs SET body = jsonb_set(body, '{a,c,x}', '9') WHERE id = 8"),
            ],
            &["SELECT coalesce(body::text, 'NULL') AS value FROM docs ORDER BY id"],
        ),
        (
            "path_writes_take_the_empty_path_and_a_null_value_as_postgresql_does",
            TABLE,
            &[
                KINDS,
                Step::Sql("UPDATE docs SET body = jsonb_set(body -> 'a', '{}', '9') WHERE id = 2"),
                Step::Sql(
                    "UPDATE docs SET body = jsonb_insert(body -> 'a', '{}', '9') WHERE id = 2",
                ),
                Step::Sql("UPDATE docs SET body = jsonb_set(body, '{}', '9') WHERE id IN (6, 9)"),
                Step::Sql("UPDATE docs SET body = jsonb_insert(body, '{}', '9') WHERE id = 7"),
                Step::Sql("UPDATE docs SET body = jsonb_set(body -> 'a', '{}', NULL) WHERE id = 3"),
                Step::Sql(
                    "UPDATE docs SET body = jsonb_set(body, '{a}', body -> 'z') WHERE id = 1",
                ),
                Step::Sql("UPDATE docs SET body = jsonb_insert(body, '{b}', NULL) WHERE id = 8"),
            ],
            &[
                "SELECT coalesce(body::text, 'NULL') AS value FROM docs ORDER BY id",
                "SELECT coalesce(jsonb_set(body, '{a}', NULL, false)::text, 'NULL') AS value \
             FROM docs ORDER BY id",
            ],
        ),
    ];
    for (case_name, schema, steps, queries) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_parity(false, schema, steps, queries, as_document);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}

/// PostgreSQL reads a `jsonb` document that is one value as an array of it, at
/// an index and nowhere else, and does not for `json`.
#[test]
fn an_index_reads_a_lone_value_as_the_element_of_an_array() {
    const LONE: &[Step] = &[Step::Sql(
        r#"INSERT INTO docs (id, body) VALUES (1, '"k"'), (2, '1.50'), (3, 'true'), (4, 'null'), (5, NULL), (6, '[7, "a"]'), (7, '{"0": "zero"}'), (8, '[]'), (9, '{}'), (10, '[["b"]]')"#,
    )];
    let queries: Vec<String> = [
        "body -> 0",
        "body -> -1",
        "body -> 1",
        "body -> -2",
        "body ->> 0",
        "body ->> -1",
        "body ->> 1",
        "body -> 0 -> 0",
        "body -> 0 ->> 0",
        "body -> (id % 2)",
        "body ->> (id % 2)",
        "body -> '0'",
        "body #> '{0}'",
        "body #>> '{0}'",
        "(SELECT d.body FROM docs d WHERE d.id = docs.id) -> 0",
        "body::text::json -> 0",
        "body::text::json ->> 0",
    ]
    .iter()
    .map(|read| format!("SELECT coalesce(({read})::text, 'none') AS value FROM docs ORDER BY id"))
    .chain([
        "SELECT max(coalesce((body -> 0)::text, 'none')) AS value FROM docs GROUP BY body -> 0 \
         ORDER BY 1"
            .to_owned(),
        "SELECT coalesce(jsonb_agg(id ORDER BY id) ->> 0, 'none') AS value FROM docs".to_owned(),
        "SELECT coalesce(upper(((SELECT d.body FROM docs d WHERE d.id = docs.id) -> 0)::text), 'none') \
         AS value FROM docs ORDER BY id"
            .to_owned(),
    ])
    .collect();
    let queries: Vec<&str> = queries.iter().map(String::as_str).collect();
    let rows = assert_parity(false, TABLE, LONE, &queries, str::to_owned);
    assert_eq!(rows[0][..5], ["\"k\"", "1.50", "true", "null", "none"]);
}

/// A subquery keeps its type in the expressions the translation rewrites a copy
/// of, the `WITH` queries around it included.
#[test]
fn a_subquery_keeps_its_type_in_a_rewritten_expression() {
    const DOCS: &[Step] = &[Step::Sql(
        r#"INSERT INTO docs (id, body, n) VALUES (1, '"k"', 1.50), (2, '"b"', 0.25), (3, '[7]', 12.00), (4, NULL, NULL)"#,
    )];
    let element = "((SELECT d.body FROM docs d WHERE d.id = docs.id) -> 0)::text";
    let amount = "(SELECT d.n FROM docs d WHERE d.id = docs.id)";
    let distinct = |value: &str| {
        format!(
            "SELECT s.value FROM (SELECT DISTINCT ON (id) id, coalesce(({value})::text, 'none') AS \
             value FROM docs ORDER BY id) s ORDER BY s.id"
        )
    };
    let queries = [
        format!(
            "SELECT (row_number() OVER (ORDER BY {element}, id))::text AS value FROM docs ORDER BY id"
        ),
        format!(
            "SELECT (count(*) OVER (PARTITION BY {element}))::text AS value FROM docs ORDER BY id"
        ),
        distinct(element),
        distinct(&format!("CASE WHEN {amount} = 1.5 THEN 'same' ELSE 'other' END")),
        format!(
            "WITH c AS (SELECT id, body AS held FROM docs) {}",
            distinct("((SELECT c.held FROM c WHERE c.id = docs.id) -> 0)::text")
        ),
        format!(
            "WITH docs AS (SELECT id, body::text::json AS body FROM docs) {}",
            distinct(element)
        ),
    ];
    let queries: Vec<&str> = queries.iter().map(String::as_str).collect();
    let rows = assert_parity(false, TABLE, DOCS, &queries, str::to_owned);
    assert_eq!(rows[1], ["1", "1", "1", "1"]);
    assert_eq!(rows[2], ["\"k\"", "\"b\"", "7", "none"]);
    assert_eq!(rows[5], ["none", "none", "7", "none"]);
}
