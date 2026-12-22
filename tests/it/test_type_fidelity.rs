//! Type-fidelity tests from the TypeFidelity scout hunt.
//!
//! Each test corresponds to a numbered finding and asserts either the
//! refusal message for constructs the target cannot represent, or the
//! round-trip value for constructs that must translate faithfully.
//!
//! Every assertion executes the emitted SQL through diesel against the emitted
//! DDL.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation},
    warnings::TranslationWarning,
};
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

fn default_opts() -> Pg2SqliteOptions {
    crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
}

fn array_opts() -> Pg2SqliteOptions {
    use pg2sqlite::traits::ArrayRepresentation;
    crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_array_representation(ArrayRepresentation::Json)
}

fn text_uuid_opts() -> Pg2SqliteOptions {
    crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_uuid_representation(UuidRepresentation::Text)
}

/// Translate and execute, then return the first column of the last query as
/// a `Vec<Option<String>>`.
fn query_rows(pg: &str, opts: &Pg2SqliteOptions) -> Vec<Option<String>> {
    run_translated_with(pg, opts)
}

/// Expect translation to fail with a message containing `needle`.
fn expect_refusal(pg: &str, opts: &Pg2SqliteOptions, needle: &str) {
    let err = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate(opts)
        .expect_err("expected a refusal");
    assert!(
        err.to_string().contains(needle),
        "refusal message must contain {needle:?}, got: {err}"
    );
}

fn expect_refusal_parserdb(pg: &str, opts: &Pg2SqliteOptions, needle: &str) {
    let err = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate(opts)
        .expect_err("expected a refusal");
    assert!(
        err.to_string().contains(needle),
        "refusal message must contain {needle:?}, got: {err}"
    );
}

/// Translate and return the warnings.
fn warnings(pg: &str, opts: &Pg2SqliteOptions) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(opts)
        .expect("translate")
        .warnings
}

#[test]
fn nan_cast_to_double_is_refused() {
    expect_refusal(
        "CREATE TABLE t (col double precision);
         INSERT INTO t VALUES ('NaN'::double precision);",
        &default_opts(),
        "NaN",
    );
}

#[test]
fn a_float_infinity_is_stored_and_compared_as_sqlite_real_infinity() {
    let rows = query_rows(
        "CREATE TABLE t (col double precision, other real);
         INSERT INTO t VALUES ('Infinity'::double precision, '-Infinity'::real), (1, 1);
         INSERT INTO t (col, other) VALUES ('-inf', '+infinity');
         SELECT col FROM t WHERE col = 'Infinity' OR other = 'Infinity';",
        &default_opts(),
    );
    assert_eq!(rows, [Some("inf".to_string()), Some("-inf".to_string())]);
}

#[test]
fn a_finite_string_literal_in_a_double_column_still_translates() {
    let rows = query_rows(
        "CREATE TABLE t (col double precision);
         INSERT INTO t (col) VALUES ('1.5');
         SELECT col FROM t;",
        &default_opts(),
    );
    assert_eq!(rows, vec![Some("1.5".to_string())]);
}

#[test]
fn bit_varying_n_accepts_at_boundary_and_rejects_past_it() {
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql("CREATE TABLE t (col bit varying(3));")
        .expect("parse")
        .translate_to_sql(&default_opts())
        .expect("translate")
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};")).unwrap_or_else(|e| panic!("{e}\n{s}"));
    }
    conn.batch_execute("INSERT INTO t VALUES ('101');").expect("3-bit value into bit varying(3)");
    let err = conn
        .batch_execute("INSERT INTO t VALUES ('1010');")
        .expect_err("4-bit value into bit varying(3) must fail");
    assert!(err.to_string().contains("CHECK"), "rejection must come from CHECK, got: {err}");
}

#[test]
fn bit_literals_store_expanded_digits() {
    for (column_type, literal, expected) in
        &[("bit varying(8)", "B'010'", "010"), ("bit(8)", "X'1A'", "00011010")]
    {
        let rows = query_rows(
            &format!(
                "CREATE TABLE t (col {column_type}); INSERT INTO t (col) VALUES ({literal}); SELECT col FROM t;"
            ),
            &default_opts(),
        );
        assert_eq!(rows, vec![Some(expected.to_string())], "{literal}");
    }
}

