use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{
    catalogs::{BothCatalogs, translate_on_server},
    postgres::ServerDatabase,
    raw_query::{self, Cell, Param},
};

const UUID_STR: &str = "550e8400-e29b-41d4-a716-446655440000";

fn opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}
fn uuid_blob_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}
fn uuid_text_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Text)
}

/// Opens a vector-enabled connection with `schema` and `seed` applied.
fn vec_setup(opt: &Pg2SqliteOptions, schema: &str, seed: &str) -> SqliteConnection {
    let stmts = translate_on_server(&format!("{schema}{seed}"), opt).expect("translate");
    let mut connection = helpers::vec_connection();
    for s in stmts.iter() {
        connection.batch_execute(&format!("{s};")).unwrap_or_else(|e| panic!("setup: {e}\n{s}"));
    }
    connection
}

/// Translates `query_sql` (the last statement after `schema_sql`) into a
/// SQLite string and returns it.
fn translate_query(schema_sql: &str, query_sql: &str, opt: &Pg2SqliteOptions) -> String {
    let full = format!("{schema_sql}\n{query_sql}");
    let stmts = BothCatalogs::default()
        .sql(&full)
        .expect("parse")
        .translate_to_sql(opt)
        .expect("translate")
        .into_vec();
    stmts.into_iter().last().expect("at least one translated statement")
}

fn translate_query_parserdb(schema_sql: &str, query_sql: &str, opt: &Pg2SqliteOptions) -> String {
    let full = format!("{schema_sql}\n{query_sql}");
    let stmts = Pg2Sqlite::default()
        .sql(&full)
        .expect("parse")
        .translate_to_sql(opt)
        .expect("translate")
        .into_vec();
    stmts.into_iter().last().expect("at least one translated statement")
}

/// Collects the first column as optional strings.
fn run_with(
    connection: &mut SqliteConnection,
    query: &str,
    params: impl IntoIterator<Item = Param>,
) -> Vec<Option<String>> {
    raw_query::query(connection, query, params)
        .unwrap()
        .into_iter()
        .map(|row| {
            match row.cell(0) {
                Cell::Null => None,
                Cell::Integer(integer) => Some(integer.to_string()),
                Cell::Real(real) => Some(real.to_string()),
                Cell::Text(_) => Some(row.get::<String>(0)),
                Cell::Blob(bytes) => {
                    Some(bytes.iter().fold(String::new(), |mut hex, byte| {
                        use core::fmt::Write as _;
                        let _ = write!(hex, "{byte:02x}");
                        hex
                    }))
                }
            }
        })
        .collect()
}

/// Applies translated SQL to a bare in-memory connection.
fn apply_sql(sql: &str, opt: &Pg2SqliteOptions) -> SqliteConnection {
    let stmts = BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(opt)
        .expect("translate")
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for s in &stmts {
        connection.batch_execute(&format!("{s};")).unwrap_or_else(|e| panic!("setup: {e}\n{s}"));
    }
    connection
}

fn apply_sql_parserdb(sql: &str, opt: &Pg2SqliteOptions) -> SqliteConnection {
    let stmts = Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(opt)
        .expect("translate")
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for s in &stmts {
        connection.batch_execute(&format!("{s};")).unwrap_or_else(|e| panic!("setup: {e}\n{s}"));
    }
    connection
}

const NUMERIC_SCHEMA: &str = "CREATE TABLE amounts (id INT PRIMARY KEY, price NUMERIC(10,2));";
const NUMERIC_SEED: &str = "INSERT INTO amounts VALUES (1, 19.99), (2, 1.50), (3, -0.05);";

#[test]
fn numeric_param_null_propagates() {
    let mut connection = apply_sql_parserdb(&format!("{NUMERIC_SCHEMA}{NUMERIC_SEED}"), &opts());
    let q = translate_query_parserdb(
        NUMERIC_SCHEMA,
        "SELECT (price > $1) AS gt FROM amounts WHERE id = 1;",
        &opts(),
    );
    let rows = run_with(&mut connection, &q, crate::params![Option::<f64>::None]);
    // CAST(ROUND(NULL*100) AS INTEGER) = NULL; 1999 > NULL = NULL in SQL.
    assert_eq!(rows, vec![None], "NULL bind → NULL comparison result");
}

#[test]
fn numeric_param_in_scale_preserving_call() {
    let mut connection = apply_sql_parserdb(&format!("{NUMERIC_SCHEMA}{NUMERIC_SEED}"), &opts());
    let q = translate_query_parserdb(
        NUMERIC_SCHEMA,
        "SELECT id FROM amounts WHERE coalesce(price, $1) > $2 ORDER BY id;",
        &opts(),
    );
    let rows = run_with(&mut connection, &q, crate::params![0.0_f64, 1.0_f64]);
    assert_eq!(rows, vec![Some("1".into()), Some("2".into())]);
}

