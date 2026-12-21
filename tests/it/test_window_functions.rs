//! Tests for PostgreSQL window function translations.
//!
//! Window functions in PostgreSQL (ROW_NUMBER, RANK, LAG, LEAD, etc.) are
//! supported in SQLite 3.25+ with identical syntax, so most translations
//! are pass-through. FILTER (WHERE ...) is also pass-through: SQLite 3.25
//! added native aggregate FILTER support and 3.47 is the floor.
//! IGNORE NULLS / RESPECT NULLS null treatment is refused because neither
//! engine accepts it.

#![allow(dead_code)]

use diesel::{connection::SimpleConnection, prelude::*};
use translate_helpers::translate_default_err as translate_err;

use crate::{helpers, helpers::translate as translate_helpers};

/// Applies every non-query statement on a bare in-memory SQLite connection.
///
/// # Panics
///
/// Panics when the connection cannot be opened or a statement is rejected.
fn apply_bare_ddl(stmts: &[String]) -> SqliteConnection {
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    let ddl = stmts
        .iter()
        .filter(|s| !s.to_ascii_uppercase().trim_start().starts_with("SELECT"))
        .map(|s| format!("{s};"))
        .collect::<Vec<_>>()
        .join("\n");
    connection.batch_execute(&ddl).unwrap();
    connection
}

diesel::table! {
    /// Test table for items (used in ROW_NUMBER and NTILE tests).
    /// Different tests create this table with different columns.
    items (id) {
        /// Item ID.
        id -> Integer,
        /// Item name (nullable - not present in all tests).
        name -> Nullable<Text>,
        /// Item value (nullable - not present in all tests).
        value -> Nullable<Integer>,
    }
}

diesel::table! {
    /// Test table for employees (used in RANK tests).
    employees (id) {
        /// Employee ID.
        id -> Integer,
        /// Department.
        dept -> Text,
        /// Employee salary.
        salary -> Integer,
    }
}

diesel::table! {
    /// Test table for scores (used in DENSE_RANK tests).
    scores (id) {
        /// Score ID.
        id -> Integer,
        /// Score value.
        score -> Integer,
    }
}

diesel::table! {
    /// Test table for time series (used in LAG/LEAD tests).
    time_series (id) {
        /// Time series ID.
        id -> Integer,
        /// Time series value.
        value -> Integer,
    }
}

diesel::table! {

    /// Test table for rankings (used in NTH_VALUE tests).
    rankings (id) {
        /// Ranking ID.
        id -> Integer,
        /// Ranking value.
        value -> Integer,

    }
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = items)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Item {
    /// Item ID.
    id: i32,
    /// Item name.
    name: Option<String>,
    /// Item value.
    value: Option<i32>,
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = employees)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Employee {
    /// Employee ID.
    id: i32,
    /// Department.
    dept: String,
    /// Employee salary.
    salary: i32,
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = scores)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Score {
    /// Score ID.
    id: i32,
    /// Score value.
    score: i32,
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = time_series)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct TimeSeries {
    /// Time series ID.
    id: i32,
    /// Time series value.
    value: i32,
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = rankings)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Ranking {
    /// Ranking ID.
    id: i32,
    /// Ranking value.
    value: i32,
}

#[test]
fn test_filter_clause_to_case() {
    // Stale-pin update: transform_filter_to_case was removed (R2-7). SQLite
    // 3.25 added native FILTER (WHERE ...) support; 3.47 is our floor so the
    // translator passes the clause through unchanged.
    let sql = "
        CREATE TABLE data (
            id SERIAL PRIMARY KEY,
            status TEXT NOT NULL,
            value INTEGER NOT NULL
        );
        SELECT COUNT(*) FILTER (WHERE status = 'active') OVER () AS active_count FROM data;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Emission shape: native FILTER kept, no CASE WHEN lowering.
    let lower = select_stmt.to_lowercase();
    assert!(lower.contains("filter"), "FILTER must be kept natively: {select_stmt}");
    assert!(!lower.contains("case when"), "CASE WHEN lowering must not happen: {select_stmt}");

    // Value check: 3 rows, 2 active -> window reports active_count = 2 for
    // every row.
    let mut conn = apply_bare_ddl(&translated);
    conn.batch_execute(
        "INSERT INTO data (status, value) VALUES ('active', 1), ('active', 2), ('inactive', 3);",
    )
    .unwrap();
    let counts: Vec<i64> = crate::helpers::raw_query::query(&mut conn, &select_stmt, [])
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(counts, vec![2, 2, 2], "window FILTER must count only active rows: {counts:?}");
}