#[test]
fn a_non_binary_digit_in_a_bit_column_is_refused() {
    // PostgreSQL answers `"2" is not a valid binary digit`; the replica
    // stored '012' because the CHECK counted length only.
    expect_refusal_parserdb(
        "CREATE TABLE t (col bit(3));
         INSERT INTO t (col) VALUES ('012');",
        &default_opts(),
        "binary digit",
    );
}

#[test]
fn a_non_binary_value_written_later_fails_the_check() {
    // A write the translator never sees must fail in the replica too.
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql("CREATE TABLE t (col bit(3));")
        .expect("parse")
        .translate_to_sql(&default_opts())
        .expect("translate")
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};")).unwrap_or_else(|e| panic!("DDL failed: {e}\n{s}"));
    }
    conn.batch_execute("INSERT INTO t VALUES ('010');").expect("three binary digits");
    let err = conn
        .batch_execute("INSERT INTO t VALUES ('012');")
        .expect_err("a non-binary digit must fail the CHECK");
    assert!(err.to_string().contains("CHECK"), "rejection must come from CHECK, got: {err}");
}

#[test]
fn bytea_odd_nibble_hex_literal_is_refused() {
    // '\xfff' has 3 hex digits — odd number of nibbles — PostgreSQL refuses.
    expect_refusal_parserdb(
        "CREATE TABLE t (col bytea);
         INSERT INTO t VALUES ('\\xfff');",
        &default_opts(),
        "nibble",
    );
}

#[test]
fn bytea_hex_value_is_accessible_after_insert() {
    // The stored bytes must be retrievable; encode(col, 'hex') reads them back.
    let rows = query_rows(
        "CREATE TABLE t (col bytea);
         INSERT INTO t VALUES ('\\x414243');
         SELECT encode(col, 'hex') FROM t;",
        &default_opts(),
    );
    assert_eq!(rows, vec![Some("414243".to_string())]);
}

#[test]
fn smallint_above_upper_bound_is_rejected() {
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    let stmts = BothCatalogs::default()
        .sql("CREATE TABLE t (col smallint);")
        .expect("parse")
        .translate_to_sql(&default_opts())
        .expect("translate")
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};")).unwrap_or_else(|e| panic!("{e}\n{s}"));
    }
    let err = conn
        .batch_execute("INSERT INTO t VALUES (32768);")
        .expect_err("32768 must fail the smallint range CHECK");
    assert!(err.to_string().contains("CHECK"), "got: {err}");
}

#[test]
fn numeric_scaled_array_column_is_refused() {
    // A numeric(10,2)[] column would store elements in decimal while the
    // scalar column stores minor units, making comparisons between them fail.
    expect_refusal(
        "CREATE TABLE t (a numeric(10,2), b numeric(10,2)[]);",
        &array_opts(),
        "NUMERIC",
    );
}

fn blob_uuid_array_opts() -> Pg2SqliteOptions {
    array_opts().with_uuid_representation(UuidRepresentation::Blob)
}

#[test]
fn arrays_built_from_blob_stored_elements_are_refused() {
    let schema = "CREATE TABLE t (id INT PRIMARY KEY, b BYTEA, u UUID, tags TEXT[]);";
    for (query, element) in [
        ("SELECT ARRAY[b] FROM t;", "BYTEA"),
        ("SELECT ARRAY['\\x0102'::bytea] FROM t;", "BYTEA"),
        ("SELECT ARRAY[(u)] FROM t;", "UUID"),
        ("SELECT array_agg(u) FROM t;", "UUID"),
        ("SELECT array_append(tags, b) FROM t;", "BYTEA"),
        ("SELECT array_prepend(b, tags) FROM t;", "BYTEA"),
        ("SELECT tags || b FROM t;", "BYTEA"),
        ("SELECT array_replace(tags, NULL, b) FROM t;", "BYTEA"),
        ("SELECT CAST(NULL AS UUID[]) FROM t;", "UUID"),
    ] {
        expect_refusal_parserdb(
            &format!("{schema} {query}"),
            &blob_uuid_array_opts(),
            &format!("a JSON array cannot hold the BLOB {element} is stored as"),
        );
    }
}

