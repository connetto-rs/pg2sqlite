//! Parity for text, collation, null, and boolean constructs.
//!
//! One table seeded with ASCII rows covers most constructs. Each test
//! runs an expression on both engines and either asserts agreement or
//! records a finding when a known divergence appears.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions, RegexFunctions};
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
        .translate(
            &helpers::case_fold_functions::with_functions(helpers::deployment::utc_request()),
        )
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

/// A call to a function the options name and a walk over an array answer the
/// same value each time, so a lowering may write them twice.
#[test]
fn a_repeated_operand_may_call_configured_functions_and_walk_arrays() {
    let regex = RegexFunctions::new("pg_regex_match");
    let options = helpers::case_fold_functions::with_functions(
        helpers::jsonb_functions::with_functions(helpers::deployment::utc_request()),
    )
    .with_regex_functions(regex.clone())
    .with_array_representation(ArrayRepresentation::Json);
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
    regex.register(&mut sqlite).expect("register the regex function");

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
    let options = helpers::case_fold_functions::with_functions(Pg2SqliteOptions::default());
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
    let regex = RegexFunctions::new("pg_regex_match");
    let options = helpers::jsonb_functions::with_functions(helpers::deployment::utc_request())
        .with_regex_functions(regex.clone())
        .with_array_representation(ArrayRepresentation::Json);
    let mut pg = pg_conn();
    let mut sqlite = sqlite_conn();
    regex.register(&mut sqlite).expect("register the regex function");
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
