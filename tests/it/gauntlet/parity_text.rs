//! Parity for text, collation, null, and boolean constructs.
//!
//! One table seeded with ASCII rows covers most constructs. Each test
//! runs an expression on both engines and either asserts agreement or
//! records a finding when a known divergence appears.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions};
use postgres_harness::Outcome;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, deployment::utc_script, postgres as postgres_harness},
};

// DDL in PostgreSQL dialect; the SQLite side translates it.
const TABLE_DDL: &str =
    "CREATE TABLE text_parity (id INTEGER PRIMARY KEY, s TEXT NOT NULL, n TEXT);";

mod schema {
    diesel::table! {
        text_parity (id) {
            id -> Integer,
            s -> Text,
            n -> Nullable<Text>,
        }
    }
}

use schema::text_parity;

#[derive(Insertable)]
#[diesel(table_name = text_parity)]
struct Row {
    id: i32,
    s: String,
    n: Option<String>,
}

fn seed_rows() -> Vec<Row> {
    vec![
        Row { id: 1, s: "Hello".into(), n: Some("world".into()) },
        Row { id: 2, s: String::new(), n: None },
        Row { id: 3, s: "ABC".into(), n: Some("abc".into()) },
        Row { id: 4, s: "a%b_c".into(), n: Some("A%B_C".into()) },
        Row { id: 5, s: "hello".into(), n: Some("HELLO".into()) },
        Row { id: 6, s: "  hi  ".into(), n: Some("  bye  ".into()) },
    ]
}

fn pg_conn() -> postgres_harness::ServerDatabase {
    let mut conn = postgres_harness::fresh_database();
    postgres_harness::apply(conn.connection(), TABLE_DDL).expect("create table on pg");
    diesel::insert_into(text_parity::table)
        .values(seed_rows())
        .execute(conn.connection())
        .expect("seed rows on pg");
    conn
}

fn sqlite_conn() -> SqliteConnection {
    // The translator output is a runtime string; raw sql_query is the correct
    // form for applying translated DDL.
    let translated = BothCatalogs::default()
        .sql(&utc_script(TABLE_DDL))
        .expect("parse table DDL")
        .translate(&helpers::deployment::utc_request())
        .expect("translate table DDL")
        .into_vec();
    let mut conn = establish_connection();
    for stmt in &translated {
        diesel::sql_query(stmt.to_string())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("DDL failed: {e}\n{stmt}"));
    }
    diesel::insert_into(text_parity::table)
        .values(seed_rows())
        .execute(&mut conn)
        .expect("seed rows on sqlite");
    conn
}

// The SELECT expression queries below use diesel::sql_query because:
// (1) The SQLite side runs Pg2Sqlite translator output, a runtime string.
// (2) PG-specific syntax (ILIKE, char_length, POSITION IN) has no
//     cross-backend typed Diesel DSL equivalent.
// (3) Symmetric comparison requires the same textual SQL on the PG side.
#[derive(QueryableByName)]
struct Val {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    val: Option<String>,
}

/// Loads `sql` against either engine and maps the result to an `Outcome`.
/// The query is the translator's output text, which no typed DSL can carry.
fn rows_outcome<C>(conn: &mut C, sql: &str) -> Outcome
where
    diesel::query_builder::SqlQuery: diesel::query_dsl::LoadQuery<'static, C, Val>,
{
    match diesel::sql_query(sql).load::<Val>(conn) {
        Ok(rows) => {
            Outcome::Rows(
                rows.into_iter().map(|r| r.val.unwrap_or_else(|| "NULL".to_string())).collect(),
            )
        }
        Err(_) => Outcome::Refused,
    }
}

fn pg_rows(conn: &mut PgConnection, sql: &str) -> Outcome {
    rows_outcome(conn, sql)
}

fn sqlite_rows(conn: &mut SqliteConnection, sql: &str) -> Outcome {
    rows_outcome(conn, sql)
}