#[test]
fn a_literal_argument_picks_the_overload_whose_result_decides_the_refusal() {
    let schema = "CREATE TABLE t (id INT PRIMARY KEY);
         CREATE FUNCTION g(x INT) RETURNS BYTEA LANGUAGE sql AS $$ SELECT '\\x01'::bytea $$;
         CREATE FUNCTION g(x BIGINT) RETURNS TEXT LANGUAGE sql AS $$ SELECT 'a' $$;
         CREATE FUNCTION g(x NUMERIC) RETURNS TEXT LANGUAGE sql AS $$ SELECT 'a' $$;
         CREATE FUNCTION g(x BOOLEAN) RETURNS BYTEA LANGUAGE sql AS $$ SELECT '\\x01'::bytea $$;
         CREATE FUNCTION h(x INT[]) RETURNS BYTEA LANGUAGE sql AS $$ SELECT '\\x01'::bytea $$;
         CREATE FUNCTION h(x TEXT[]) RETURNS TEXT LANGUAGE sql AS $$ SELECT 'a' $$;";
    let opts = array_opts().with_user_defined_functions(["g", "h"]);
    for refused in ["g(1)", "g(true)", "h(ARRAY[id])"] {
        expect_refusal_parserdb(
            &format!("{schema} SELECT ARRAY[{refused}] FROM t;"),
            &opts,
            "a JSON array cannot hold the BLOB BYTEA is stored as",
        );
    }
    // A bound parameter has no type, so the overloads disagree and nothing is
    // refused.
    for accepted in [
        "g(3000000000)",
        "g(1.5)",
        "g(1e3)",
        "g(99999999999999999999)",
        "g($1)",
        "h(ARRAY['a'::text])",
    ] {
        Pg2Sqlite::default()
            .sql(&format!("{schema} SELECT ARRAY[{accepted}] FROM t;"))
            .expect("parse")
            .translate(&opts)
            .unwrap_or_else(|e| panic!("ARRAY[{accepted}] returns text, got: {e}"));
    }
}

/// A table with one row holding `\x0102` and one holding NULL, then `query`.
fn bytea_rows(query: &str) -> Vec<Option<String>> {
    query_rows(
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, b BYTEA);
             INSERT INTO t VALUES (1, '\\x0102'), (2, NULL);
             {query}"
        ),
        &default_opts(),
    )
}

#[test]
fn bytea_concatenation_answers_bytes() {
    // SQLite's || answers TEXT for two blobs, so the bytes came back as a
    // string where PostgreSQL answers bytea.
    assert_eq!(
        bytea_rows("SELECT b || b FROM t ORDER BY id;"),
        vec![Some("[1, 2, 1, 2]".to_owned()), None]
    );
    assert_eq!(
        bytea_rows("SELECT b || '\\x03' FROM t ORDER BY id;"),
        vec![Some("[1, 2, 3]".to_owned()), None]
    );
    assert_eq!(bytea_rows("SELECT b || NULL FROM t ORDER BY id;"), vec![None, None]);
}

#[test]
fn bytea_concatenated_with_text_answers_the_hex_text() {
    // PostgreSQL reads `bytea || text` as text concatenation over the bytea's
    // output form.
    assert_eq!(
        bytea_rows("SELECT b || 'ab'::text FROM t ORDER BY id;"),
        vec![Some("\\x0102ab".to_owned()), None]
    );
    assert_eq!(
        bytea_rows("SELECT 'ab'::text || b FROM t ORDER BY id;"),
        vec![Some("ab\\x0102".to_owned()), None]
    );
}

#[test]
fn encode_of_a_null_bytea_is_null() {
    // SQLite's hex(NULL) is the empty string, where PostgreSQL's encode is
    // strict.
    assert_eq!(
        bytea_rows("SELECT encode(b, 'hex') FROM t ORDER BY id;"),
        vec![Some("0102".to_owned()), None]
    );
}

