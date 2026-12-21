//! Tests for GROUPING SETS, ROLLUP, and CUBE expansion to UNION ALL.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, QueryableByName)]
struct AggregateRow {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    region: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    product: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::BigInt>)]
    total: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, QueryableByName)]
struct RegionRow {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    region: Option<String>,
}

fn sales_fixture_sql() -> &'static str {
    "
    CREATE TABLE sales (
        id INTEGER PRIMARY KEY,
        region TEXT NOT NULL,
        product TEXT NOT NULL,
        amount INTEGER NOT NULL
    );
    "
}

fn load_sales_data(conn: &mut SqliteConnection) -> Result<(), Box<dyn std::error::Error>> {
    diesel::sql_query(
        "INSERT INTO sales (id, region, product, amount) VALUES
         (1, 'North', 'A', 10),
         (2, 'North', 'B', 20),
         (3, 'South', 'A', 30);",
    )
    .execute(conn)?;
    Ok(())
}

enum ExpectedRows {
    Aggregate(Vec<AggregateRow>),
    Region(Vec<RegionRow>),
}

/// The row of a grouping query with `region`, `product` and `total`.
fn aggregate(region: Option<&str>, product: Option<&str>, total: i64) -> AggregateRow {
    AggregateRow {
        region: region.map(str::to_owned),
        product: product.map(str::to_owned),
        total: Some(total),
    }
}

/// The rows every grouping of `sales` by region and product shares.
fn region_and_product_rows() -> Vec<AggregateRow> {
    vec![
        aggregate(Some("North"), Some("A"), 10),
        aggregate(Some("North"), Some("B"), 20),
        aggregate(Some("South"), Some("A"), 30),
        aggregate(Some("North"), None, 30),
        aggregate(Some("South"), None, 30),
    ]
}

/// Returns the expected rows for each grouping expansion.
fn grouping_expansion_cases() -> [(&'static str, ExpectedRows); 6] {
    let with_grand_total =
        || region_and_product_rows().into_iter().chain([aggregate(None, None, 60)]).collect();
    [
        (
            "SELECT region, product, SUM(amount) AS total FROM sales GROUP BY GROUPING SETS ((region, product), (region), ());",
            ExpectedRows::Aggregate(with_grand_total()),
        ),
        (
            "SELECT region, product, SUM(amount) AS total FROM sales GROUP BY ROLLUP(region, product);",
            ExpectedRows::Aggregate(with_grand_total()),
        ),
        (
            "SELECT region, product, SUM(amount) AS total FROM sales GROUP BY CUBE(region, product);",
            ExpectedRows::Aggregate(
                region_and_product_rows()
                    .into_iter()
                    .chain([
                        aggregate(None, Some("A"), 40),
                        aggregate(None, Some("B"), 20),
                        aggregate(None, None, 60),
                    ])
                    .collect(),
            ),
        ),
        (
            "SELECT region, product, SUM(amount) AS total FROM sales GROUP BY region, ROLLUP(product);",
            ExpectedRows::Aggregate(region_and_product_rows()),
        ),
        (
            "SELECT region FROM sales GROUP BY ROLLUP (region);",
            ExpectedRows::Region(vec![
                RegionRow { region: None },
                RegionRow { region: Some("North".to_string()) },
                RegionRow { region: Some("South".to_string()) },
            ]),
        ),
        (
            "SELECT region FROM sales WHERE amount > 1000 GROUP BY GROUPING SETS ((region), ());",
            ExpectedRows::Region(vec![RegionRow { region: None }]),
        ),
    ]
}

#[test]
fn grouping_expansion_preserves_sets_prefixes_subsets_and_empty_groups() {
    for (select, expected) in &mut grouping_expansion_cases() {
        let select = *select;
        let source = format!("{}\n{select}", sales_fixture_sql());
        let statements = helpers::translate_pg(&source, &Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{select} {error}"));
        let query = helpers::user_statement_of(&statements, "SELECT");
        let mut connection = helpers::apply_ddl(&statements);
        load_sales_data(&mut connection).unwrap_or_else(|error| panic!("{select} {error}"));
        match expected {
            ExpectedRows::Aggregate(expected) => {
                let mut rows = diesel::sql_query(query)
                    .load::<AggregateRow>(&mut connection)
                    .unwrap_or_else(|error| panic!("{select} {error}"));
                rows.sort();
                expected.sort();
                assert_eq!(rows.as_slice(), expected.as_slice(), "{select}");
            }
            ExpectedRows::Region(expected) => {
                let mut rows = diesel::sql_query(query)
                    .load::<RegionRow>(&mut connection)
                    .unwrap_or_else(|error| panic!("{select} {error}"));
                rows.sort();
                assert_eq!(rows.as_slice(), expected.as_slice(), "{select}");
            }
        }
    }
}

#[test]
fn grouping_rewrite_rejects_non_aggregate_non_group_projection() {
    let sql = format!(
        "{}\nSELECT region, product, amount + 1 AS weird
         FROM sales
         GROUP BY ROLLUP(region, product);",
        sales_fixture_sql()
    );

    let result = Pg2Sqlite::default()
        .sql(&sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_err(), "Expected strict error for unsupported projection shape");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("GROUPING SETS/ROLLUP/CUBE") || err.contains("aggregate"),
        "Expected strict rewrite-shape error, got: {err}"
    );
}