#[test]
fn window_values_preserve_neighbors_and_absolute_positions() {
    let scenarios: &[Scenario] = &[
        ("test_lag_lead_semantic", "
        CREATE TABLE time_series (
            id SERIAL PRIMARY KEY,
            value INTEGER NOT NULL
        );
        SELECT id, value,
               LAG(value, 1) OVER (ORDER BY id) as prev_value,
               LEAD(value, 1) OVER (ORDER BY id) as next_value
        FROM time_series;
    ", |connection, select_statement, name| {

            diesel::insert_into(time_series::table)
                .values(&TimeSeries { id: 1, value: 10 })
                .execute(&mut *connection)?;
            diesel::insert_into(time_series::table)
                .values(&TimeSeries { id: 2, value: 20 })
                .execute(&mut *connection)?;
            diesel::insert_into(time_series::table)
                .values(&TimeSeries { id: 3, value: 30 })
                .execute(&mut *connection)?;

            #[derive(QueryableByName, Debug)]
            struct ValueWithLagLead {
                #[diesel(sql_type = diesel::sql_types::Integer)]
                id: i32,
                #[diesel(sql_type = diesel::sql_types::Integer)]
                value: i32,
                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
                prev_value: Option<i32>,
                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
                next_value: Option<i32>,
            }

            let results = diesel::sql_query(select_statement).load::<ValueWithLagLead>(&mut *connection)?;

            assert_eq!(results.len(), 3, "{name}");

            assert_eq!(results[0].value, 10, "{name}");
            assert_eq!(results[0].prev_value, None, "{name}");
            assert_eq!(results[0].next_value, Some(20), "{name}");

            assert_eq!(results[1].value, 20, "{name}");
            assert_eq!(results[1].prev_value, Some(10), "{name}");
            assert_eq!(results[1].next_value, Some(30), "{name}");

            assert_eq!(results[2].value, 30, "{name}");
            assert_eq!(results[2].prev_value, Some(20), "{name}");
            assert_eq!(results[2].next_value, None, "{name}");

            Ok(())
        }),
        ("test_nth_value_semantic", "
        CREATE TABLE rankings (
            id SERIAL PRIMARY KEY,
            value INTEGER NOT NULL
        );
        SELECT id, value,
               NTH_VALUE(value, 2) OVER (ORDER BY value DESC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) as second_highest
        FROM rankings;
    ", |connection, select_statement, name| {
            diesel::insert_into(rankings::table)
                    .values(&Ranking { id: 1, value: 100 })
                    .execute(&mut *connection)?;
                diesel::insert_into(rankings::table)
                    .values(&Ranking { id: 2, value: 80 })
                    .execute(&mut *connection)?;
                diesel::insert_into(rankings::table)
                    .values(&Ranking { id: 3, value: 60 })
                    .execute(&mut *connection)?;

                #[derive(QueryableByName, Debug)]
                struct RankingWithNth {
                    #[diesel(sql_type = diesel::sql_types::Integer)]
                    value: i32,
                    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
                    second_highest: Option<i32>,
                }

                let results = diesel::sql_query(select_statement).load::<RankingWithNth>(&mut *connection)?;

                assert_eq!(results.len(), 3, "{name}");

                for row in &results {
                    assert_eq!(row.second_highest, Some(80), "{name} second highest should be 80");
                }

                Ok(())
        }),
    ];
    run_scenarios(scenarios);
}

/// A named PostgreSQL script and the check its first query's rows must pass.
type Scenario =
    (&'static str, &'static str, fn(&mut SqliteConnection, &str, &str) -> QueryResult<()>);

/// Translate each scenario's script, apply it, and run its check on the
/// translated first query.
fn run_scenarios(scenarios: &[Scenario]) {
    for (name, script, check) in scenarios {
        let (translated, select_statement) =
            helpers::translate::translate_default_statements_and_first_query(script);
        let mut connection = helpers::apply_ddl(&translated);
        check(&mut connection, &select_statement, name)
            .unwrap_or_else(|error| panic!("{name} {error}"));
    }
}