#[test]
fn bytea_operators_postgresql_cannot_resolve_are_refused() {
    let schema = "CREATE TABLE t (id INT PRIMARY KEY, b BYTEA);";
    for (query, needle) in [
        ("SELECT b || id FROM t;", "|| over BYTEA and INT has no PostgreSQL operator"),
        ("SELECT b + NULL FROM t;", "+ over BYTEA and an untyped value has no PostgreSQL operator"),
        ("SELECT b || g() FROM t;", "|| beside a BYTEA value needs the type of g()"),
        ("SELECT g() || b FROM t;", "|| beside a BYTEA value needs the type of g()"),
        // An untyped literal beside bytea is read as bytea, and only the hex
        // format is unambiguous.
        ("SELECT b || 'abc' FROM t;", "bytea literal 'abc' is not in the PostgreSQL hex format"),
        ("SELECT 'abc' || b FROM t;", "bytea literal 'abc' is not in the PostgreSQL hex format"),
    ] {
        expect_refusal_parserdb(
            &format!("{schema} {query}"),
            &default_opts().with_user_defined_functions(["g"]),
            needle,
        );
    }
}

#[test]
fn an_array_of_a_subquery_with_no_readable_type_still_translates() {
    // A PL/pgSQL variable is read through a subquery the statement's scope
    // does not record, and a function relation's columns are opaque. Neither
    // says the element is a BLOB, so the array translates.
    crate::helpers::execute_all_parserdb(
        "CREATE TABLE t (id INTEGER PRIMARY KEY);
         CREATE TABLE log (id INTEGER PRIMARY KEY, tags INT[]);
         CREATE TABLE src (id INTEGER PRIMARY KEY, v INTEGER);
         CREATE FUNCTION f() RETURNS TRIGGER AS $$
         DECLARE v_n INTEGER := 3;
         BEGIN INSERT INTO log (tags) SELECT array_agg(v_n) FROM src; RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
         INSERT INTO src VALUES (1, 1);
         INSERT INTO t VALUES (1);",
        &array_opts(),
    );
    crate::helpers::execute_all_parserdb(
        "CREATE TABLE t (id INT PRIMARY KEY);
         SELECT ARRAY[(SELECT name FROM pragma_table_info('t') LIMIT 1)] FROM t;",
        &array_opts().with_user_defined_functions(["pragma_table_info"]),
    );
}

#[test]
fn an_unresolved_column_in_an_array_element_is_reported() {
    let error = Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY); SELECT ARRAY[CASE WHEN id > 0 THEN missing END] FROM t;")
        .expect("parse")
        .translate(&array_opts())
        .expect_err("missing is no column of t");
    assert_eq!(error.to_string(), r#"column "missing" does not exist"#, "{error:?}");
}