/// Translates a PG SELECT with the test table as schema context.
///
/// TABLE_DDL is prepended so the translator can resolve column references.
/// The last translated statement is the SELECT.
fn translate_select(pg_select: &str) -> String {
    let stmts = BothCatalogs::default()
        .sql(&utc_script(TABLE_DDL))
        .expect("parse DDL context")
        .sql(pg_select)
        .expect("parse PG SELECT")
        .translate(&helpers::deployment::utc_request())
        .expect("translate SELECT")
        .into_vec();
    stmts.last().expect("non-empty translation output").to_string()
}

#[test]
fn single_argument_coalesce_agrees() {
    let mut postgres = pg_conn();
    let mut sqlite = sqlite_conn();
    for expression in ["COALESCE(7)", "COALESCE(NULL::int)", "COALESCE('hello'::text)"] {
        let sql = format!("SELECT ({expression})::text AS val");
        assert_eq!(
            sqlite_rows(&mut sqlite, &translate_select(&sql)),
            pg_rows(postgres.connection(), &sql),
            "{expression}"
        );
    }
}

#[test]
fn boolean_subquery_text_cast_agrees() {
    let mut postgres = pg_conn();
    let mut sqlite = sqlite_conn();
    for expression in [
        "(SELECT TRUE)",
        "(SELECT FALSE)",
        "(SELECT NULL::boolean)",
        "(SELECT TRUE WHERE FALSE)",
        "COALESCE((SELECT FALSE), TRUE)",
        "(SELECT 1)",
    ] {
        let sql = format!("SELECT ({expression})::text AS val");
        assert_eq!(
            sqlite_rows(&mut sqlite, &translate_select(&sql)),
            pg_rows(postgres.connection(), &sql),
            "{expression}"
        );
    }
}

#[test]
fn trim_without_direction_agrees() {
    let mut postgres = pg_conn();
    let mut sqlite = sqlite_conn();

    for query in [
        "SELECT TRIM('x' FROM 'xxa') AS val",
        "SELECT TRIM(FROM ' a ') AS val",
        "SELECT TRIM('Helo ' FROM s) AS val FROM text_parity ORDER BY id",
        "SELECT TRIM(s) AS val FROM text_parity ORDER BY id",
        "SELECT TRIM(s, 'Helo ') AS val FROM text_parity ORDER BY id",
        "SELECT TRIM(BOTH 'x' FROM 'xxa') AS val",
    ] {
        let expected = pg_rows(postgres.connection(), query);
        assert!(matches!(expected, Outcome::Rows(_)), "{query}");
        assert_eq!(sqlite_rows(&mut sqlite, &translate_select(query)), expected, "{query}");
    }
}

/// `chr` answers `NULL` for `NULL` and a character for any code point.
#[test]
fn chr_of_null_answers_null() {
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();
    for query in [
        "SELECT chr(NULLIF(id, 2) + 64) AS val FROM text_parity ORDER BY id",
        "SELECT chr(CASE WHEN n IS NOT NULL THEN 8364 END) AS val FROM text_parity ORDER BY id",
        "SELECT chr(NULL) AS val",
        "SELECT chr(65) AS val",
        "SELECT chr(1 + (random() * 0)::int) AS val",
        "SELECT CAST(id AS TEXT) AS val FROM text_parity \
         WHERE NOT (chr(NULLIF(id, 2) + 64) = 'A') ORDER BY id",
        "SELECT chr(max(id) + 64) AS val FROM text_parity",
    ] {
        assert_eq!(
            sqlite_rows(&mut sqlite, &translate_select(query)),
            pg_rows(pg.connection(), query),
            "{query}"
        );
    }
}

