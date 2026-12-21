//! Query pagination, nested query scope and refusal contracts.

use diesel::{connection::SimpleConnection, prelude::*, sql_types::Integer};
use pg2sqlite::{
    errors::{Error, TranslationDirection},
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};
use sqlparser::ast::Statement;

diesel::table! {
    /// Ordered pagination fixtures.
    nums (n) {
        /// A distinct integer value.
        n -> Integer,
    }
}

const SCHEMA: &str = "CREATE TABLE nums (n INTEGER NOT NULL);";

#[derive(QueryableByName)]
struct Number {
    #[diesel(sql_type = Integer)]
    n: i32,
}

fn translated(source: &str) -> Result<Vec<Statement>, Error> {
    let schema = Pg2Sqlite::default().sql(SCHEMA)?.build_schema()?;
    Pg2Sqlite::default()
        .sql(source)?
        .translate_with_schema(&schema, &Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec)
}

fn query(source: &str) -> String {
    translated(source)
        .unwrap()
        .into_iter()
        .find_map(|statement| {
            match statement {
                Statement::Query(query) => Some(query.to_string()),
                _ => None,
            }
        })
        .expect("translated query")
}

fn fixture() -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    connection.batch_execute(SCHEMA).unwrap();
    let rows = [1, 2, 3, 4, 5].map(|n| nums::n.eq(n));
    diesel::insert_into(nums::table).values(&rows).execute(&mut connection).unwrap();
    connection
}

fn assert_rows(source: &str, expected: &[i32]) {
    // Translated SQL is runtime syntax under test.
    let actual = diesel::sql_query(query(source))
        .load::<Number>(&mut fixture())
        .unwrap()
        .into_iter()
        .map(|row| row.n)
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "{source}");
}

fn assert_refusal(source: &str) {
    let Error::TranslationRefusal(refusal) = translated(source).expect_err("translation refusal")
    else {
        panic!("expected a structured translation refusal");
    };
    assert_eq!(refusal.direction(), TranslationDirection::PostgreSqlToSqlite);
}

/// An aggregate keeps one row per outer row even over no input, which no
/// select per arm keeps.
#[test]
fn aggregating_lateral_is_refused() {
    assert_refusal(
        "SELECT lat.c FROM nums CROSS JOIN LATERAL \
         (SELECT count(*) AS c FROM nums below WHERE below.n < nums.n) AS lat",
    );
}

/// `INTERSECT` binds tighter than `UNION` in PostgreSQL, where SQLite reads
/// a chain of set operations left to right.
#[test]
fn intersect_on_the_right_of_a_union_binds_first() {
    assert_rows(
        "SELECT n FROM nums WHERE n = 1 UNION SELECT n FROM nums WHERE n = 2 \
         INTERSECT SELECT n FROM nums WHERE n = 2 ORDER BY n",
        &[1, 2],
    );
}

/// A union in parentheses on the right of a union keeps the duplicates the
/// outer `UNION ALL` keeps and drops those its own `UNION` drops.
#[test]
fn a_union_on_the_right_of_a_union_keeps_its_duplicates_apart() {
    assert_rows(
        "SELECT n FROM nums WHERE n = 1 UNION ALL (SELECT n FROM nums WHERE n = 1 \
         UNION SELECT n FROM nums WHERE n = 1)",
        &[1, 1],
    );
    assert_rows(
        "SELECT n FROM nums WHERE n = 1 UNION (SELECT n FROM nums WHERE n = 2 \
         UNION SELECT n FROM nums WHERE n = 1) ORDER BY n",
        &[1, 2],
    );
}

#[test]
fn implicit_fetch_quantity_selects_one_row() {
    for spelling in ["FIRST ROW", "NEXT ROW", "FIRST ROWS", "NEXT ROWS"] {
        assert_rows(&format!("SELECT n FROM nums ORDER BY n FETCH {spelling} ONLY"), &[1]);
    }
}

#[test]
fn explicit_fetch_preserves_bind_identity() {
    let source = "SELECT n FROM nums ORDER BY n OFFSET $1 ROWS FETCH FIRST $2 ROWS ONLY";
    // Translated SQL and positional parameters are runtime syntax under test.
    let actual = diesel::sql_query(query(source))
        .bind::<Integer, _>(1)
        .bind::<Integer, _>(3)
        .load::<Number>(&mut fixture())
        .unwrap()
        .into_iter()
        .map(|row| row.n)
        .collect::<Vec<_>>();
    assert_eq!(actual, [2, 3, 4]);
}

#[test]
fn tablesample_is_refused() {
    assert_refusal("SELECT n FROM nums TABLESAMPLE BERNOULLI(10)");
}

#[test]
fn compound_operand_clauses_stay_local() {
    assert_rows(
        "(SELECT n FROM nums ORDER BY n FETCH FIRST 2 ROWS ONLY) UNION ALL (SELECT n FROM nums ORDER BY n DESC OFFSET 1 ROW FETCH NEXT 2 ROWS ONLY) ORDER BY n",
        &[1, 2, 3, 4],
    );
    assert_rows(
        "SELECT n FROM nums WHERE n < 3 UNION ALL (SELECT n FROM nums ORDER BY n OFFSET 3) ORDER BY n",
        &[1, 2, 4, 5],
    );
}

#[test]
fn inherited_cte_types_shadow_schema_columns() {
    assert_rows(
        "WITH nums AS (SELECT 'abcd'::text AS n) SELECT (SELECT char_length(n) FROM nums) AS n",
        &[4],
    );
    assert_rows(
        "WITH nums AS (SELECT 'abcd'::text AS n) SELECT n FROM (SELECT char_length(n) AS n FROM nums) AS measured",
        &[4],
    );
}