#[test]
fn uuid_array_column_round_trips_when_uuids_are_text() {
    let opts = array_opts().with_uuid_representation(UuidRepresentation::Text);
    assert_eq!(
        query_rows(
            "CREATE TABLE u (id INT PRIMARY KEY, ids UUID[]);
             INSERT INTO u VALUES (1, ARRAY['00010203-0405-0607-0809-0a0b0c0d0e0f'::uuid]);
             SELECT ids FROM u;",
            &opts,
        ),
        vec![Some(r#"["00010203-0405-0607-0809-0a0b0c0d0e0f"]"#.to_string())]
    );
}

#[test]
fn string_cast_to_integer_array_is_refused() {
    // '{{1,2},{3,4}}'::integer[][] stores PG array text in the JSON column;
    // every later json_extract then fails with "malformed JSON".
    expect_refusal(
        "CREATE TABLE t (col integer[][]);
         SELECT '{{1,2},{3,4}}'::integer[][];",
        &array_opts(),
        "ARRAY",
    );
}

#[test]
fn uuid_text_invalid_literal_is_refused() {
    expect_refusal_parserdb(
        "CREATE TABLE t (id uuid);
         INSERT INTO t VALUES ('not-a-uuid'::uuid);",
        &text_uuid_opts(),
        "invalid input syntax for type uuid",
    );
}

#[test]
fn uuid_text_braced_upper_is_canonicalised() {
    // PostgreSQL normalises '{550E8400-E29B-41D4-A716-446655440000}' to
    // '550e8400-e29b-41d4-a716-446655440000'.  The Text replica must store
    // the same canonical form so equality holds.
    let rows = query_rows(
        "CREATE TABLE t (id uuid);
         INSERT INTO t VALUES ('{550E8400-E29B-41D4-A716-446655440000}'::uuid);
         SELECT id FROM t;",
        &text_uuid_opts(),
    );
    assert_eq!(
        rows,
        vec![Some("550e8400-e29b-41d4-a716-446655440000".to_string())],
        "braced/upper UUID must be stored in canonical form, got {rows:?}"
    );
}

#[test]
fn a_fractional_second_is_stored_as_postgresql_prints_it() {
    // PostgreSQL 18.6 rounds the fraction to microseconds with rint, ties to
    // even, drops its trailing zeros, and carries a rounded-up fraction into
    // the second, the minute and the day.
    for (column, literal, printed) in [
        ("timestamp", "2024-01-02 03:04:05.500", "2024-01-02 03:04:05.5"),
        ("timestamp", "2024-01-02 03:04:06.1234567", "2024-01-02 03:04:06.123457"),
        ("timestamp", "2024-01-02 03:04:05.000", "2024-01-02 03:04:05"),
        ("timestamp", "2024-01-02 03:04:59.9999995", "2024-01-02 03:05:00"),
        ("timestamp", "2024-12-31 23:59:59.9999999", "2025-01-01 00:00:00"),
        ("timestamp", "2024-01-02 24:00:00.0", "2024-01-03 00:00:00"),
        ("time", "03:04:05.500", "03:04:05.5"),
        ("time", "03:04:05.0000015", "03:04:05.000002"),
        ("time", "03:04:05.0000005", "03:04:05"),
        ("time", "23:59:59.9999999", "24:00:00"),
        ("time", "24:00:00.0000001", "24:00:00"),
        ("time with time zone", "03:04:05.500+02", "03:04:05.5+02:00"),
        ("time with time zone", "03:04:06.000+02", "03:04:06+02:00"),
        ("time with time zone", "23:59:59.9999999+02", "24:00:00+02:00"),
    ] {
        let rows = query_rows(
            &format!(
                "CREATE TABLE t (v {column});
                 INSERT INTO t (v) VALUES ('{literal}');
                 SELECT v FROM t;"
            ),
            &default_opts(),
        );
        assert_eq!(rows, vec![Some(printed.to_string())], "{column} '{literal}'");
    }
}

#[test]
fn spellings_of_one_fraction_compare_equal() {
    for (column, stored, comparand) in [
        ("timestamp", "2024-01-02 03:04:05.500", "'2024-01-02 03:04:05.5'"),
        ("timestamp", "2024-01-02 03:04:05.5", "'2024-01-02 03:04:05.500'"),
        ("timestamp", "2024-01-02 03:04:05.500", "TIMESTAMP '2024-01-02 03:04:05.5'"),
        ("time", "03:04:05.500", "'03:04:05.5'"),
        ("time with time zone", "03:04:06.000+02", "'03:04:06+02'"),
    ] {
        let rows = query_rows(
            &format!(
                "CREATE TABLE t (v {column});
                 INSERT INTO t (v) VALUES ('{stored}');
                 SELECT count(*) FROM t WHERE v = {comparand};"
            ),
            &default_opts(),
        );
        assert_eq!(rows, vec![Some("1".to_string())], "{column} '{stored}' = {comparand}");
    }
}

#[test]
fn a_style_dependent_date_is_refused() {
    // '1/2/2024' is 2 January under the default DateStyle and 1 February
    // under DMY, which is server state the translator cannot read.
    expect_refusal(
        "CREATE TABLE t (d date);
         INSERT INTO t (d) VALUES ('1/2/2024');",
        &default_opts(),
        "1/2/2024",
    );
}

#[test]
fn a_relative_date_keyword_is_refused() {
    // 'today' is resolved when PostgreSQL reads it, so storing the word
    // itself would freeze a value that was meant to be a date.
    expect_refusal(
        "CREATE TABLE t (d date);
         INSERT INTO t (d) VALUES ('today');",
        &default_opts(),
        "today",
    );
}

/// Every expected value here is what PostgreSQL 17 prints for the literal,
/// measured in Docker under the default `IntervalStyle`.
fn interval_text(literal: &str) -> Vec<Option<String>> {
    query_rows(
        &format!(
            "CREATE TABLE t (iv interval);
             INSERT INTO t (iv) VALUES ('{literal}');
             SELECT iv FROM t;"
        ),
        &default_opts(),
    )
}

#[test]
fn interval_literals_normalize_units_signs_and_clocks() {
    for (literal, expected) in &[
        ("1 day 2:03:04", "1 day 02:03:04"),
        ("26 hours", "26:00:00"),
        ("100:00:00", "100:00:00"),
        ("24:00:00", "24:00:00"),
        ("90 minutes", "01:30:00"),
        ("1.5 months", "1 mon 15 days"),
        ("1.05 months", "1 mon 1 day 12:00:00"),
        ("12 months", "1 year"),
        ("1-2", "1 year 2 mons"),
        ("2 days ago", "-2 days"),
        ("0", "00:00:00"),
        ("5", "00:00:05"),
        ("1:2.5", "00:01:02.5"),
        ("1-2 3 4:05:06", "1 year 2 mons 3 days 04:05:06"),
        ("-1-2 -3 -4:05:06", "-1 years -2 mons -3 days -04:05:06"),
        ("P0001-02-03T04:05:06", "1 year 2 mons 3 days 04:05:06"),
        ("P00010203T040506", "1 year 2 mons 3 days 04:05:06"),
        ("1 day,2 hours", "1 day 02:00:00"),
        ("-1 day 2 hours", "-1 days +02:00:00"),
        ("-1 day +2 hours", "-1 days +02:00:00"),
        ("-1 mon 2 days", "-1 mons +2 days"),
        ("-1 day -2 hours", "-1 days -02:00:00"),
        ("1 year -1 day", "1 year -1 days"),
        ("1 day 02:00:00", "1 day 02:00:00"),
        ("-1 year 1 day 2 hours", "-1 years +1 day 02:00:00"),
        ("1 mon -1 day 2 hours", "1 mon -1 days +02:00:00"),
        ("3 weeks", "21 days"),
        ("P1W", "7 days"),
        ("P1Y2M3DT4H5M6S", "1 year 2 mons 3 days 04:05:06"),
        ("1 12:00", "1 day 12:00:00"),
    ] {
        assert_eq!(interval_text(literal), vec![Some(expected.to_string())], "{literal}");
    }
}

/// Refuses a literal written into a temporal column of `kind`, returning the
/// message.
fn temporal_refusal(kind: &str, literal: &str) -> String {
    BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE t (v {kind});
             INSERT INTO t (v) VALUES ('{literal}');"
        ))
        .expect("parse")
        .translate(&default_opts())
        .expect_err("expected a refusal")
        .to_string()
}