const RANKING_SCENARIOS: &[Scenario] = &[
    (
        "test_rank_partition_semantic",
        "
        CREATE TABLE employees (
            id SERIAL PRIMARY KEY,
            dept TEXT NOT NULL,
            salary INTEGER NOT NULL
        );
        SELECT id, dept, salary,
               RANK() OVER (PARTITION BY dept ORDER BY salary DESC) as dept_rank
        FROM employees;
    ",
        |connection, select_statement, name| {
            diesel::insert_into(employees::table)
                .values(&Employee { id: 1, dept: "eng".to_string(), salary: 100_000 })
                .execute(&mut *connection)?;
            diesel::insert_into(employees::table)
                .values(&Employee { id: 2, dept: "eng".to_string(), salary: 80_000 })
                .execute(&mut *connection)?;
            diesel::insert_into(employees::table)
                .values(&Employee { id: 3, dept: "sales".to_string(), salary: 90_000 })
                .execute(&mut *connection)?;
            diesel::insert_into(employees::table)
                .values(&Employee { id: 4, dept: "sales".to_string(), salary: 90_000 })
                .execute(&mut *connection)?;
            diesel::insert_into(employees::table)
                .values(&Employee { id: 5, dept: "sales".to_string(), salary: 70_000 })
                .execute(&mut *connection)?;

            #[derive(QueryableByName, Debug)]
            struct EmpWithRank {
                #[diesel(sql_type = diesel::sql_types::Integer)]
                id: i32,
                #[diesel(sql_type = diesel::sql_types::Text)]
                dept: String,
                #[diesel(sql_type = diesel::sql_types::Integer)]
                salary: i32,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                dept_rank: i64,
            }

            let results =
                diesel::sql_query(select_statement).load::<EmpWithRank>(&mut *connection)?;

            assert_eq!(results.len(), 5, "{name}");

            let engineering: Vec<_> =
                results.iter().filter(|employee| employee.dept == "eng").collect();
            assert_eq!(engineering.len(), 2, "{name}");

            assert!(
                engineering
                    .iter()
                    .any(|employee| employee.salary == 100_000 && employee.dept_rank == 1),
                "{name}"
            );
            assert!(
                engineering
                    .iter()
                    .any(|employee| employee.salary == 80_000 && employee.dept_rank == 2),
                "{name}"
            );

            let sales: Vec<_> =
                results.iter().filter(|employee| employee.dept == "sales").collect();
            assert_eq!(sales.len(), 3, "{name}");
            let first_rank_sales: Vec<_> =
                sales.iter().filter(|employee| employee.dept_rank == 1).collect();
            assert_eq!(first_rank_sales.len(), 2, "{name}");

            assert!(
                sales.iter().any(|employee| employee.salary == 70_000 && employee.dept_rank == 3),
                "{name}"
            );

            Ok(())
        },
    ),
    (
        "test_row_number_semantic",
        "
        CREATE TABLE items (
            id SERIAL PRIMARY KEY,
            name TEXT NOT NULL
        );
        SELECT name, ROW_NUMBER() OVER (ORDER BY id) as row_num FROM items;
    ",
        |connection, select_statement, name| {
            diesel::insert_into(items::table)
                .values(&Item { id: 1, name: Some("apple".to_string()), value: None })
                .execute(&mut *connection)?;
            diesel::insert_into(items::table)
                .values(&Item { id: 2, name: Some("banana".to_string()), value: None })
                .execute(&mut *connection)?;
            diesel::insert_into(items::table)
                .values(&Item { id: 3, name: Some("cherry".to_string()), value: None })
                .execute(&mut *connection)?;

            #[derive(QueryableByName, Debug)]
            struct ItemWithRow {
                #[diesel(sql_type = diesel::sql_types::Text)]
                name: String,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                row_num: i64,
            }

            let results =
                diesel::sql_query(select_statement).load::<ItemWithRow>(&mut *connection)?;

            assert_eq!(results.len(), 3, "{name}");
            assert_eq!(results[0].row_num, 1, "{name}");
            assert_eq!(results[1].row_num, 2, "{name}");
            assert_eq!(results[2].row_num, 3, "{name}");

            Ok(())
        },
    ),
    (
        "test_dense_rank_semantic",
        "
        CREATE TABLE scores (
            id SERIAL PRIMARY KEY,
            score INTEGER NOT NULL
        );
        SELECT id, score, DENSE_RANK() OVER (ORDER BY score DESC) as drank FROM scores;
    ",
        |connection, select_statement, name| {
            diesel::insert_into(scores::table)
                .values(&Score { id: 1, score: 100 })
                .execute(&mut *connection)?;
            diesel::insert_into(scores::table)
                .values(&Score { id: 2, score: 90 })
                .execute(&mut *connection)?;
            diesel::insert_into(scores::table)
                .values(&Score { id: 3, score: 90 })
                .execute(&mut *connection)?;
            diesel::insert_into(scores::table)
                .values(&Score { id: 4, score: 80 })
                .execute(&mut *connection)?;

            #[derive(QueryableByName, Debug)]
            struct ScoreWithRank {
                #[diesel(sql_type = diesel::sql_types::Integer)]
                score: i32,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                drank: i64,
            }

            let results =
                diesel::sql_query(select_statement).load::<ScoreWithRank>(&mut *connection)?;

            assert_eq!(results.len(), 4, "{name}");

            assert!(results.iter().any(|row| row.score == 100 && row.drank == 1), "{name}");
            let second_rank: Vec<_> = results.iter().filter(|row| row.drank == 2).collect();
            assert_eq!(second_rank.len(), 2, "{name}");
            assert!(results.iter().any(|row| row.score == 80 && row.drank == 3), "{name}");

            Ok(())
        },
    ),
    (
        "test_ntile_semantic",
        "
        CREATE TABLE items (
            id SERIAL PRIMARY KEY,
            value INTEGER NOT NULL
        );
        SELECT id, value, NTILE(3) OVER (ORDER BY value) as bucket FROM items;
    ",
        |connection, select_statement, name| {
            for identifier in 1..=9 {
                diesel::insert_into(items::table)
                    .values(&Item { id: identifier, name: None, value: Some(identifier) })
                    .execute(&mut *connection)?;
            }

            #[derive(QueryableByName, Debug)]
            struct ItemWithBucket {
                #[diesel(sql_type = diesel::sql_types::Integer)]
                value: i32,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                bucket: i64,
            }

            let results =
                diesel::sql_query(select_statement).load::<ItemWithBucket>(&mut *connection)?;

            assert_eq!(results.len(), 9, "{name}");

            let first_bucket: Vec<_> = results.iter().filter(|row| row.bucket == 1).collect();
            let second_bucket: Vec<_> = results.iter().filter(|row| row.bucket == 2).collect();
            let third_bucket: Vec<_> = results.iter().filter(|row| row.bucket == 3).collect();
            assert_eq!(first_bucket.len(), 3, "{name}");
            assert_eq!(second_bucket.len(), 3, "{name}");
            assert_eq!(third_bucket.len(), 3, "{name}");

            Ok(())
        },
    ),
];

