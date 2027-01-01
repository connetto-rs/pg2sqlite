//! A literal or a bound parameter beside a computed operand, or inside a row,
//! is compared in the form the replica stores, so a query and a policy answer
//! the rows PostgreSQL 18 answers.

use std::fmt::Write as _;

use diesel::{
    RunQueryDsl, SqliteConnection,
    connection::SimpleConnection,
    sql_types::{Double, Nullable, Text},
};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{
    acting::ActingAs, apply_translated_ddl, apply_translated_ddl_parserdb,
    catalogs::translate_on_server, deployment, establish_connection, postgres::ServerDatabase,
    run_translated::run_translated_utc,
};

const OWNER: &str = "f7d8be13-2a72-5104-bd02-7a5964737a91";

const COLUMNS: &str = "(id INT PRIMARY KEY, ts TIMESTAMPTZ, tsn TIMESTAMP, d DATE, tm TIME, \
                       owner UUID, flag BOOLEAN, n NUMERIC(6, 2), f DOUBLE PRECISION, r REAL)";

const ROWS: &str = "
 (1, '2026-01-02 00:00:00+00', '2026-01-02 00:00:00', '2026-01-02', '10:00:00',
  'f7d8be13-2a72-5104-bd02-7a5964737a91', true, 1.5, 1.5, 1.25),
 (2, '2026-01-03 00:00:00+00', '2026-01-03 00:00:00', '2026-01-03', '11:00:00',
  'f7d8be13-2a72-5104-bd02-7a5964737a92', false, 2.25, 3, 2.25),
 (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)";

#[derive(diesel::QueryableByName)]
struct Id {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
}

fn ids(rows: Vec<Id>) -> Vec<i32> {
    rows.into_iter().map(|row| row.id).collect()
}

fn options() -> Pg2SqliteOptions {
    deployment::utc_request().with_uuid_representation(UuidRepresentation::Blob)
}

/// The conditions written with literals alone, each with the rows it holds
/// for.
const LITERALS: &[(&str, &[i32])] = &[
    ("COALESCE(ts, '2026-01-02 02:00:00+02') = '2026-01-02 00:00:00+00'", &[1, 3]),
    (
        "COALESCE(ts, '2026-01-02 02:00:00+02'::timestamptz) = '2026-01-02 00:00:00+00'::timestamptz",
        &[1, 3],
    ),
    ("COALESCE(tsn, '2026-1-2') = '2026-01-02 00:00:00'", &[1, 3]),
    ("COALESCE(d, '2026-1-2') = '2026-01-02'", &[1, 3]),
    ("COALESCE(tm, '10:00') = '10:00:00'", &[1, 3]),
    (
        "CASE WHEN id = 3 THEN '2026-01-02 02:00:00+02' ELSE ts END = '2026-01-02 00:00:00+00'",
        &[1, 3],
    ),
    ("CASE WHEN id = 3 THEN '2026-1-2' ELSE d END = '2026-01-02'", &[1, 3]),
    ("CASE d WHEN '2026-1-2' THEN true ELSE false END", &[1]),
    ("CASE ts WHEN '2026-01-02 02:00:00+02' THEN true ELSE false END", &[1]),
    ("CASE ts WHEN '2026-01-02 02:00:00+02'::timestamptz THEN true ELSE false END", &[1]),
    ("NULLIF(ts, '2026-01-02 02:00:00+02') IS NULL", &[1, 3]),
    ("NULLIF(ts, '2026-01-02 02:00:00+02'::timestamptz) IS NULL", &[1, 3]),
    ("GREATEST(d, '2026-1-2') = '2026-01-02'", &[1, 3]),
    ("(id, owner) = (1, 'f7d8be13-2a72-5104-bd02-7a5964737a91')", &[1]),
    (
        "(id, owner) IN ((1, 'f7d8be13-2a72-5104-bd02-7a5964737a91'), (2, 'f7d8be13-2a72-5104-bd02-7a5964737a91'))",
        &[1],
    ),
    ("(id, d) = (1, '2026-1-2')", &[1]),
    ("(id, ts) = (1, '2026-01-02 02:00:00+02')", &[1]),
    ("(id, flag) = (1, 'true')", &[1]),
    // The same operands in the other constructs giving a literal its type.
    ("LEAST(d, '2026-1-2') = '2026-01-02'", &[1, 2, 3]),
    ("COALESCE(d, '2026-1-2') BETWEEN '2026-1-1' AND '2026-1-2'", &[1, 3]),
    ("COALESCE(d, '2026-1-2') IN ('2026-1-2', '2026-1-9')", &[1, 3]),
    ("COALESCE(d, '2026-1-2') IS DISTINCT FROM '2026-1-2'", &[2]),
    ("COALESCE(ts, '2026-1-2') = '2026-1-2'", &[1, 3]),
    ("(id, d) <> (1, '2026-1-2')", &[2, 3]),
    ("(1, '2026-1-2') = (id, d)", &[1]),
    ("(id, COALESCE(d, '2026-1-2')) IN ((1, '2026-1-2'), (3, '2026-1-2'))", &[1, 3]),
    // Each comparison settles its own literal.
    ("CASE d WHEN '2026-1-2' THEN true WHEN ts THEN false END", &[1]),
    ("(id, d) IN ((1, '2026-1-2'), (9, tsn))", &[1]),
    ("id = 3 AND COALESCE(d, ts, '2026-1-2') = '2026-1-2'", &[3]),
    // The rows of a subquery and the elements of an array.
    ("'2026-1-2' IN (SELECT d FROM seen)", &[1, 2, 3]),
    ("(id, '2026-1-2') IN (SELECT id, d FROM seen)", &[1]),
    ("'2026-1-2' NOT IN (SELECT d FROM seen WHERE d IS NOT NULL)", &[]),
    ("'2026-1-2' IN (SELECT d FROM seen UNION SELECT NULL)", &[1, 2, 3]),
    ("'2026-1-2' IN (SELECT COALESCE(d, '2026-1-9') FROM seen)", &[1, 2, 3]),
    ("'2026-1-2' = ANY (SELECT d FROM seen)", &[1, 2, 3]),
    ("'2026-1-2' <> ALL (SELECT d FROM seen WHERE id = 1)", &[]),
    ("('2026-1-2', id) = (SELECT d, seen.id FROM seen WHERE seen.id = 1)", &[1]),
    ("'2026-1-2' = ANY (ARRAY(SELECT d FROM seen))", &[1, 2, 3]),
    ("'2026-1-2' = ANY (ARRAY[d])", &[1]),
    ("d = ANY (ARRAY['2026-1-2'::date, '2026-1-9'])", &[1]),
];