#[test]
fn an_offset_in_a_timestamp_without_a_zone_is_ignored() {
    assert_eq!(
        query_rows("SELECT TIMESTAMP '2024-01-02 03:04:05+02';", &default_opts()),
        [Some("2024-01-02 03:04:05".to_string())]
    );
}

#[test]
fn a_typed_temporal_literal_prints_like_a_column_value() {
    for (typed, printed) in &[
        ("date '2024-3-5'", "2024-03-05"),
        ("time '03:04:05.500'", "03:04:05.5"),
        ("time '03:04'", "03:04:00"),
        ("time with time zone '3:4+2'", "03:04:00+02:00"),
        ("time with time zone '03:04:05.500+02'", "03:04:05.5+02:00"),
        ("time with time zone '03:04:05Z'", "03:04:05+00:00"),
        ("timestamp '2024-1-2 3:4'", "2024-01-02 03:04:00"),
        ("timestamp '2024-01-02T03:04:05'", "2024-01-02 03:04:05"),
        ("timestamp '2024-01-02'", "2024-01-02 00:00:00"),
        ("timestamp with time zone '2024-01-02T03:04:05+02'", "2024-01-02 01:04:05.000000+00:00"),
        ("DATE 'Jan 2 2024'", "2024-01-02"),
        ("DATE '2 January 2024'", "2024-01-02"),
        ("TIME '12:00:00 PM'", "12:00:00"),
        ("TIMESTAMP 'epoch'", "1970-01-01 00:00:00"),
        ("TIME 'allballs'", "00:00:00"),
        ("TIME '23:59:60'", "24:00:00"),
        ("TIME '12:00:00.'", "12:00:00"),
    ] {
        let rows = query_rows(&format!("SELECT {typed};"), &default_opts());
        assert_eq!(rows, vec![Some(printed.to_string())], "{typed}");
    }
}