/// PG-specific string functions produce correct results after translation.
#[test]
fn pg_string_functions_translate_correctly() {
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();

    // char_length (PG) translates to length in SQLite.
    {
        let pg_sql = "SELECT CAST(char_length(s) AS TEXT) AS val FROM text_parity ORDER BY id";
        let sqlite_sql = translate_select(pg_sql);
        assert_eq!(
            sqlite_rows(&mut sqlite, &sqlite_sql),
            pg_rows(pg.connection(), pg_sql),
            "char_length must agree after translation"
        );
    }

    // SUBSTRING FROM FOR (PG syntax) translates to SUBSTR.
    {
        let pg_sql = "SELECT SUBSTRING(s FROM 2 FOR 3) AS val FROM text_parity WHERE id = 1";
        let sqlite_sql = translate_select(pg_sql);
        assert_eq!(
            sqlite_rows(&mut sqlite, &sqlite_sql),
            pg_rows(pg.connection(), pg_sql),
            "SUBSTRING FROM FOR must agree after translation"
        );
    }

    // POSITION IN (PG syntax) translates to INSTR.
    {
        let pg_sql = "SELECT CAST(POSITION('l' IN s) AS TEXT) AS val FROM text_parity ORDER BY id";
        let sqlite_sql = translate_select(pg_sql);
        assert_eq!(
            sqlite_rows(&mut sqlite, &sqlite_sql),
            pg_rows(pg.connection(), pg_sql),
            "POSITION IN must agree after translation"
        );
    }

    // CONCAT ignores NULL in PG; the translation must preserve that behaviour.
    {
        let pg_sql = "SELECT CONCAT(s, n) AS val FROM text_parity ORDER BY id";
        let sqlite_sql = translate_select(pg_sql);
        assert_eq!(
            sqlite_rows(&mut sqlite, &sqlite_sql),
            pg_rows(pg.connection(), pg_sql),
            "CONCAT must agree after translation"
        );
    }
}

/// CAST(TRUE AS TEXT) returns 'true' in PG and '1' in SQLite without
/// translation; the translator must emit the correct form.
#[test]
fn boolean_cast_to_text_translates_correctly() {
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();

    let pg_sql = "SELECT CAST(TRUE AS TEXT) AS val";
    let sqlite_sql = translate_select(pg_sql);
    assert_eq!(
        sqlite_rows(&mut sqlite, &sqlite_sql),
        pg_rows(pg.connection(), pg_sql),
        "CAST(TRUE AS TEXT) must agree after translation"
    );
}

/// A call to a builtin and a walk over an array answer the same value each
/// time, so a lowering may write them twice.
#[test]
fn a_repeated_operand_may_call_builtins_and_walk_arrays() {
    let options =
        helpers::deployment::utc_request().with_array_representation(ArrayRepresentation::Json);
    let translate = |expression: &str| {
        BothCatalogs::default()
            .sql(&utc_script(&format!(
                "{TABLE_DDL} SELECT ({expression})::text AS val FROM text_parity ORDER BY id;"
            )))
            .expect("parse probe")
            .translate_to_sql(&options)
            .map(|script| script.into_vec().pop().expect("the probe emits a statement"))
            .map_err(|error| error.to_string())
    };
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();

    for expression in [
        "left(lower(s), 2)",
        "right(upper(n), 2)",
        "left(lower(s), id - 3)",
        "left(CASE WHEN s ~ 'l' THEN s ELSE 'none' END, 2)",
        "jsonb_array_length(to_jsonb(ARRAY[s, n]))",
        "left(array_to_string(ARRAY[s, n], ','), 7)",
        "left(CASE WHEN ARRAY[s] && ARRAY[n, 'ABC'] THEN s ELSE 'none' END, 2)",
    ] {
        let translated = translate(expression)
            .unwrap_or_else(|refusal| panic!("{expression} is refused: {refusal}"));
        let expected = pg_rows(
            pg.connection(),
            &format!("SELECT ({expression})::text AS val FROM text_parity ORDER BY id"),
        );
        assert!(matches!(expected, Outcome::Rows(_)), "PostgreSQL refused {expression}");
        assert_eq!(rows_outcome(&mut sqlite, &translated), expected, "{expression}: {translated}");
    }

    for expression in [
        "left(lower(random()::text), 2)",
        "left(array_to_string(ARRAY[random()::text], ','), 2)",
        "left((SELECT max(s) FROM text_parity), 2)",
    ] {
        let refusal = translate(expression).expect_err(expression);
        assert!(refusal.contains("reads"), "{expression}: {refusal}");
    }
}