/// The conditions reading `$1`, bound to [`OWNER`], each with the rows it
/// holds for.
const PARAMETERS: &[(&str, &[i32])] = &[
    ("COALESCE(owner, '00000000-0000-0000-0000-000000000000'::uuid) = $1", &[1]),
    ("COALESCE(owner, '00000000-0000-0000-0000-000000000000'::uuid) <> $1", &[2, 3]),
    ("COALESCE(owner, '00000000-0000-0000-0000-000000000000'::uuid) IN ($1)", &[1]),
    ("COALESCE(owner, $1) = 'f7d8be13-2a72-5104-bd02-7a5964737a91'::uuid", &[1, 3]),
    ("NULLIF(owner, $1) IS NULL", &[1, 3]),
    ("CASE WHEN id > 0 THEN owner END = $1", &[1]),
    ("(SELECT owner) = $1", &[1]),
    ("(id, owner) = (1, $1)", &[1]),
    ("owner = $1", &[1]),
    ("COALESCE(owner, $1) = $1", &[1, 3]),
    ("(id, owner) IN ((1, $1), (2, $1))", &[1]),
    ("COALESCE(owner, '00000000-0000-0000-0000-000000000000') = $1::uuid", &[1]),
    ("$1 IN (SELECT owner FROM seen)", &[1, 2, 3]),
    ("$1 NOT IN (SELECT owner FROM seen WHERE id = 1)", &[]),
    ("(id, $1) IN (SELECT id, owner FROM seen)", &[1]),
    ("$1 = ANY (SELECT owner FROM seen)", &[1, 2, 3]),
    ("$1 = ANY (ARRAY(SELECT owner FROM seen))", &[1, 2, 3]),
    ("owner = ANY (ARRAY[$1])", &[1]),
    ("owner <> ALL (ARRAY[$1])", &[2]),
    ("COALESCE(owner, $1) = ANY (ARRAY[$1])", &[1, 3]),
    ("$1 = ANY (ARRAY[owner])", &[1]),
];

