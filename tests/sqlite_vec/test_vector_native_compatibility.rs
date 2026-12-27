//! Native vector lowering refuses the pgvector values sqlite-vec cannot store.

use diesel::{RunQueryDsl, sql_types::Binary};
use pg2sqlite::{
    errors::{Error, RefusalCategory, TranslationDirection},
    prelude::Pg2SqliteOptions,
};

use crate::{helpers, helpers::catalogs::translate_on_server};

/// Executes every emitted statement, loading rows of `T` from any query
/// statement.
fn run_emitted<T>(
    statements: &pg2sqlite::script::Script<sqlparser::ast::Statement>,
    connection: &mut diesel::sqlite::SqliteConnection,
) -> Vec<T>
where
    diesel::query_builder::SqlQuery:
        diesel::query_dsl::LoadQuery<'static, diesel::sqlite::SqliteConnection, T>,
{
    let mut rows = Vec::new();
    for statement in statements.iter() {
        // Emitted statements are dynamic SQL.
        let query = diesel::sql_query(statement.to_string());
        if matches!(statement, sqlparser::ast::Statement::Query(_)) {
            rows = query.load::<T>(connection).unwrap();
        } else {
            query.execute(connection).unwrap();
        }
    }
    rows
}

/// Asserts that `source` is refused as unrepresentable, with `reason` in the
/// refusal's detail.
fn assert_refusal(source: &str, reason: &str) {
    let error = translate_on_server(source, &Pg2SqliteOptions::default()).expect_err(source);
    let Error::TranslationRefusal(refusal) = &error else {
        panic!("unexpected refusal for {source} {error:?}");
    };
    assert_eq!(refusal.direction(), TranslationDirection::PostgreSqlToSqlite);
    assert_eq!(refusal.category(), RefusalCategory::UnrepresentableSemantics);
    assert!(refusal.detail().contains(reason), "{source}: {}", refusal.detail());
}

/// The detail every refusal of half-precision storage carries.
const HALFVEC_REFUSAL: &str = "halfvec storage is not supported by sqlite-vec";

#[test]
fn half_precision_declarations_are_typed_refusals() {
    for source in [
        "CREATE TABLE items(id INT PRIMARY KEY, h halfvec(3));",
        "CREATE TEMP TABLE items(id INT PRIMARY KEY, h halfvec(3));",
        "CREATE TABLE items(id INT PRIMARY KEY, h halfvec);",
        "CREATE TABLE items(id INT PRIMARY KEY, h \"halfvec\"(3));",
        "CREATE TABLE items(id INT PRIMARY KEY, v vector(3), h public.halfvec(3));",
        "CREATE TABLE items(id INT PRIMARY KEY); ALTER TABLE items ADD h halfvec(3);",
    ] {
        assert_refusal(&format!("CREATE EXTENSION vector; {source}"), HALFVEC_REFUSAL);
    }
    // SQLite cannot change a column's type in place, which is refused before
    // the new type is read.
    assert_refusal(
        "CREATE EXTENSION vector; CREATE TABLE items(id INT PRIMARY KEY, h vector(3));
         ALTER TABLE items ALTER COLUMN h TYPE halfvec(3);",
        "ALTER COLUMN h TYPE halfvec(3) has no SQLite equivalent",
    );
}

const SPARSEVEC_REFUSAL: &str = "sparsevec storage is not supported by sqlite-vec";

#[derive(Debug, PartialEq, diesel::QueryableByName)]
struct VectorResult {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<Binary>)]
    result: Option<Vec<u8>>,
}

/// The float32 bytes sqlite-vec stores `values` as.
fn float32_bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_le_bytes()).collect()
}

/// Stores `expression` into a `vector(dimensions)` column over a row holding
/// `[1,2,3]` and `[4,6,3]` and a row whose first vector is NULL, then reads it.
fn vector_results(expression: &str, dimensions: u32) -> Vec<VectorResult> {
    let statements = translate_on_server(
        &format!(
            "CREATE EXTENSION vector;
             CREATE TABLE pairs(id INT PRIMARY KEY, v vector(3), w vector(3), r vector({dimensions}));
             INSERT INTO pairs(id, v, w) VALUES (1, '[1,2,3]', '[4,6,3]'), (2, NULL, '[4,6,3]');
             UPDATE pairs SET r = {expression};
             SELECT id, r AS result FROM pairs ORDER BY id;"
        ),
        &Pg2SqliteOptions::default(),
    )
    .unwrap();
    let mut connection = helpers::vec_connection();
    run_emitted::<VectorResult>(&statements, &mut connection)
}

