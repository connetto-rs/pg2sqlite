//! `jsonb` over SQLite's own functions, on a replica that registers none for
//! it. Every PostgreSQL answer named below was read off PostgreSQL 18.

use pg2sqlite::{
    prelude::{ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions},
    warnings::{TranslationReport, TranslationWarning},
};

use crate::helpers::{
    catalogs::BothCatalogs,
    run_translated::{run_translated_bound_with_parserdb, run_translated_with_parserdb},
};

const TABLE: &str =
    "CREATE TABLE docs (id INTEGER PRIMARY KEY, body JSONB, raw TEXT, j JSON, kind TEXT);";

fn answers(pg: &str) -> Vec<Option<String>> {
    run_translated_with_parserdb(&format!("{TABLE}{pg}"), &Pg2SqliteOptions::default())
}

fn some(rows: &[&str]) -> Vec<Option<String>> {
    rows.iter().map(|row| Some((*row).to_string())).collect()
}

fn report(pg: &str) -> TranslationReport {
    Pg2Sqlite::default()
        .sql(&format!("{TABLE}{pg}"))
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate")
}

/// The last statement `pg` translates to.
fn emitted(pg: &str) -> String {
    report(pg).script.map(|statement| statement.to_string()).into_vec().pop().expect("a statement")
}

fn refusal(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{TABLE}{pg}"))
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the statement is refused")
        .to_string()
}

/// The constructs `pg` is warned about, the column's own warning aside.
fn downgrades(pg: &str) -> Vec<String> {
    report(pg)
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LossyDowngrade { construct, .. } if construct != "JSONB" => {
                    Some(construct)
                }
                _ => None,
            }
        })
        .collect()
}