const MIXED_KINDS: &[(&str, &[i32])] = &[
    ("CASE d WHEN tsn THEN true END", &[1, 2]),
    ("CASE tsn WHEN d THEN true END", &[1, 2]),
    ("CASE ts WHEN d THEN true END", &[1, 2]),
    ("COALESCE(d, ts) = '2026-1-2'", &[1]),
    ("COALESCE(d, tsn) = tsn", &[1, 2]),
    ("CASE WHEN id = 1 THEN d ELSE ts END = ts", &[1, 2]),
    ("GREATEST(d, tsn) = tsn", &[1, 2]),
    ("LEAST(d, ts) = ts", &[1, 2]),
    ("NULLIF(d, tsn) IS NULL", &[1, 2, 3]),
    ("(id, d) = (1, tsn)", &[1]),
    ("(id, d) IN ((1, tsn), (2, ts))", &[1, 2]),
    ("(id, tsn) <> (1, d)", &[2, 3]),
    ("d IN (tsn)", &[1, 2]),
    ("d IN (tsn::timestamptz)", &[1, 2]),
    ("tsn IN (d::timestamptz)", &[1, 2]),
    ("d IS DISTINCT FROM tsn::timestamptz", &[]),
    ("tsn IS NOT DISTINCT FROM d", &[1, 2, 3]),
    ("d BETWEEN tsn AND ts", &[1, 2]),
    ("d = ANY (ARRAY[tsn])", &[1, 2]),
    ("d IN (SELECT tsn FROM seen)", &[1, 2]),
    ("tsn IN (SELECT d FROM seen)", &[1, 2]),
    ("(id, d) IN (SELECT id, ts FROM seen)", &[1, 2]),
    ("(id, ts) IN (SELECT id, d FROM seen)", &[1, 2]),
    ("tsn = ANY (SELECT d FROM seen)", &[1, 2]),
    ("tsn = ANY (ARRAY(SELECT d FROM seen))", &[1, 2]),
    ("(tsn, id) = (SELECT d, seen.id FROM seen WHERE seen.id = 1)", &[1]),
    ("(d, id) = (SELECT tsn, seen.id FROM seen WHERE seen.id = 1)", &[1]),
    ("COALESCE(d, tsn, '2026-1-2') = '2026-1-2'", &[1, 3]),
    ("d IN (tsn, '2026-1-3')", &[1, 2]),
    ("d = ANY (ARRAY[d, ts])", &[1, 2]),
    ("d < ANY (SELECT tsn FROM seen)", &[1]),
    ("CASE WHEN id = 1 THEN '10:00:00+00'::timetz END IN ('10:00:00+00')", &[1]),
    ("tsn <= ALL (SELECT d FROM seen WHERE id = 1) AND tsn IS NOT NULL", &[1]),
];