#[test]
fn an_invalid_typed_temporal_literal_is_refused() {
    for typed in [
        "date '2024-13-01'",
        "time '25:00:00'",
        "timestamp '2024-02-30 00:00:00'",
        "time with time zone '03:04:05+99'",
        "timestamptz '2024-13-01 00:00:00'",
    ] {
        expect_refusal_parserdb(&format!("SELECT {typed};"), &default_opts(), "out of range");
    }
}

#[test]
fn a_non_temporal_typed_string_keeps_its_cast() {
    // TEXT has no temporal kind, so the cast path is the one it takes.
    let rows = query_rows("SELECT TEXT 'hello';", &default_opts());
    assert_eq!(rows, vec![Some("hello".to_string())]);
}

/// Refuses a literal written into a column of interval type `column`,
/// returning the message.
fn interval_refusal(column: &str, literal: &str) -> String {
    BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE t (iv {column});
             INSERT INTO t (iv) VALUES ('{literal}');"
        ))
        .expect("parse")
        .translate(&default_opts())
        .expect_err("expected a refusal")
        .to_string()
}

fn interval_refusal_parserdb(column: &str, literal: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!(
            "CREATE TABLE t (iv {column});
             INSERT INTO t (iv) VALUES ('{literal}');"
        ))
        .expect("parse")
        .translate(&default_opts())
        .expect_err("expected a refusal")
        .to_string()
}

#[test]
fn an_interval_postgresql_refuses_is_refused_with_its_message() {
    const SYNTAX: &str = "invalid input syntax for type interval";
    const FIELD: &str = "interval field value out of range";
    // What PostgreSQL 18 answers for each literal.
    for (literal, message) in [
        ("2 fortnights", SYNTAX),
        ("2 3 days", SYNTAX),
        ("days", SYNTAX),
        ("1:2:3:4", SYNTAX),
        ("P1X", SYNTAX),
        ("P1H", SYNTAX),
        ("P1Y2", SYNTAX),
        ("1.2.3 days", SYNTAX),
        ("1 day 1 day", SYNTAX),
        ("1 hour 01:00", SYNTAX),
        ("0.5 seconds 1 millisecond", SYNTAX),
        ("ago", SYNTAX),
        ("@", SYNTAX),
        ("P1D ago", SYNTAX),
        ("p1d", SYNTAX),
        ("1:60", FIELD),
        ("1-12", FIELD),
        ("2147483648 days", FIELD),
        ("178956971 years", "interval out of range"),
    ] {
        let refusal = interval_refusal_parserdb("interval", literal);
        assert!(refusal.contains(message), "{literal}: {refusal}");
    }
}

#[test]
fn an_infinite_interval_is_refused() {
    for literal in ["infinity", "-infinity"] {
        let refusal = interval_refusal("interval", literal);
        assert!(refusal.contains("infinite"), "{literal}: {refusal}");
    }
}

#[test]
fn a_fractional_microsecond_rounds_as_postgresql_rounds_it() {
    for (literal, printed) in [
        ("1.999999999 millisecond", "00:00:00.002"),
        ("0.333333333 hours", "00:19:59.999999"),
        ("0.0000015 seconds", "00:00:00.000001"),
        ("0.0000025 seconds", "00:00:00.000002"),
        ("1:2:3.9999995", "01:02:04"),
    ] {
        assert_eq!(interval_text(literal), vec![Some(printed.to_string())], "{literal}");
    }
}

#[test]
fn an_interval_column_keeps_only_the_fields_its_type_names() {
    for (column, literal, printed) in [
        ("interval hour to minute", "1 day 2:03:04.5", "1 day 02:03:00"),
        ("interval second(2)", "1.987654321 seconds", "00:00:01.99"),
        ("interval(0)", "-1.5 seconds", "-00:00:02"),
        ("interval minute to second", "1:2", "00:01:02"),
        ("interval year", "1 year 13 months 40 days", "2 years"),
    ] {
        let rows = query_rows(
            &format!(
                "CREATE TABLE t (iv {column});
                 INSERT INTO t (iv) VALUES ('{literal}');
                 SELECT iv FROM t;"
            ),
            &default_opts(),
        );
        assert_eq!(rows, vec![Some(printed.to_string())], "{column} '{literal}'");
    }
}