/// A call PostgreSQL spells with keywords has the type of the function it
/// calls, so its text form needs no request zone.
#[test]
fn keyword_calls_cast_to_text_without_a_request_zone() {
    let options = Pg2SqliteOptions::default();
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();
    let mismatches: Vec<String> = [
        "substr(s, 2, 3)::text",
        "substring(s FROM 2 FOR 3)::text",
        "substring(n FROM 2)::text",
        "trim(s)::text",
        "trim(LEADING ' ' FROM n)::text",
        "overlay(s PLACING 'X' FROM 1 FOR 2)::text",
        "position('l' IN s)::text",
        "ceil(id::float8 / 4)::text",
        "floor(id::float8 / 4)::text",
        "ceil(id / 4.0)::text",
        "CAST(upper(substr(s, 1, 2)) AS text)",
    ]
    .into_iter()
    .filter_map(|expression| {
        let select = format!("SELECT {expression} AS val FROM text_parity ORDER BY id");
        let expected = pg_rows(pg.connection(), &select);
        assert!(matches!(expected, Outcome::Rows(_)), "PostgreSQL refused {expression}");
        let actual = BothCatalogs::default()
            .sql(&format!("{TABLE_DDL} {select};"))
            .expect("parse probe")
            .translate_to_sql(&options)
            .map(|script| {
                let translated = script.into_vec().pop().expect("the probe emits a statement");
                (rows_outcome(&mut sqlite, &translated), translated)
            })
            .map_err(|refusal| refusal.to_string());
        (!matches!(&actual, Ok((rows, _)) if *rows == expected))
            .then(|| format!("{expression}: {expected:?} against {actual:?}"))
    })
    .collect();
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

/// Every operator answering a boolean prints the words PostgreSQL prints.
#[test]
fn boolean_operators_cast_to_text_as_words() {
    let options =
        helpers::deployment::utc_request().with_array_representation(ArrayRepresentation::Json);
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();
    let mismatches: Vec<String> = [
        "(s ~ 'l')::text",
        "(n !~ 'l')::text",
        "(n ^@ 'w')::text",
        "(ARRAY[s, n] @> ARRAY[s])::text",
        "(ARRAY['ABC'] <@ ARRAY[s])::text",
        "(ARRAY[s] && ARRAY['ABC'])::text",
        "(ARRAY[n] && NULL)::text",
        "'is ' || (ARRAY[s] && ARRAY['ABC'])",
        "to_jsonb(ARRAY[s] && ARRAY['ABC'])::text",
        "coalesce(ARRAY[s] && ARRAY['ABC'], false)::text",
        "(CASE WHEN id > 2 THEN ARRAY[s] && ARRAY['ABC'] END)::text",
        "(SELECT o.hit::text FROM (SELECT ARRAY[s] && ARRAY['ABC'] AS hit) AS o)",
        "(CASE WHEN id > 2 THEN s ~ 'l' END)::text",
        "'is ' || (s ~ 'l')",
    ]
    .into_iter()
    .filter_map(|expression| {
        let select = format!("SELECT {expression} AS val FROM text_parity ORDER BY id");
        let expected = pg_rows(pg.connection(), &select);
        assert!(matches!(expected, Outcome::Rows(_)), "PostgreSQL refused {expression}");
        let actual = BothCatalogs::default()
            .sql(&utc_script(&format!("{TABLE_DDL} {select};")))
            .expect("parse probe")
            .translate_to_sql(&options)
            .map(|script| {
                let translated = script.into_vec().pop().expect("the probe emits a statement");
                (rows_outcome(&mut sqlite, &translated), translated)
            })
            .map_err(|refusal| refusal.to_string());
        (!matches!(&actual, Ok((rows, _)) if *rows == expected))
            .then(|| format!("{expression}: {expected:?} against {actual:?}"))
    })
    .collect();
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

/// A volatile boolean is drawn once, so its text is never `NULL`.
#[test]
fn a_volatile_boolean_cast_to_text_is_drawn_once() {
    let mut sqlite = sqlite_conn();
    let translated = translate_select(
        "WITH RECURSIVE draws(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM draws WHERE i < 200) \
         SELECT (random() < 0.5)::text AS val FROM draws",
    );
    let Outcome::Rows(rows) = rows_outcome(&mut sqlite, &translated) else {
        panic!("SQLite refused {translated}");
    };
    assert_eq!(rows.len(), 200);
    assert!(rows.iter().all(|row| row == "true" || row == "false"), "{translated}: {rows:?}");
}

const FLOAT_DDL: &str =
    "CREATE TABLE measures (id INTEGER PRIMARY KEY, d DOUBLE PRECISION, r REAL);";

/// Each expression over every row of `measures`, compared on both engines.
fn float_text_mismatches(values: &[(&str, &str)], expressions: &[&str]) -> Vec<String> {
    let rows: Vec<String> = values
        .iter()
        .enumerate()
        .map(|(id, (double, real))| format!("({id}, {double}, {real})"))
        .collect();
    let setup = format!("{FLOAT_DDL} INSERT INTO measures (id, d, r) VALUES {};", rows.join(", "));
    let options = helpers::deployment::utc_request();
    let translate = |sql: &str| {
        BothCatalogs::default()
            .sql(&utc_script(sql))
            .expect("parse probe")
            .translate_to_sql(&options)
            .map(pg2sqlite::prelude::Script::into_vec)
            .map_err(|refusal| refusal.to_string())
    };
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), &setup).expect("seed PostgreSQL");
    let mut sqlite = establish_connection();
    for statement in translate(&setup).expect("translate the fixture") {
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    expressions
        .iter()
        .filter_map(|expression| {
            let select = format!("SELECT {expression} AS val FROM measures ORDER BY id");
            let expected = pg_rows(postgres.connection(), &select);
            assert!(matches!(expected, Outcome::Rows(_)), "PostgreSQL refused {expression}");
            let actual = translate(&format!("{FLOAT_DDL} {select};")).map(|mut statements| {
                let translated = statements.pop().expect("the probe emits a statement");
                (rows_outcome(&mut sqlite, &translated), translated)
            });
            (!matches!(&actual, Ok((rows, _)) if *rows == expected))
                .then(|| format!("{expression}: {expected:?} against {actual:?}"))
        })
        .collect()
}

const FLOAT_VALUES: &[(&str, &str)] = &[
    ("1", "1"),
    ("-3", "-3"),
    ("0", "0"),
    ("1.5", "1.5"),
    ("99999", "99999"),
    ("999999", "999999"),
    ("1e6", "1e6"),
    ("1234567", "1234567"),
    ("16777217", "16777217"),
    ("1e14", "1e14"),
    ("999999999999999", "123456.7"),
    ("1e15", "1e15"),
    ("-1234567890123456", "-1234567.5"),
    ("1e16", "1e16"),
    ("1e20", "1e20"),
    ("1e-4", "1e-4"),
    ("1e-5", "1e-5"),
    ("-1.25e-7", "-1.25e-7"),
    ("0.1::float8 + 0.2::float8", "0.1::real + 0.2::real"),
    ("1::float8 / 3", "1::real / 3"),
    ("1.7976931348623157e308", "3.4028235e38"),
    ("'Infinity'", "'Infinity'"),
    ("'-Infinity'", "'-Infinity'"),
    ("NULL", "NULL"),
];

/// A float turned into text reads as PostgreSQL's shortest text of it.
#[test]
fn floats_turned_into_text_agree() {
    let mismatches = float_text_mismatches(
        FLOAT_VALUES,
        &[
            "d::text",
            "CAST(d AS varchar)",
            "d::varchar(4)",
            "'x' || d",
            "d || 'x'",
            "concat(d, 'x', d)",
            "concat_ws(',', id, d)",
            "(CASE WHEN id > 3 THEN d ELSE 2 END)::text",
            "COALESCE(d, 7)::text",
            "(SELECT max(o.d) FROM measures o WHERE o.id = measures.id)::text",
            "r::text",
            "'x' || r",
            "concat(r, 'x')",
        ],
    );
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

/// Computed floats read as the same text, an aggregate included.
#[test]
fn computed_floats_turned_into_text_agree() {
    let mismatches = float_text_mismatches(
        &[("1", "1"), ("2.5", "2.5"), ("NULL", "NULL")],
        &[
            "(d * 2)::text",
            "(d + id)::text",
            "(-d)::text",
            "abs(d)::text",
            "floor(d)::text",
            "id::float8::text",
            "id::real::text",
            "(id::float8 / 4)::text",
            "(1e20::float8)::text",
            "(0.1::float8 + 0.2::float8)::text",
            "(1e6::real * 3)::text",
            "(r * 1000000)::text",
            "(r + 1000000.5)::text",
            "(SELECT sum(o.d)::text FROM measures o)",
            "(SELECT avg(o.id::float8)::text FROM measures o)",
            "sum(d) OVER (ORDER BY id)::text",
            "(SELECT string_agg(o.d::text, ',' ORDER BY o.id) FROM measures o)",
        ],
    );
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

/// A draw is read once, so a volatile operand is accepted and every row
/// prints its own number.
#[test]
fn a_volatile_float_cast_to_text_is_drawn_once_per_row() {
    let mut sqlite = sqlite_conn();
    for text in ["(random() + 1)::text", "'' || (random() + 1)", "concat(random() + 1)"] {
        let translated = translate_select(&format!(
            "WITH RECURSIVE draws(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM draws WHERE i < 50) \
             SELECT {text} AS val FROM draws"
        ));
        let Outcome::Rows(rows) = rows_outcome(&mut sqlite, &translated) else {
            panic!("SQLite refused {translated}");
        };
        assert!(rows.iter().all(|row| row.starts_with("1.")), "{translated}: {rows:?}");
        let distinct: std::collections::HashSet<_> = rows.iter().collect();
        assert_eq!(distinct.len(), 50, "{translated}: {rows:?}");
    }
    let translated = translate_select("SELECT floor(random() + 3)::float8::text AS val");
    assert_eq!(
        rows_outcome(&mut sqlite, &translated),
        Outcome::Rows(vec!["3".to_string()]),
        "{translated}"
    );
}

/// A CHECK, a generated column and an index take no subquery, so a compound
/// operand is written in place there.
#[test]
fn floats_turned_into_text_agree_where_sqlite_takes_no_subquery() {
    let ddl = "CREATE TABLE priced (
                   id INTEGER PRIMARY KEY, d DOUBLE PRECISION, r REAL,
                   label TEXT GENERATED ALWAYS AS ((d * 2)::text || '/' || (r * 3::real)::text) STORED,
                   CHECK ((d + 1)::text <> '3'),
                   CHECK ((r + 1::real)::text <> '3')
               );
               CREATE INDEX priced_text ON priced ((d::text));";
    let insert = "INSERT INTO priced (id, d, r) VALUES
                      (1, 1, 1), (2, 1e15, 1e6), (3, 0.1, 0.1), (4, NULL, 5), (5, 5e19, 1.5);";
    let options = helpers::deployment::utc_request();
    let translate = |sql: &str| {
        BothCatalogs::default()
            .sql(&utc_script(sql))
            .expect("parse")
            .translate_to_sql(&options)
            .expect("translate")
            .into_vec()
    };
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), &format!("{ddl}{insert}")).expect("seed");
    let mut sqlite = establish_connection();
    for statement in translate(&format!("{ddl}{insert}")) {
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    let select = "SELECT label AS val FROM priced ORDER BY id";
    assert_eq!(sqlite_rows(&mut sqlite, select), pg_rows(postgres.connection(), select));

    for refused in ["(6, 2, 1)", "(6, 1, 2)"] {
        let insert = format!("INSERT INTO priced (id, d, r) VALUES {refused}");
        assert!(diesel::sql_query(&insert).execute(&mut sqlite).is_err(), "{insert}");
        assert!(diesel::sql_query(&insert).execute(postgres.connection()).is_err(), "{insert}");
    }
}

/// SQLite's `printf` drops the sign of a zero, so `-0` prints `0`.
#[test]
fn negative_zero_cast_to_text_loses_its_sign() {
    let mut postgres = pg_conn();
    let mut sqlite = sqlite_conn();
    for zero in ["(0::float8 * -1)::text", "(0::real * -1::real)::text"] {
        let select = format!("SELECT {zero} AS val");
        assert_eq!(
            pg_rows(postgres.connection(), &select),
            Outcome::Rows(vec!["-0".to_string()]),
            "{zero}"
        );
        assert_eq!(
            sqlite_rows(&mut sqlite, &translate_select(&select)),
            Outcome::Rows(vec!["0".to_string()]),
            "{zero}"
        );
    }
}