const NUMBERS: &[(&str, &[i32])] = &[
    ("n = 1.5", &[1]),
    ("(id, n) = (1, 1.5)", &[1]),
    ("(id, n) <> (1, 1.5)", &[2, 3]),
    ("(n, d) = (1.5, '2026-1-2')", &[1]),
    ("(n, 1) IN ((1.5, 1))", &[1]),
    ("(id, n) = (1, '1.5')", &[1]),
    ("(1, 1.5) = (id, n)", &[1]),
    ("CASE n WHEN 1.5 THEN true END", &[1]),
    ("CASE n WHEN '1.5' THEN true END", &[1]),
    ("CASE 1.5 WHEN n THEN true END", &[1]),
    ("CASE WHEN id = 3 THEN 1.5 ELSE n END = 1.5", &[1, 3]),
    ("CASE WHEN id = 3 THEN '1.5' ELSE n END = 1.5", &[1, 3]),
    ("COALESCE(n, 1.5) = 1.5", &[1, 3]),
    ("COALESCE(n, '1.5') = '1.5'", &[1, 3]),
    ("GREATEST(n, '2') = 2", &[1, 3]),
    ("GREATEST(n, 2) = 2", &[1, 3]),
    ("NULLIF(n, 1.5) IS NULL", &[1, 3]),
    ("NULLIF(n, '1.5') IS NULL", &[1, 3]),
    ("n IN (1.5, 3)", &[1]),
    ("n IN ('1.5')", &[1]),
    ("n BETWEEN 1 AND '2'", &[1]),
    ("n IS DISTINCT FROM 1.5", &[2, 3]),
    ("n = ANY (ARRAY[1.5])", &[1]),
    ("1.5 = ANY (ARRAY[n])", &[1]),
    ("1.5 IN (SELECT n FROM seen)", &[1, 2, 3]),
    ("(id, 1.5) IN (SELECT id, n FROM seen)", &[1]),
    ("(n, id) = (SELECT 1.5, 1)", &[1]),
    ("n = (SELECT 1.5)", &[1]),
    (
        "n IN (1.5, (SELECT x.m FROM (SELECT id AS k, n AS m FROM seen) AS x WHERE x.k = id))",
        &[1, 2],
    ),
    ("(id, 1.5) = (SELECT s.id, s.n FROM seen AS s WHERE s.id = 1)", &[1]),
    ("n = 0.5 * id + 1.0", &[1]),
    ("n IN (SELECT 1.5)", &[1]),
    ("n NOT IN (SELECT 1.5)", &[2]),
    ("n > ANY (SELECT 1.5)", &[2]),
    ("n < ALL (SELECT 2.0) AND n IS NOT NULL", &[1]),
    ("id * 1.5 IN (SELECT n FROM seen)", &[1]),
    ("n IN (1.555, 2.250)", &[2]),
    ("n = ANY (ARRAY[1.555, 2.25])", &[2]),
    ("(id, n) IN ((1, 1.5), (2, 2.255))", &[1]),
    ("NULLIF(n, 1.555) = 1.5", &[1]),
    ("NULLIF(n, '1.555') = 1.5", &[1]),
    ("NULLIF(1.5, n) IS NULL", &[1]),
    ("COALESCE(n, '1.5') * 2 = 3", &[1, 3]),
    ("COALESCE(n, '-1.5') = -1.5", &[3]),
    ("(id, n) = (2, 2.250)", &[2]),
    ("(id, n) = (1, NULL)", &[]),
    ("n IN (1.5, NULL)", &[1]),
    ("-COALESCE(n, '1.5') = -1.5", &[1, 3]),
    ("COALESCE(n, '1.5') + 1 = 2.5", &[1, 3]),
    ("n * 2 IN (SELECT id FROM seen)", &[1]),
    ("n IN (SELECT 1 UNION ALL SELECT 1.5)", &[1]),
];

/// The conditions reading a number held in minor units beside a float.
const FLOATS: &[(&str, &[i32])] = &[
    ("n = f", &[1]),
    ("f = n", &[1]),
    ("n <> f", &[2]),
    ("n < f", &[2]),
    ("f > n", &[2]),
    ("n > r", &[1]),
    ("n = r", &[2]),
    ("n < 2::float8", &[1]),
    ("-n = -f", &[1]),
    ("(SELECT n) < f", &[2]),
    ("n + f = 3", &[1]),
    ("f - n = 0.75", &[2]),
    ("n * f = 2.25", &[1]),
    ("n / f = 0.75", &[2]),
    ("f / n = 1", &[1]),
    ("(n + 0.5) * f = 3", &[1]),
    ("n * 2 = f + 1.5", &[1, 2]),
    ("n IN (f)", &[1]),
    ("n IN (f, NULL)", &[1]),
    ("f IN (n, 3)", &[1, 2]),
    ("n IN (2.25::float8, 9)", &[2]),
    ("n BETWEEN r AND f", &[1, 2]),
    ("f BETWEEN 1 AND n", &[1]),
    ("n IS DISTINCT FROM f", &[2]),
    ("n IS NOT DISTINCT FROM f", &[1, 3]),
    ("(id, n) = (1, f)", &[1]),
    ("(n, id) IN ((f, 1), (f, 2))", &[1]),
    ("CASE n WHEN f THEN true END", &[1]),
    ("CASE WHEN id = 1 THEN n ELSE f END = f", &[1, 2]),
    ("COALESCE(n, f) = n", &[1, 2]),
    ("COALESCE(n, r) = r", &[2]),
    ("COALESCE(n, f, 9) IN (1.5, 9)", &[1, 3]),
    ("GREATEST(n, f) = f", &[1, 2]),
    ("GREATEST(n, 2, f) = 2", &[1, 3]),
    ("LEAST(n, f) = n", &[1, 2]),
    ("NULLIF(n, f) IS NULL", &[1, 3]),
    ("NULLIF(n, f) = 2.25", &[2]),
    ("NULLIF(f, n) = 3", &[2]),
    ("n = ANY (ARRAY[f])", &[1]),
    ("n = ANY (ARRAY[f, n])", &[1, 2]),
    ("f = ANY (ARRAY[n, 3])", &[1, 2]),
    ("n = ANY (ARRAY(SELECT f FROM seen))", &[1]),
    ("n IN (SELECT f FROM seen)", &[1]),
    ("f IN (SELECT n FROM seen)", &[1]),
    ("f IN (SELECT n * 2 FROM seen)", &[2]),
    ("f IN (SELECT n FROM seen UNION ALL SELECT n * 2 FROM seen)", &[1, 2]),
    ("n IN (SELECT f * 0.75 FROM seen)", &[2]),
    ("n * 2 IN (SELECT id * 3 FROM seen)", &[1]),
    ("f = ANY ((ARRAY[n, 3])::float8[])", &[1, 2]),
    ("n < ALL (ARRAY[f, 9])", &[2]),
    ("(id, n) IN (SELECT id, f FROM seen)", &[1]),
    ("(id, f) IN (SELECT id, n FROM seen)", &[1]),
    ("n < ALL (SELECT f FROM seen WHERE id = 2)", &[1, 2]),
    ("f > ANY (SELECT n FROM seen)", &[2]),
    ("n = (SELECT seen.f FROM seen WHERE seen.id = 1)", &[1]),
    ("f = (SELECT seen.n FROM seen WHERE seen.id = 1)", &[1]),
    ("(n, id) = (SELECT seen.f, seen.id FROM seen WHERE seen.id = 1)", &[1]),
];