/// PostgreSQL 18 refuses each declaration while creating the table, as
/// `NUMERIC precision 1001 must be between 1 and 1000`, `length for type
/// varchar must be at least 1` and `length for type bit must be at least 1`.
#[test]
fn a_type_modifier_postgresql_refuses_is_refused_as_no_type() {
    for column in ["NUMERIC(1001)", "VARCHAR(0)", "BIT(0)"] {
        let refusal = Pg2Sqlite::default()
            .sql(&format!("CREATE TABLE t (c {column});"))
            .expect("parse")
            .translate(&default_opts())
            .expect_err("expected a refusal")
            .to_string();
        assert!(refusal.contains(&format!("PostgreSQL has no type {column}")), "{refusal}");
    }
}

#[test]
fn an_interval_type_with_a_precision_postgresql_lacks_is_refused() {
    let refusal = interval_refusal_parserdb("interval year(2)", "1 year");
    assert!(refusal.contains("interval YEAR(2)"), "{refusal}");
}

/// PostgreSQL stores years past 9999, which the replica's four-digit text
/// cannot hold, so the refusal must name the replica rather than claim
/// PostgreSQL refuses the value.
#[test]
fn a_year_past_9999_is_refused_as_the_replica_limit() {
    for (kind, literal) in [
        ("date", "12345-06-07"),
        ("timestamp", "10000-01-01"),
        ("timestamp with time zone", "10000-01-01 00:00:00+00"),
        ("timestamp", "9999-12-31 24:00:00"),
        ("timestamp", "9999-12-31 23:59:59.9999995"),
    ] {
        let message = temporal_refusal(kind, literal);
        assert!(message.contains("years 1 to 9999"), "{kind} '{literal}': {message}");
        assert!(!message.contains("PostgreSQL refuses"), "{kind} '{literal}': {message}");
    }
}

#[test]
fn a_bound_parameter_in_a_checked_column_passes_through() {
    // The caller binds the value PostgreSQL takes, so there is no literal to
    // read and nothing to refuse.
    let statements = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE t (d date, iv interval, v double precision);
             INSERT INTO t (d, iv, v) VALUES ($1, $2, $3);",
        )
        .expect("parse")
        .translate_to_sql(&default_opts())
        .expect("translate")
        .into_vec();
    let insert = statements.last().expect("two statements");
    assert!(insert.contains("VALUES (?1, ?2, ?3)"), "{insert}");
}

#[test]
fn money_type_refusal_does_not_say_unknown() {
    let err = BothCatalogs::default()
        .sql("CREATE TABLE t (col money);")
        .expect("parse")
        .translate(&default_opts())
        .expect_err("money has no SQLite form");
    let msg = err.to_string();
    assert!(
        !msg.contains("Unknown PostgreSQL custom type"),
        "money is a known built-in, message must not say 'unknown custom type', got: {msg}"
    );
    assert!(
        msg.contains("money") || msg.contains("built-in"),
        "message must name the type or say 'built-in', got: {msg}"
    );
}

#[test]
fn jsonb_column_warns_about_string_order() {
    let ws = warnings("CREATE TABLE t (col jsonb);", &default_opts());
    let has_jsonb_warn = ws.iter().any(|w| {
        matches!(
            w,
            TranslationWarning::LossyDowngrade { construct, reason, .. }
            if construct.eq_ignore_ascii_case("jsonb")
                && reason.contains("orders strings inside a jsonb value bytewise")
        )
    });
    assert!(has_jsonb_warn, "jsonb column must emit a LossyDowngrade warning, got: {ws:?}");
}

#[test]
fn tsvector_column_warns_about_lexeme_loss() {
    let ws = warnings("CREATE TABLE t (col tsvector);", &default_opts());
    let has_ts_warn = ws.iter().any(|w| {
        matches!(
            w,
            TranslationWarning::LossyDowngrade { construct, .. }
            if construct.to_ascii_lowercase().contains("tsvector")
        )
    });
    assert!(has_ts_warn, "tsvector column must emit a LossyDowngrade warning, got: {ws:?}");
}

#[test]
fn bytea_literal_without_hex_prefix_is_refused() {
    // A raw string with no \\x prefix cannot be decoded as hex bytea.
    expect_refusal(
        "CREATE TABLE t (col bytea);
         INSERT INTO t VALUES ('ABC');",
        &default_opts(),
        "hex format",
    );
}
