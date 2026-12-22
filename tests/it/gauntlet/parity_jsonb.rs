//! Parity for `jsonb` values against PostgreSQL 18: the text a value is stored
//! as, and its equality, `UNIQUE`, `DISTINCT`, `GROUP BY` and `ORDER BY`,
//! whether the value is written as a literal, bound as a parameter, or
//! computed in SQL.
//!
//! PostgreSQL stores `jsonb` as a normalised document, prints it with its keys
//! in `jsonb` order, and compares numbers by value, so `1.0` equals `1` while
//! each prints as written.

use diesel::{
    prelude::*,
    sql_types::{Nullable, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    catalogs::BothCatalogs,
    establish_connection, jsonb_functions,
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

fn options() -> Pg2SqliteOptions {
    jsonb_functions::with_functions(Pg2SqliteOptions::default())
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
    let options = options();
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

/// Runs `steps` and `queries` on both engines, asserts they agree, and
/// answers PostgreSQL's rows.
fn assert_parity(
    parserdb_only: bool,
    schema: &str,
    steps: &[Step],
    queries: &[&str],
) -> Vec<Vec<String>> {
    let (source_outcomes, source_rows) = postgres(schema, steps, queries);
    let (replica_outcomes, replica_rows) = sqlite(parserdb_only, schema, steps, queries);
    assert_eq!(replica_outcomes, source_outcomes, "the writes' outcomes differ");
    for ((query, replica), source) in queries.iter().zip(&replica_rows).zip(&source_rows) {
        assert_eq!(replica, source, "{query}");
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
    );
    assert_eq!(rows[0][0], r#"{"a": 3, "b": 2}"#);
    assert_eq!(rows[0][1], r#"[1, {"a": [true, false], "bb": null}]"#);
    assert_eq!(rows[0][4], r#""top""#);
}

const VALUES: &[Step] = &[Step::Sql(
    r#"INSERT INTO docs (id, body) VALUES (1, '1'), (2, '1.0'), (3, '1.00'), (4, '2'), (5, '"a"'), (6, '"B"'), (7, '[]'), (8, 'null'), (9, '{"a":1}'), (10, '{"a":1.0}'), (11, '[1, 2]'), (12, 'true'), (13, '[]'), (14, '{"b": 1}'), (15, '{"a": 1, "b": 2}')"#,
)];

#[test]
fn comparisons_follow_jsonb_equality_and_order() {
    assert_parity(
        false,
        TABLE,
        VALUES,
        &[
            "SELECT id::text AS value FROM docs WHERE body = '1.00' ORDER BY id",
            r#"SELECT id::text AS value FROM docs WHERE body = '{"a": 1.000}' ORDER BY id"#,
            r#"SELECT id::text AS value FROM docs WHERE body <> '{"a": 1.000}' ORDER BY id"#,
            r#"SELECT id::text AS value FROM docs WHERE body IS DISTINCT FROM '{"a": 1.0}' ORDER BY id"#,
            r#"SELECT id::text AS value FROM docs WHERE body IN ('2.0', '{"a": 1}') ORDER BY id"#,
            "SELECT id::text AS value FROM docs WHERE body < '2' ORDER BY id",
            "SELECT id::text AS value FROM docs WHERE body BETWEEN '1' AND '\"a\"' ORDER BY id",
            "SELECT a.id::text AS value FROM docs a JOIN docs b ON a.body = b.body AND a.id < b.id \
         ORDER BY a.id, b.id",
            "SELECT CASE body WHEN '1.0' THEN 'one' ELSE 'other' END AS value FROM docs ORDER BY id",
        ],
    );
}

const COMPUTED_DEFAULTS: &str = r#"CREATE TABLE docs (id INTEGER PRIMARY KEY, j JSON, built JSONB DEFAULT json_build_object('b', 1, 'a', 2.0), converted JSONB DEFAULT '{"b":1,"a":2.50}'::json, mirrored JSONB GENERATED ALWAYS AS (j) STORED);"#;

/// The function sits in defaults and generated columns, which SQLite runs only
/// for a function registered as innocuous once the schema is untrusted.
#[test]
fn the_function_runs_where_the_schema_is_untrusted() {
    let mut connection: SqliteConnection = establish_connection();
    diesel::sql_query("PRAGMA trusted_schema = OFF")
        .execute(&mut connection)
        .expect("distrust the schema");
    for statement in translated(false, "", COMPUTED_DEFAULTS, &options()).expect("translate") {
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
    );
    assert_eq!(rows[0][0], "a\nb \"q\" é");
    assert_eq!(rows[0][3..5], ["1.50", "100"]);
    assert_eq!(
        rows[0][8..14],
        ["true", "false", "NULL", r#"{"a": [1, 2], "b": 1}"#, r#"[1, "x"]"#, "NULL"]
    );
    assert_eq!(rows[7], ["3", "4", "5", "6", "9", "10"]);
}

/// Missing host support refuses a `JSONB` column with registration
/// instructions.
#[test]
fn a_jsonb_column_without_named_functions_is_refused() {
    let error = translated(false, "", TABLE, &Pg2SqliteOptions::default())
        .expect_err("JSONB requires registered host support");
    assert!(error.contains("jsonb"), "{error}");
    assert!(error.contains("with_jsonb_functions"), "{error}");
    assert!(error.contains("JsonbFunctions::register"), "{error}");
}

/// Reversed canonicalisation returns PostgreSQL's canonical document text.
#[test]
fn the_canonicalising_function_reverses_to_postgresql_text() {
    let translator = BothCatalogs::default().sql(TABLE).expect("parse schema");
    let reversed = translator
        .reverse_sql(
            r#"SELECT CAST(pg_jsonb('{"b":2,"a":1.00,"a":3}') AS TEXT) AS value"#,
            &options(),
        )
        .expect("reverse canonical function");
    let query = reversed.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    let (_, rows) = postgres(TABLE, &[], &[&query]);
    assert_eq!(rows, [vec![r#"{"a": 3, "b": 2}"#.to_owned()]]);
}

/// The text function reverses to the text PostgreSQL extracts, so a
/// translated `->>` read comes back answering the same rows.
#[test]
fn the_text_function_reverses_to_postgresql_text() {
    let translator = BothCatalogs::default().sql(TABLE).expect("parse schema");
    let reversed = translator
        .reverse_sql(
            r#"SELECT pg_jsonb_text(body -> 'k') AS value FROM docs
               UNION ALL SELECT pg_jsonb_text('"a\nb"') UNION ALL SELECT pg_jsonb_text('true')"#,
            &options(),
        )
        .expect("reverse the text function");
    let query = reversed.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    let (_, rows) = postgres(
        TABLE,
        &[Step::Sql(r#"INSERT INTO docs (id, body) VALUES (1, '{"k": 1.50}')"#)],
        &[&query],
    );
    assert_eq!(rows, [vec!["1.50".to_owned(), "a\nb".to_owned(), "true".to_owned()]]);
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
                "SELECT jsonb_set(body, '{\"a\\\\b\"}', '9')::text || jsonb_set(body, '{\"a\\\"b\"}', \
             '9')::text || jsonb_set(body, '{\"a,b\"}', '9')::text || jsonb_set(body, '{\" a \"}', \
             '9')::text AS value FROM docs WHERE id = 10",
                "SELECT (body #- '{\"a\\\\b\"}')::text || (body #- '{\"a\\\"b\"}')::text \
             || (body #- '{\"a.b\"}')::text || (body #- '{}')::text AS value FROM docs WHERE id = 10",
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
            &[
                "SELECT id::text || ' ' || coalesce(body::text, 'NULL') AS value FROM docs ORDER BY id",
            ],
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
                "SELECT id::text || ' ' || coalesce(body::text, 'NULL') AS value FROM docs ORDER BY id",
                "SELECT coalesce(jsonb_set(body, '{a}', NULL, false)::text, 'NULL') AS value \
             FROM docs ORDER BY id",
            ],
        ),
    ];
    for (case_name, schema, steps, queries) in cases {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_parity(false, schema, steps, queries);
        }))
        .unwrap_or_else(|_| panic!("{case_name}"));
    }
}