const UUID_BLOB_SCHEMA: &str = "CREATE TABLE uids (id UUID PRIMARY KEY, label TEXT NOT NULL);";
const UUID_BLOB_SEED: &str =
    "INSERT INTO uids VALUES ('550e8400-e29b-41d4-a716-446655440000', 'alice');";

#[test]
fn uuid_blob_param_comparison_finds_row() {
    // The same comparison with a bound parameter instead of a literal.
    let mut connection =
        apply_sql_parserdb(&format!("{UUID_BLOB_SCHEMA}{UUID_BLOB_SEED}"), &uuid_blob_opts());
    let q = translate_query_parserdb(
        UUID_BLOB_SCHEMA,
        "SELECT label FROM uids WHERE id = $1;",
        &uuid_blob_opts(),
    );
    let rows = run_with(&mut connection, &q, crate::params![UUID_STR]);
    assert_eq!(rows, vec![Some("alice".into())], "parameter UUID must match the stored blob");
}

const UUID_TEXT_SCHEMA: &str = "CREATE TABLE uids_t (id UUID PRIMARY KEY, label TEXT NOT NULL);";
const UUID_TEXT_SEED: &str =
    "INSERT INTO uids_t VALUES ('550e8400-e29b-41d4-a716-446655440000', 'bob');";

#[test]
fn uuid_text_param_passthrough_finds_row() {
    // Under Text representation, the caller already binds the canonical form.
    let mut connection =
        apply_sql_parserdb(&format!("{UUID_TEXT_SCHEMA}{UUID_TEXT_SEED}"), &uuid_text_opts());
    let q = translate_query_parserdb(
        UUID_TEXT_SCHEMA,
        "SELECT label FROM uids_t WHERE id = $1;",
        &uuid_text_opts(),
    );
    let rows = run_with(&mut connection, &q, crate::params![UUID_STR]);
    assert_eq!(rows, vec![Some("bob".into())]);
}

use crate::helpers;
#[test]
fn vector_param_comparison_finds_row() {
    let opt = Pg2SqliteOptions::default();
    let schema = "CREATE EXTENSION vector; CREATE TABLE vecs (id INT PRIMARY KEY, emb vector(3));";
    let seed = "INSERT INTO vecs VALUES (1, '[1.0,2.0,3.0]');";

    let mut connection = vec_setup(&opt, schema, seed);

    let mut database = ServerDatabase::empty();
    database.connection().batch_execute(schema).expect("the server takes the schema");
    let q = Pg2Sqlite::default()
        .sql("SELECT id FROM vecs WHERE emb = $1;")
        .expect("parse")
        .translate_to_sql_with_schema(&database.catalog(["public"]), &opt)
        .expect("translate")
        .into_vec()
        .pop()
        .expect("at least one translated statement");
    // $1 carries the PostgreSQL vector text; the translator wraps it with
    // vec_f32.
    let rows = run_with(&mut connection, &q, crate::params!["[1.0,2.0,3.0]"]);
    assert_eq!(rows, vec![Some("1".into())], "vector parameter must match the stored blob");
}

#[test]
fn array_param_refused_with_message() {
    use pg2sqlite::prelude::ArrayRepresentation;
    let opt = Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json);
    let schema = "CREATE TABLE arr (id INT, tags INT[]);";
    let result = Pg2Sqlite::default()
        .sql(&format!("{schema}\nSELECT id FROM arr WHERE tags = $1;"))
        .expect("parse")
        .translate(&opt)
        .map(pg2sqlite::script::Script::into_vec);
    let err = result.expect_err("array parameter must be refused").to_string();
    assert!(err.to_lowercase().contains("array"), "error must mention array: {err}");
}

#[test]
fn numeric_col_is_distinct_from_unscaled_col() {
    let mut connection = apply_sql(&format!("{NUMERIC_SCHEMA}{NUMERIC_SEED}"), &opts());
    // price IS DISTINCT FROM id: right is a column ref — neither literal nor
    // param — so the else-branch of Branch 1 passes it through unscaled.
    let q = translate_query(
        NUMERIC_SCHEMA,
        "SELECT id FROM amounts WHERE price IS DISTINCT FROM id ORDER BY id;",
        &opts(),
    );
    // Minor-unit prices (1999, 150, -5) are all distinct from ids (1, 2, 3).
    let rows = run_with(&mut connection, &q, []);
    assert_eq!(rows, vec![Some("1".into()), Some("2".into()), Some("3".into())]);
}