#[test]
fn vector_arithmetic_preserves_elements_order_and_nulls() {
    for (expression, dimensions, expected) in [
        ("v + w", 3, &[5.0, 8.0, 6.0][..]),
        ("v - w", 3, &[-3.0, -4.0, 0.0][..]),
        ("v + '[1,1,1]'", 3, &[2.0, 3.0, 4.0][..]),
        ("v || w", 6, &[1.0, 2.0, 3.0, 4.0, 6.0, 3.0][..]),
        ("v || '[7,8,9]'", 6, &[1.0, 2.0, 3.0, 7.0, 8.0, 9.0][..]),
    ] {
        let results =
            std::panic::catch_unwind(|| vector_results(expression, dimensions)).expect(expression);
        assert_eq!(
            results,
            [
                VectorResult { id: 1, result: Some(float32_bytes(expected)) },
                VectorResult { id: 2, result: None },
            ],
            "{expression}"
        );
    }
}

#[test]
fn vector_operators_sqlite_vec_lacks_are_refused() {
    for (source, reason) in [
        (
            "CREATE TABLE pairs(id INT PRIMARY KEY, v vector(3), w vector(3)); SELECT v * w FROM pairs;",
            "sqlite-vec has no function that does",
        ),
        ("SELECT '[1,2,3]'::halfvec(3) + '[1,2,3]'::halfvec(3);", HALFVEC_REFUSAL),
        ("SELECT '{1:1}/3'::sparsevec(3) <-> '{1:1}/3'::sparsevec(3);", SPARSEVEC_REFUSAL),
    ] {
        assert_refusal(&format!("CREATE EXTENSION vector; {source}"), reason);
    }
}

/// pgvector declares no `+` over a vector and an integer, nor over two
/// sparse vectors.
#[test]
fn vector_operators_pgvector_lacks_are_refused_by_the_server() {
    for source in [
        "CREATE TABLE pairs(id INT PRIMARY KEY, v vector(3)); SELECT v + id FROM pairs;",
        "SELECT '{1:1}/3'::sparsevec(3) + '{1:1}/3'::sparsevec(3);",
    ] {
        let source = format!("CREATE EXTENSION vector; {source}");
        let error = translate_on_server(&source, &Pg2SqliteOptions::default()).expect_err(&source);
        let Error::ServerRefusal(refusal) = &error else {
            panic!("unexpected refusal for {source} {error:?}");
        };
        assert_eq!(refusal.sqlstate().to_string(), "42883", "{source}");
    }
}

#[derive(Debug, PartialEq, diesel::QueryableByName)]
struct NullableDistance {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
    distance: Option<f64>,
}

#[test]
fn a_distance_to_a_null_vector_is_null() {
    // sqlite-vec refuses a NULL argument, where pgvector's distance operators
    // are strict and answer NULL.
    for (operator, expected) in
        [("<->", 5.0), ("<=>", 1.0 - 25.0 / (14.0_f64.sqrt() * 61.0_f64.sqrt()))]
    {
        let statements = translate_on_server(
            &format!(
                "CREATE EXTENSION vector;
                 CREATE TABLE pairs(id INT PRIMARY KEY, v vector(3), w vector(3));
                 INSERT INTO pairs VALUES (1, '[1,2,3]', '[4,6,3]'), (2, NULL, '[4,6,3]');
                 SELECT id, v {operator} w AS distance FROM pairs ORDER BY id;"
            ),
            &Pg2SqliteOptions::default(),
        )
        .unwrap();
        let mut connection = helpers::vec_connection();
        let rows = run_emitted::<NullableDistance>(&statements, &mut connection);
        assert_eq!(rows.len(), 2, "{operator}");
        assert!((rows[0].distance.unwrap() - expected).abs() < 1e-6, "{operator}: {rows:?}");
        assert_eq!(rows[1], NullableDistance { id: 2, distance: None }, "{operator}");
    }
}