const QUANTIFIED: &[(&str, &[i32])] = &[
    ("NULLIF(id, 3) < ALL (SELECT 2)", &[1]),
    ("n < ALL (SELECT 2.0)", &[1]),
    ("NOT (n < ALL (SELECT 2.0))", &[2]),
    ("n < ALL (SELECT n FROM seen WHERE id >= 2)", &[]),
    ("NOT (n < ALL (SELECT n FROM seen WHERE id >= 2))", &[2]),
    ("(n < ALL (SELECT n FROM seen WHERE id >= 2)) IS NULL", &[1, 3]),
    ("n < ALL (SELECT n FROM seen WHERE id > 3)", &[1, 2, 3]),
    ("n = ALL (SELECT 1.5)", &[1]),
    ("NOT (n < ANY (SELECT 2.0))", &[2]),
    ("n > ANY (SELECT n FROM seen WHERE id <> 2)", &[2]),
    ("NOT (n > ANY (SELECT n FROM seen WHERE id <> 2))", &[]),
    ("(n > ANY (SELECT n FROM seen WHERE id <> 2)) IS NULL", &[1, 3]),
    ("NOT (n < ANY (SELECT n FROM seen WHERE id > 3))", &[1, 2, 3]),
    ("NOT (n <> ANY (SELECT 1.5))", &[1]),
    ("id > ANY (ARRAY[1, 2])", &[2, 3]),
    ("id < ALL (ARRAY[2, 3])", &[1]),
    ("NOT (id < ALL (ARRAY[2, NULL]))", &[2, 3]),
];

/// The table the subqueries of the conditions read.
fn lookup() -> String {
    format!(
        "CREATE TABLE seen {COLUMNS}; GRANT SELECT, INSERT ON seen TO app;
         INSERT INTO seen VALUES {ROWS};"
    )
}

