//! What the manifest says a column holds.
//!
//! The write half of the parameter contract is settled: a caller binds what
//! PostgreSQL takes and the emitted SQL converts. Reading back is the other
//! half, and the value a consumer reads is not always the value PostgreSQL
//! would have given it: a `NUMERIC` column holds minor units, a UUID column
//! holds sixteen bytes or canonical text depending on the representation, an
//! array column holds JSON text, and a vector column holds packed floats.
//! Each test decodes a stored value using only what the manifest publishes.

use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
use pg2sqlite::{
    manifest::{ColumnStorage, VectorElement},
    prelude::{ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation},
};

use crate::{
    helpers,
    helpers::{
        catalogs::{BothCatalogs, on_server, translate_on_server},
        raw_query,
    },
};

/// The storage of each column of `table`, in declaration order.
fn storage_of(pg: &str, options: &Pg2SqliteOptions) -> Vec<(String, ColumnStorage)> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translation_manifest(options)
        .expect("manifest")
        .tables
        .into_iter()
        .flat_map(|entry| entry.columns)
        .map(|column| (column.name, column.storage))
        .collect()
}

/// [`storage_of`] over the server's catalog alone.
fn storage_of_on_server(pg: &str, options: &Pg2SqliteOptions) -> Vec<(String, ColumnStorage)> {
    let batch = Pg2Sqlite::default().sql(pg).expect("parse");
    on_server(&batch, |server| server.translation_manifest(options))
        .expect("manifest")
        .tables
        .into_iter()
        .flat_map(|entry| entry.columns)
        .map(|column| (column.name, column.storage))
        .collect()
}

enum Expectation {
    Metadata(Vec<(String, ColumnStorage)>),
    Decimal(&'static str),
    Vector(&'static [f32]),
}

/// Checks column storage metadata and decodes the stored value.
fn check_column_storage(name: &str, sql: &str, options: &Pg2SqliteOptions, expected: &Expectation) {
    let on_server_alone = matches!(expected, Expectation::Vector(_));
    let storage =
        if on_server_alone { storage_of_on_server(sql, options) } else { storage_of(sql, options) };
    if let Expectation::Metadata(expected) = expected {
        assert_eq!(&storage, expected, "{name}");
        return;
    }
    let statements = if on_server_alone {
        translate_on_server(sql, options)
    } else {
        BothCatalogs::default().sql(sql).expect(name).translate(options)
    }
    .expect(name);
    let mut connection = match expected {
        Expectation::Vector(..) => helpers::vec_connection(),
        _ => SqliteConnection::establish(":memory:").expect(name),
    };
    for statement in statements.iter() {
        connection.batch_execute(&format!("{statement};")).expect(name);
    }
    match expected {
        Expectation::Decimal(expected) => {
            let stored: i64 =
                raw_query::query_value(&mut connection, "SELECT amount FROM t", []).expect(name);
            let ColumnStorage::MinorUnits { scale } =
                storage.into_iter().find(|(column, _)| column == "amount").expect(name).1
            else {
                panic!("{name} missing scale");
            };
            let divisor = 10_i64.pow(scale);
            assert_eq!(
                format!("{}.{:02}", stored / divisor, stored % divisor),
                *expected,
                "{name}"
            );
        }
        Expectation::Vector(expected_values) => {
            let ColumnStorage::Vector { dimensions, element } =
                storage.into_iter().find(|(column, _)| column == "e").expect(name).1
            else {
                panic!("{name} missing element and width");
            };
            assert_eq!((dimensions, element), (Some(3), VectorElement::Float32), "{name}");
            let stored: Vec<u8> =
                raw_query::query_value(&mut connection, "SELECT e FROM t", []).expect(name);
            let width = usize::try_from(dimensions.expect(name)).expect(name);
            assert_eq!(stored.len(), 4 * width, "{name}");
            let decoded: Vec<f32> =
                stored.as_chunks::<4>().0.iter().map(|chunk| f32::from_le_bytes(*chunk)).collect();
            assert_eq!(decoded, *expected_values, "{name}");
        }
        Expectation::Metadata(_) => unreachable!(),
    }
}

#[test]
fn column_storage_metadata_describes_values_and_decodes_encoded_storage() {
    let direct = Pg2SqliteOptions::default();
    let uuid_blob = Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob);
    let uuid_text = Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Text);
    let array = Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json);
    for (name, sql, options, expected) in [
        (
            "direct",
            "CREATE TABLE t (id int, name text, b bytea, d date);",
            &direct,
            Expectation::Metadata(
                ["id", "name", "b", "d"]
                    .map(|name| (name.to_string(), ColumnStorage::Direct))
                    .to_vec(),
            ),
        ),
        (
            "UUID blob",
            "CREATE TABLE t (id uuid);",
            &uuid_blob,
            Expectation::Metadata(vec![("id".to_string(), ColumnStorage::UuidBlob)]),
        ),
        (
            "UUID text",
            "CREATE TABLE t (id uuid);",
            &uuid_text,
            Expectation::Metadata(vec![("id".to_string(), ColumnStorage::UuidText)]),
        ),
        (
            "array",
            "CREATE TABLE t (xs int[]);",
            &array,
            Expectation::Metadata(vec![("xs".to_string(), ColumnStorage::JsonArray)]),
        ),
        (
            "decimal",
            "CREATE TABLE t (id int primary key, amount numeric(10,2));
            INSERT INTO t (id, amount) VALUES (1, 19.99);",
            &direct,
            Expectation::Decimal("19.99"),
        ),
        (
            "vector",
            "CREATE EXTENSION vector;
            CREATE TABLE t (id int primary key, e vector(3));
            INSERT INTO t (id, e) VALUES (1, '[0.5, -1.5, 2.25]');",
            &direct,
            Expectation::Vector(&[0.5, -1.5, 2.25]),
        ),
    ] {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            check_column_storage(name, sql, options, &expected);
        }))
        .expect(name);
    }
}

/// A type named `vector` is pgvector's only where the schema installs the
/// extension. Elsewhere it is the schema's own type, which has no SQLite
/// storage.
#[test]
fn a_vector_column_needs_the_schema_to_install_pgvector() {
    let table = "CREATE TABLE t (id INT PRIMARY KEY, v vector(3));";
    let options = Pg2SqliteOptions::default();

    let installed = format!("CREATE EXTENSION vector; {table}");
    assert_eq!(
        storage_of_on_server(&installed, &options).into_iter().find(|(name, _)| name == "v"),
        Some((
            "v".to_owned(),
            ColumnStorage::Vector { dimensions: Some(3), element: VectorElement::Float32 }
        ))
    );

    let error = Pg2Sqlite::default()
        .sql(table)
        .expect("parse")
        .translation_manifest(&options)
        .expect_err("a type named vector without the extension has no SQLite storage");
    assert!(error.to_string().contains("vector has no SQLite equivalent"), "got: {error}");
}