#[test]
fn a_literal_keeps_the_text_postgres_prints_and_computed_text_is_minified() {
    assert_eq!(
        answers(
            r#"INSERT INTO docs (id, body) VALUES (1, '{"b":2,"a":1,"a":3}');
               SELECT body FROM docs;"#
        ),
        some(&[r#"{"a": 3, "b": 2}"#])
    );
    assert_eq!(
        answers(
            r#"INSERT INTO docs (id, raw) VALUES (1, ' {"b": 1, "a": 1.50} ');
               UPDATE docs SET body = raw::jsonb;
               SELECT body FROM docs;"#
        ),
        some(&[r#"{"b":1,"a":1.50}"#])
    );
    assert_eq!(
        run_translated_bound_with_parserdb(
            &format!("{TABLE} SELECT $1::jsonb;"),
            &Pg2SqliteOptions::default(),
            &["[1, 2]"]
        ),
        some(&["[1,2]"])
    );
}

/// PostgreSQL orders the keys by length and then by bytes.
#[test]
fn a_jsonb_object_writes_its_keys_in_jsonb_order() {
    assert_eq!(
        answers("SELECT jsonb_build_object('bb', 1, 'c', 2, 'a', 3, 'é', 4);"),
        some(&[r#"{"a":3,"c":2,"bb":1,"é":4}"#])
    );
    assert_eq!(answers("SELECT json_build_object('bb', 1, 'c', 2);"), some(&[r#"{"bb":1,"c":2}"#]));
    assert_eq!(
        answers(
            "CREATE TABLE log (body JSONB);
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO log VALUES (to_jsonb(NEW)); RETURN NULL; END $$;
             CREATE TRIGGER t AFTER INSERT ON docs FOR EACH ROW EXECUTE FUNCTION f();
             INSERT INTO docs (id, kind) VALUES (1, 'x');
             SELECT body FROM log;"
        ),
        some(&[r#"{"j":null,"id":1,"raw":null,"body":null,"kind":"x"}"#])
    );
}

const KINDS: &str = r#"INSERT INTO docs (id, body) VALUES
    (1, '{"k": "a\nb \"q\""}'), (2, '{"k": 7}'), (3, '{"k": 1.50}'), (4, '{"k": true}'),
    (5, '{"k": null}'), (6, '{"k": [1, 2]}'), (7, '{}'), (8, '{"k": "null"}'), (9, NULL);"#;

#[test]
fn text_extraction_reads_the_text_of_every_kind() {
    let expected: Vec<Option<String>> = [
        Some("a\nb \"q\""),
        Some("7"),
        Some("1.50"),
        Some("true"),
        None,
        Some("[1,2]"),
        None,
        Some("null"),
        None,
    ]
    .into_iter()
    .map(|row| row.map(str::to_owned))
    .collect();
    for read in [
        "body ->> 'k'",
        "body #>> '{k}'",
        "(body -> 'k') #>> '{}'",
        "jsonb_extract_path_text(body, 'k')",
        "jsonb_build_object('w', body) -> 'w' ->> 'k'",
    ] {
        assert_eq!(answers(&format!("{KINDS} SELECT {read} FROM docs ORDER BY id;")), expected);
    }
    assert_eq!(
        emitted("SELECT body ->> 'k' FROM docs;"),
        "SELECT CASE json_type(body -> '$.\"k\"') WHEN 'text' THEN body ->> '$.\"k\"' \
         ELSE NULLIF(body -> '$.\"k\"', 'null') END FROM docs"
    );
    assert_eq!(downgrades("SELECT body ->> 'k' FROM docs;"), ["jsonb text"]);
}

/// `condition` holds for the documents `ids` among `rows`, with the warning of
/// a `jsonb` comparison.
#[track_caller]
fn assert_compares_documents(rows: &str, condition: &str, ids: &[&str]) {
    assert_eq!(
        answers(&format!("{rows} SELECT id FROM docs WHERE {condition} ORDER BY id;")),
        some(ids),
        "{condition}"
    );
    assert!(
        downgrades(&format!("SELECT id FROM docs WHERE {condition};"))
            .iter()
            .any(|construct| construct == "jsonb comparison"),
        "{condition}"
    );
}

/// The stored spelling is PostgreSQL's for a literal and SQLite's for a
/// computed value, and both compare equal.
#[test]
fn equality_compares_documents_whatever_their_spacing() {
    let rows = r#"INSERT INTO docs (id, body, raw) VALUES
        (1, '{"a": [1, 2]}', '{"a":[1,2]}'), (2, NULL, '{"a": [1,  2]}'), (3, '{"a": 1}', '{}');
        UPDATE docs SET body = raw::jsonb WHERE id = 2;"#;
    for (condition, ids) in [
        (r#"body = '{"a": [1, 2]}'"#, &["1", "2"][..]),
        (r#"body = '{"a":[1,2]}'::jsonb"#, &["1", "2"]),
        (r#"body <> '{"a": [1, 2]}'"#, &["3"]),
        (r#"body IS DISTINCT FROM '{"a": [1, 2]}'"#, &["3"]),
        (r#"body IS NOT DISTINCT FROM raw::jsonb"#, &["1", "2"]),
        (r#"body IN ('{"a": [1, 2]}', '[]')"#, &["1", "2"]),
        (r#"body = ANY (ARRAY['{"a": [1, 2]}'::jsonb])"#, &["1", "2"]),
        ("body IN (SELECT raw::jsonb FROM docs)", &["1", "2"]),
        ("raw::jsonb IN (SELECT body FROM docs d WHERE d.id = 1)", &["1", "2"]),
        ("body -> 'a' = '[1, 2]'", &["1", "2"]),
        (r#"CASE body WHEN '{"a": [1, 2]}' THEN true ELSE false END"#, &["1", "2"]),
        (r#"NULLIF(body, '{"a": [1, 2]}') IS NULL"#, &["1", "2"]),
        (r#"body = jsonb_build_object('a', jsonb_build_array(1, 2))"#, &["1", "2"]),
    ] {
        assert_compares_documents(rows, condition, ids);
    }
    assert_eq!(
        emitted(r#"SELECT id FROM docs WHERE body = '{"a b": 1}';"#),
        r#"SELECT id FROM docs WHERE json(body) = '{"a b":1}'"#
    );
}

#[test]
fn an_order_over_jsonb_is_refused() {
    for statement in [
        "SELECT id FROM docs WHERE body < '1'",
        "SELECT id FROM docs WHERE body >= body",
        "SELECT id FROM docs WHERE body BETWEEN '1' AND '2'",
        "SELECT id FROM docs WHERE body < ANY (ARRAY['1'::jsonb])",
        "SELECT greatest(body, '1'::jsonb) FROM docs",
        "SELECT least(body, body) FROM docs",
        "SELECT id FROM docs ORDER BY body",
        "SELECT id, body AS b FROM docs ORDER BY b DESC",
        "SELECT id, body FROM docs ORDER BY 2",
        "SELECT body FROM docs UNION SELECT body FROM docs ORDER BY 1",
        "SELECT body FROM docs UNION SELECT body FROM docs ORDER BY body",
        "SELECT row_number() OVER (ORDER BY body) FROM docs",
        "SELECT json_agg(id ORDER BY body -> 'a') FROM docs",
    ] {
        let message = refusal(&format!("{statement};"));
        assert!(message.contains("orders jsonb"), "{statement}: {message}");
    }
}

/// Grouping reads the stored bytes, and so does a window's partition.
#[test]
fn grouping_jsonb_keeps_translating() {
    let table = report("CREATE INDEX docs_body ON docs (body);");
    let script = table.script.map(|statement| statement.to_string()).into_vec().join(";");
    assert!(!script.contains("COLLATE"), "{script}");
    assert_eq!(
        answers(
            "INSERT INTO docs (id, body) VALUES (1, '1'), (2, '1'), (3, '2');
             SELECT count(*) FROM docs GROUP BY body;"
        ),
        some(&["2", "1"])
    );
    assert_eq!(
        answers(
            "INSERT INTO docs (id, body) VALUES (1, '1'), (2, '1'), (3, '2');
             SELECT count(*) OVER (PARTITION BY body) FROM docs ORDER BY id;"
        ),
        some(&["2", "2", "1"])
    );
}

/// The translation cannot see the numbers and keys of a text it converts.
#[test]
fn a_converted_text_is_warned_about_and_a_built_value_is_not() {
    for statement in [
        "SELECT raw::jsonb FROM docs;",
        "SELECT $1::jsonb;",
        "INSERT INTO docs (id, body) VALUES (1, $1);",
        "SELECT j::jsonb FROM docs;",
        "SELECT jsonb_build_object(kind, 1) FROM docs;",
        "SELECT jsonb_build_object('a', 1, 'a', 2);",
        "SELECT jsonb_set(body, '{a}', '2') FROM docs;",
        "SELECT jsonb_insert(body, '{a}', '2') FROM docs;",
    ] {
        assert_eq!(downgrades(statement), ["jsonb value"], "{statement}");
    }
    let object = Pg2Sqlite::default()
        .sql("SELECT jsonb_object(ARRAY['bb', 'a'], ARRAY['1', '2']);")
        .expect("parse")
        .translate_with_report(
            &Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json),
        )
        .expect("translate");
    assert!(
        object.warnings.iter().any(|warning| {
            matches!(warning, TranslationWarning::LossyDowngrade { construct, .. }
                if construct == "jsonb value")
        }),
        "{:?}",
        object.warnings
    );
    for statement in [
        "SELECT '1'::jsonb;",
        "SELECT jsonb '[1, 2]';",
        "SELECT body FROM docs;",
        "SELECT body -> 'a' FROM docs;",
        "SELECT jsonb_build_object('a', id) FROM docs;",
        "SELECT jsonb_build_array(id) FROM docs;",
        "SELECT jsonb_set(body, '{a}', '2', false) FROM docs;",
        "SELECT ('[1, 2]'::jsonb)::text;",
        "SELECT (jsonb '[1, 2]')::text;",
    ] {
        assert_eq!(downgrades(statement), [""; 0], "{statement}");
    }
    assert_eq!(downgrades("SELECT body::text FROM docs;"), ["jsonb text"]);
}

/// `json` is written around every row the other side answers, whatever writes
/// the rows.
#[test]
fn equality_reaches_the_rows_of_every_query_form() {
    let rows = r#"INSERT INTO docs (id, body, raw) VALUES
        (1, '{"a": "x\" y"}', '{"a":"x\" y"}'), (2, '[1, 2]', '[1,2]');"#;
    for (condition, ids) in [
        (r#"body = '{"a": "x\" y"}'"#, &["1"][..]),
        ("body IN (SELECT raw::jsonb FROM docs UNION ALL SELECT '3'::jsonb)", &["1", "2"]),
        ("body IN ((SELECT raw::jsonb FROM docs WHERE id = 2))", &["2"]),
        ("body IN (VALUES ('[1, 2]'::jsonb), ('4'::jsonb))", &["2"]),
        ("(body = raw::jsonb)", &["1", "2"]),
        ("body = (jsonb_build_array(1, 2))", &["2"]),
        ("body <> ANY (ARRAY['[1, 2]'::jsonb])", &["1"]),
        ("body = ALL (ARRAY['[1, 2]'::jsonb])", &["2"]),
        (
            "body = CASE WHEN id = 2 THEN jsonb_build_array(1, 2) ELSE jsonb_build_array() END",
            &["2"],
        ),
    ] {
        assert_eq!(
            answers(&format!("{rows} SELECT id FROM docs WHERE {condition} ORDER BY id;")),
            some(ids),
            "{condition}"
        );
    }
    for condition in [
        "body <> ANY (ARRAY['1'::jsonb, '2'::jsonb])",
        "body = ALL (ARRAY['1'::jsonb, '2'::jsonb])",
        "body IN (SELECT * FROM (SELECT raw::jsonb AS r FROM docs) s)",
    ] {
        let message = refusal(&format!("SELECT id FROM docs WHERE {condition};"));
        assert!(message.contains("compares jsonb values as documents"), "{condition}: {message}");
    }
}

/// The read repeats its operand, so an aggregate is read in place and an
/// operand answering something else each time is refused.
#[test]
fn text_extraction_reads_an_aggregate_and_refuses_a_volatile_document() {
    assert_eq!(
        answers(
            r#"INSERT INTO docs (id, body) VALUES (1, '"x"'), (2, '{"k": 1}');
               SELECT jsonb_agg(body ORDER BY id) ->> 0 FROM docs;"#
        ),
        some(&["x"])
    );
    let message = refusal("SELECT jsonb_build_object('r', random()) ->> 'r';");
    assert!(message.contains("random()"), "{message}");
}

#[test]
fn a_registered_function_answering_jsonb_goes_through_json() {
    let report = Pg2Sqlite::default()
        .sql(
            "CREATE FUNCTION current_document() RETURNS jsonb LANGUAGE c AS 'documents';
             SELECT current_document();",
        )
        .expect("parse")
        .translate_with_report(
            &Pg2SqliteOptions::default().with_user_defined_functions(["current_document"]),
        )
        .expect("translate");
    assert!(
        report.warnings.iter().any(|warning| {
            matches!(warning, TranslationWarning::LossyDowngrade { construct, .. }
                if construct == "jsonb value")
        }),
        "{:?}",
        report.warnings
    );
    let emitted = report.script.map(|statement| statement.to_string()).into_vec().pop();
    assert_eq!(emitted.as_deref(), Some("SELECT json(current_document())"));
}

/// The reversal reads a document out of a text column as `jsonb`, and leaves
/// a `CASE` or a subquery of another shape as it is.
#[test]
fn only_the_emitted_read_reverses_to_an_extraction() {
    let schema = BothCatalogs::default().sql(TABLE).expect("parse");
    for (sqlite, postgres) in [
        (
            "SELECT CASE json_type(raw) WHEN 'text' THEN raw ->> '$' ELSE NULLIF(raw, 'null') END \
             FROM docs",
            "SELECT CAST(raw AS JSONB) #>> '{}' FROM docs",
        ),
        (
            "SELECT CASE lower(kind) WHEN 'a' THEN 'b' ELSE 'c' END FROM docs",
            "SELECT CASE lower(kind) WHEN 'a' THEN 'b' ELSE 'c' END FROM docs",
        ),
        (
            "SELECT CASE coalesce(kind, raw) WHEN 'a' THEN 'b' END FROM docs",
            "SELECT CASE coalesce(kind, raw) WHEN 'a' THEN 'b' END FROM docs",
        ),
        ("SELECT (SELECT 1) FROM docs", "SELECT (SELECT 1) FROM docs"),
        (
            "SELECT (SELECT raw FROM (SELECT raw FROM docs) AS s) FROM docs",
            "SELECT (SELECT raw FROM (SELECT raw FROM docs) AS s) FROM docs",
        ),
    ] {
        let reversed = schema
            .reverse_sql(sqlite, &Pg2SqliteOptions::default())
            .expect("reverse")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        assert_eq!(reversed, postgres);
    }
}

/// A translated read comes back as the operator it was written with.
#[test]
fn the_emitted_reads_reverse_to_postgres() {
    let schema = BothCatalogs::default().sql(TABLE).expect("parse");
    for (statement, postgres) in [
        ("SELECT body ->> 1 FROM docs;", "SELECT body ->> 1 FROM docs"),
        ("SELECT body ->> 'k' FROM docs;", "SELECT body #>> '{k}' FROM docs"),
        ("SELECT body ->> 'a.b' FROM docs;", "SELECT body #>> '{a.b}' FROM docs"),
        ("SELECT body #>> '{}' FROM docs;", "SELECT body #>> '{}' FROM docs"),
        (
            "SELECT jsonb_build_object('w', body) ->> 'w' FROM docs;",
            "SELECT json_build_object(CAST('w' AS TEXT), CAST(body AS JSONB)) #>> '{w}' FROM docs",
        ),
        ("SELECT body::text FROM docs;", "SELECT CAST(body AS TEXT) FROM docs"),
    ] {
        let reversed = schema
            .reverse_sql(&emitted(statement), &Pg2SqliteOptions::default())
            .expect("reverse")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        assert_eq!(reversed, postgres, "{}", emitted(statement));
    }
}

/// A row compares field by field, and only its `jsonb` fields as documents.
#[test]
fn a_row_compares_its_jsonb_fields_as_documents() {
    let rows = r#"INSERT INTO docs (id, body, raw, kind) VALUES
        (1, '[1, 2]', '[1,2]', '[1, 2]'), (2, '[3]', '[1,2]', 'x');"#;
    for (condition, ids) in [
        ("(id, body) = (1, raw::jsonb)", &["1"][..]),
        ("(id, body) <> (1, raw::jsonb)", &["2"]),
        ("((id, body)) = ((1, raw::jsonb))", &["1"]),
        ("(id, body) IS DISTINCT FROM (1, raw::jsonb)", &["2"]),
        ("(id, body) IS NOT DISTINCT FROM (1, raw::jsonb)", &["1"]),
        ("(kind, body) = ('[1, 2]', '[1,2]')", &["1"]),
        ("(id, body) IN ((1, raw::jsonb), (2, '[4]'))", &["1"]),
        ("(id, body) NOT IN ((1, raw::jsonb), (2, '[4]'))", &["2"]),
        ("(id, body) IN (SELECT id, raw::jsonb FROM docs)", &["1"]),
        ("(id, body) IN (VALUES (1, '[1,2]'::jsonb), (2, '[4]'::jsonb))", &["1"]),
        ("(id, '[1,2]') IN (SELECT id, body FROM docs)", &["1"]),
        ("(id, '[1,2]') = ANY (SELECT id, body FROM docs)", &["1"]),
        ("(id, body) <> ALL (SELECT id, raw::jsonb FROM docs)", &["2"]),
        ("(id, body) = (SELECT id, raw::jsonb FROM docs WHERE id = 1)", &["1"]),
        ("(SELECT id, body FROM docs WHERE id = 1) = (id, '[1,2]')", &["1"]),
        ("CASE (id, body) WHEN (1, raw::jsonb) THEN true ELSE false END", &["1"]),
        ("'[1,2]' = ANY (SELECT body FROM docs)", &["1", "2"]),
        ("id = 1 AND '[1,2]' = ANY (ARRAY[body, '[4]'::jsonb])", &["1"]),
    ] {
        assert_compares_documents(rows, condition, ids);
    }
    assert_eq!(
        emitted("SELECT id FROM docs WHERE (kind, body) = ('[1, 2]', '[1, 2]');"),
        "SELECT id FROM docs WHERE (kind, json(body)) = ('[1, 2]', '[1,2]')"
    );
    for condition in [
        "(id, body) < (1, '2')",
        "(id, '2') >= (SELECT id, body FROM docs LIMIT 1)",
        "'2' < ANY (SELECT body FROM docs)",
        "(id, body) BETWEEN (1, '2') AND (2, '3')",
    ] {
        let message = refusal(&format!("SELECT id FROM docs WHERE {condition};"));
        assert!(message.contains("orders jsonb"), "{condition}: {message}");
    }
    for condition in [
        "(id, body) IN (SELECT * FROM (SELECT id, body FROM docs) s)",
        "(id, body) IN (VALUES (1, '2', 3))",
        "(id, body) = (1, '2', 3)",
        "(id, body) = docs",
    ] {
        let message = refusal(&format!("SELECT id FROM docs WHERE {condition};"));
        assert!(message.contains("compares jsonb values as documents"), "{condition}: {message}");
    }
    assert_eq!(downgrades("SELECT id FROM docs WHERE (id, kind) = (1, 'x');"), [""; 0]);
}