#[test]
fn window_rankings_preserve_partitions_gaps_and_buckets() {
    run_scenarios(RANKING_SCENARIOS);
}

/// `IGNORE NULLS` and `RESPECT NULLS` are the SQL standard's null treatment
/// for window functions, and neither engine implements them. PostgreSQL 17.3
/// answers `syntax error at or near "NULLS"`, and so does SQLite 3.51.1.
///
/// `sqlparser` parses the clause for every dialect, with no gate on
/// `PostgreSqlDialect`, so it reaches the translator on a name like `lag` that
/// SQLite does provide. Passing the function through then carries the clause
/// into the output and emits SQL SQLite refuses, which is why this is refused
/// here rather than left to the engine.
#[test]
fn window_null_treatment_is_refused() {
    for function in ["lag(a)", "lead(a)", "first_value(a)", "last_value(a)", "nth_value(a, 2)"] {
        for clause in ["IGNORE NULLS", "RESPECT NULLS"] {
            let err = translate_err(&format!(
                "CREATE TABLE t (a INTEGER, b INTEGER); \
                 SELECT {function} {clause} OVER (ORDER BY b) FROM t;"
            ));
            assert!(
                err.contains("NULLS"),
                "the refusal for {function} {clause} should name the clause, got: {err}"
            );
        }
    }
}

/// Each frame exclusion keeps PostgreSQL's results over rows with ties. The
/// expected values are PostgreSQL 16's for the same rows.
#[test]
fn frame_exclusions_keep_postgresql_results() {
    let sql = "
        CREATE TABLE w (id INT PRIMARY KEY, n INT NOT NULL);
        SELECT id,
               sum(n) OVER (ORDER BY n, id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) AS current_row,
               sum(n) OVER (ORDER BY n GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE TIES) AS ties,
               sum(n) OVER (ORDER BY n RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE GROUP) AS grp,
               sum(n) OVER (ORDER BY n, id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE NO OTHERS) AS no_others
        FROM w ORDER BY id;
    ";
    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);
    let mut connection = apply_bare_ddl(&translated);
    connection
        .batch_execute(
            "INSERT INTO w (id, n) VALUES (1, 1), (2, 2), (3, 2), (4, 3), (5, 3), (6, 5);",
        )
        .expect("insert the rows");
    let rows: Vec<[Option<i64>; 5]> =
        crate::helpers::raw_query::query(&mut connection, &select_stmt, [])
            .expect("run the query")
            .into_iter()
            .map(|row| [row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)])
            .collect();
    assert_eq!(
        rows,
        [
            [Some(1), Some(2), Some(1), Some(4), Some(1)],
            [Some(2), Some(3), Some(3), Some(7), Some(3)],
            [Some(3), Some(5), Some(3), Some(7), Some(5)],
            [Some(4), Some(5), Some(7), Some(4), Some(8)],
            [Some(5), Some(8), Some(7), Some(4), Some(11)],
            [Some(6), Some(3), Some(11), None, Some(16)],
        ],
        "{select_stmt}"
    );
}