/// The replica holding `batch` as translated over the server's catalog.
fn apply_on_server(batch: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    let script = translate_on_server(batch, options).expect("translate");
    let mut replica = establish_connection();
    script.register_functions(&mut replica).expect("the helpers register");
    for statement in script.iter() {
        // Emitted DDL is not expressible via the typed DSL.
        diesel::sql_query(statement.to_string())
            .execute(&mut replica)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    replica
}

/// The conditions a query answers other rows for, `$1` bound to [`OWNER`],
/// each translated alike over both catalogs.
fn misread_by_queries(conditions: &[(&str, &[i32])]) -> Vec<String> {
    let batch = deployment::utc_script(&format!(
        "{} CREATE TABLE t {COLUMNS}; INSERT INTO t VALUES {ROWS};",
        lookup()
    ));
    let mut server = ServerDatabase::empty();
    server
        .connection()
        .batch_execute(&format!("SET TimeZone = 'UTC'; {batch}"))
        .expect("PostgreSQL takes the batch");
    let read_catalog = server.catalog(["public"]);
    let parsed = Pg2Sqlite::default().sql(&batch).expect("parse").build_schema().expect("a schema");
    let mut replica = apply_translated_ddl(&batch, &options());
    let mut misread = Vec::new();
    for (index, (condition, expected)) in conditions.iter().enumerate() {
        let query = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
        let (parameter, argument) = if condition.contains("$1") {
            ("(uuid)", format!("('{OWNER}')"))
        } else {
            ("", String::new())
        };
        server
            .connection()
            .batch_execute(&format!("PREPARE q{index}{parameter} AS {query}"))
            .unwrap_or_else(|error| panic!("{condition}: {error}"));
        let on_server = ids(diesel::sql_query(format!("EXECUTE q{index}{argument}"))
            .load(server.connection())
            .unwrap_or_else(|error| panic!("{condition}: {error}")));
        assert_eq!(on_server, *expected, "PostgreSQL answers {condition}");
        let source = Pg2Sqlite::default().sql(&query).expect("parse");
        let translated = match source.translate_to_sql_with_schema(&parsed, &options()) {
            Ok(translated) => translated,
            Err(refusal) => {
                misread.push(format!("{condition}: {refusal}"));
                continue;
            }
        };
        assert_eq!(
            source.translate_to_sql_with_schema(&read_catalog, &options()).expect("translate"),
            translated,
            "the catalogs translate {condition} differently"
        );
        let translated = translated.into_vec().pop().expect("a query");
        let on_replica = if parameter.is_empty() {
            diesel::sql_query(&translated).load(&mut replica)
        } else {
            diesel::sql_query(&translated).bind::<Text, _>(OWNER).load(&mut replica)
        };
        let on_replica = ids(on_replica.unwrap_or_else(|error| panic!("{translated}: {error}")));
        if on_replica != *expected {
            misread.push(format!("{condition}: {on_replica:?}, not {expected:?}\n  {translated}"));
        }
    }
    misread
}

#[test]
fn a_query_compares_a_literal_in_the_stored_form() {
    let misread = misread_by_queries(LITERALS);
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[test]
fn a_query_compares_a_bound_uuid_in_the_stored_form() {
    let misread = misread_by_queries(PARAMETERS);
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[test]
fn a_query_compares_dates_and_timestamps_in_the_wider_type() {
    let misread = misread_by_queries(MIXED_KINDS);
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[test]
fn a_query_compares_numbers_in_minor_units() {
    let misread = misread_by_queries(NUMBERS);
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[test]
fn a_query_reads_a_number_in_minor_units_beside_a_float() {
    let misread = misread_by_queries(FLOATS);
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[diesel::declare_sql_function]
extern "SQL" {
    fn sqrt(value: Nullable<Double>) -> Nullable<Double>;
    fn pow(base: Nullable<Double>, exponent: Nullable<Double>) -> Nullable<Double>;
}

#[test]
fn roots_and_powers_read_the_value_of_a_number_in_minor_units() {
    let batch = format!("CREATE TABLE t {COLUMNS}; INSERT INTO t VALUES {ROWS};");
    let options = options().with_math_functions_available();
    let mut server = ServerDatabase::empty();
    server
        .connection()
        .batch_execute(&format!("SET TimeZone = 'UTC'; {batch}"))
        .expect("PostgreSQL takes the batch");
    let batch = deployment::utc_script(&batch);
    let schema = Pg2Sqlite::default().sql(&batch).expect("parse").build_schema().expect("a schema");
    let mut replica = apply_translated_ddl(&batch, &options);
    sqrt_utils::register_impl(&mut replica, |value: Option<f64>| value.map(f64::sqrt))
        .expect("sqrt registers");
    pow_utils::register_impl(&mut replica, |base: Option<f64>, exponent: Option<f64>| {
        Some(base?.powf(exponent?))
    })
    .expect("pow registers");
    let translate = |condition: &str| {
        Pg2Sqlite::default()
            .sql(&format!("SELECT id FROM t WHERE {condition} ORDER BY id"))
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &options)
            .map(|script| script.into_vec().pop().expect("a query"))
    };
    for condition in ["|/ n = 1.5", "(||/ (n * 1.5)) > 1.4", "n ^ f < 2", "f ^ n > 4"] {
        let on_server =
            ids(diesel::sql_query(format!("SELECT id FROM t WHERE {condition} ORDER BY id"))
                .load(server.connection())
                .unwrap_or_else(|error| panic!("{condition}: {error}")));
        assert_eq!(on_server.len(), 1, "PostgreSQL answers {condition}");
        let translated =
            translate(condition).unwrap_or_else(|error| panic!("{condition}: {error}"));
        let on_replica = ids(diesel::sql_query(&translated)
            .load(&mut replica)
            .unwrap_or_else(|error| panic!("{translated}: {error}")));
        assert_eq!(on_replica, on_server, "{condition}\n  {translated}");
    }
    for condition in ["n ^ 2 > 3", "id ^ n > 3", "n ^ n > 3"] {
        let error = translate(condition).expect_err(condition).to_string();
        assert!(error.contains("DOUBLE PRECISION"), "{condition}: {error}");
    }
}

#[test]
fn a_quantified_comparison_over_a_subquery_answers_null() {
    let misread = misread_by_queries(QUANTIFIED);
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[test]
fn numbers_of_no_common_scale_are_refused() {
    let batch = format!("{} CREATE TABLE t {COLUMNS};", lookup());
    let schema = Pg2Sqlite::default().sql(&batch).expect("parse").build_schema().expect("a schema");
    for (condition, refusal) in [
        ("n IN (SELECT 1.5 UNION ALL SELECT n FROM seen)", "is not settled"),
        ("f IN (SELECT 1.5 UNION ALL SELECT n FROM seen)", "is not settled"),
        ("f = ANY ((ARRAY[n, 3])::_float8)", "_float8 has no SQLite equivalent"),
        ("n = (SELECT 1.0000000000000000001)", "at scale 19"),
        ("(id, n) = (1, 1.0000000000000000001)", "NUMERIC(18,19)"),
        ("(id, n) = (1, 'NaN')", "NUMERIC"),
    ] {
        let error = Pg2Sqlite::default()
            .sql(&format!("SELECT id FROM t WHERE {condition}"))
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &options())
            .expect_err(condition)
            .to_string();
        assert!(error.contains(refusal), "{condition}: {error}");
    }
}

#[test]
fn a_query_compares_a_bound_number_in_minor_units() {
    let batch = format!("CREATE TABLE t {COLUMNS}; INSERT INTO t VALUES {ROWS};");
    let mut server = ServerDatabase::empty();
    server
        .connection()
        .batch_execute(&format!("SET TimeZone = 'UTC'; {batch}"))
        .expect("PostgreSQL takes the batch");
    let batch = deployment::utc_script(&batch);
    let schema = Pg2Sqlite::default().sql(&batch).expect("parse").build_schema().expect("a schema");
    let mut replica = apply_translated_ddl(&batch, &options());
    for (index, (condition, expected)) in [
        ("(id, n) = (1, $1)", vec![1]),
        ("CASE n WHEN $1 THEN true END", vec![1]),
        ("n = ANY (ARRAY[$1, 9.5])", vec![1]),
        ("n IN ($1, 2.250)", vec![1, 2]),
    ]
    .into_iter()
    .enumerate()
    {
        let query = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
        server
            .connection()
            .batch_execute(&format!("PREPARE q{index}(numeric) AS {query}"))
            .unwrap_or_else(|error| panic!("{condition}: {error}"));
        let on_server = ids(diesel::sql_query(format!("EXECUTE q{index}(1.5)"))
            .load(server.connection())
            .expect("PostgreSQL reads"));
        assert_eq!(on_server, expected, "PostgreSQL answers {condition}");
        let translated = Pg2Sqlite::default()
            .sql(&query)
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &options())
            .unwrap_or_else(|error| panic!("{condition}: {error}"))
            .into_vec()
            .pop()
            .expect("a query");
        let on_replica = ids(diesel::sql_query(&translated)
            .bind::<diesel::sql_types::Double, _>(1.5)
            .load(&mut replica)
            .unwrap_or_else(|error| panic!("{translated}: {error}")));
        assert_eq!(on_replica, expected, "{condition}\n  {translated}");
    }
}

#[test]
fn a_policy_compares_operands_in_the_stored_form() {
    let mut batch = lookup();
    for (table, (condition, _)) in LITERALS
        .iter()
        .chain(MIXED_KINDS)
        .chain(NUMBERS)
        .chain(FLOATS)
        .chain(QUANTIFIED)
        .enumerate()
    {
        write!(
            batch,
            "CREATE TABLE t{table} {COLUMNS};
             GRANT SELECT, INSERT ON t{table} TO app;
             INSERT INTO t{table} VALUES {ROWS};
             ALTER TABLE t{table} ENABLE ROW LEVEL SECURITY;
             CREATE POLICY writable ON t{table} FOR INSERT TO app WITH CHECK (true);
             CREATE POLICY readable ON t{table} FOR SELECT TO app USING ({condition});"
        )
        .expect("a string takes any text");
    }
    let batch = deployment::utc_script(&batch);
    let mut server = ServerDatabase::empty();
    server
        .connection()
        .batch_execute(&format!("SET TimeZone = 'UTC'; {batch} SET ROLE app;"))
        .expect("PostgreSQL takes the batch");
    let options = options().acting_as("app").with_rls_audit_table_name("rls_audit");
    // PostgreSQL stores a comparison of rows as one of their fields, so the
    // two catalogs translate it to different SQL answering the same rows.
    let mut replicas = [
        ("ParserDB", apply_translated_ddl_parserdb(&batch, &options)),
        ("the server", apply_on_server(&batch, &options)),
    ];
    let mut misread = Vec::new();
    for (table, (condition, expected)) in LITERALS
        .iter()
        .chain(MIXED_KINDS)
        .chain(NUMBERS)
        .chain(FLOATS)
        .chain(QUANTIFIED)
        .enumerate()
    {
        let query = format!("SELECT id FROM t{table} ORDER BY id");
        let on_server =
            ids(diesel::sql_query(&query).load(server.connection()).expect("PostgreSQL reads"));
        assert_eq!(on_server, *expected, "PostgreSQL answers {condition}");
        for (catalog, replica) in &mut replicas {
            let on_replica = ids(diesel::sql_query(&query).load(replica).expect("the view reads"));
            if on_replica != *expected {
                misread
                    .push(format!("{condition} over {catalog}: {on_replica:?}, not {expected:?}"));
            }
        }
    }
    assert!(misread.is_empty(), "{}", misread.join("\n"));
}

#[derive(diesel::QueryableByName)]
struct Answer {
    #[diesel(sql_type = diesel::sql_types::Nullable<Text>)]
    answer: Option<String>,
}

#[test]
fn nullif_answers_its_first_operand_in_its_own_type() {
    let table = "CREATE TABLE days (d DATE, tsn TIMESTAMP);
                 INSERT INTO days VALUES ('2026-01-02', '2026-01-02 00:00:00');";
    let mut server = ServerDatabase::empty();
    server
        .connection()
        .batch_execute(&format!("SET TimeZone = 'UTC'; {table}"))
        .expect("PostgreSQL takes the batch");
    for (value, expected) in [
        ("NULLIF(d, tsn)", None),
        ("NULLIF(d, '2026-01-09'::timestamp)", Some("2026-01-02")),
        ("NULLIF(d, '2026-01-09'::timestamptz)", Some("2026-01-02")),
        ("NULLIF(tsn, '2026-01-09'::timestamptz)", Some("2026-01-02 00:00:00")),
        ("NULLIF(tsn, '2026-01-09'::date)", Some("2026-01-02 00:00:00")),
        ("NULLIF(tsn, d)", None),
    ] {
        let on_server: Answer =
            diesel::sql_query(format!("SELECT ({value})::text AS answer FROM days"))
                .get_result(server.connection())
                .unwrap_or_else(|error| panic!("{value}: {error}"));
        assert_eq!(on_server.answer.as_deref(), expected, "PostgreSQL answers {value}");
        let on_replica = run_translated_utc(&format!("{table} SELECT {value} FROM days;"));
        assert_eq!(on_replica, [expected.map(str::to_owned)], "{value}");
    }
}

#[test]
fn a_date_beside_an_instant_keeps_the_time_of_day() {
    for (condition, expected) in [
        ("today IN (now())", "0"),
        ("today BETWEEN now() AND now()", "0"),
        ("today IS DISTINCT FROM now()", "1"),
    ] {
        let rows = run_translated_utc(&format!(
            "CREATE TABLE days (today DATE); INSERT INTO days VALUES (CURRENT_DATE);
             SELECT {condition} FROM days;"
        ));
        assert_eq!(rows, [Some(expected.to_owned())], "{condition}");
    }
}
