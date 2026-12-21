//! Tests for forward query translation covering join types and other query
//! paths in `src/impls/translator_impls/query.rs`.

use diesel::{RunQueryDsl, SqliteConnection, prelude::*};
use pg2sqlite::{
    errors::{Error, RefusalCategory, TranslationDirection},
    options::Pg2SqliteOptions,
    prelude::{Pg2Sqlite, Translator},
};
use sql_traits::structs::ParserDB;
use sqlparser::ast::{Expr, Ident, OrderByExpr, OrderByOptions, Value, ValueWithSpan, WithFill};
use translate_helpers::translate_default as translate;

use crate::{helpers, helpers::translate as translate_helpers};

const SCHEMA: &str = "
    CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
    CREATE TABLE posts (id INT PRIMARY KEY, user_id INT, title TEXT);
    CREATE TABLE comments (id INT PRIMARY KEY, post_id INT, body TEXT);
";

#[test]
fn view_joins_preserve_kinds_and_constraints() {
    for (name, input, expected) in &[
        (
            "view_with_inner_join",
            format!(
                "{SCHEMA}
         CREATE VIEW user_posts AS
         SELECT u.name, p.title
         FROM users u INNER JOIN posts p ON u.id = p.user_id;"
            ),
            &["JOIN"][..],
        ),
        (
            "view_with_left_join",
            format!(
                "{SCHEMA}
         CREATE VIEW user_posts AS
         SELECT u.name, p.title
         FROM users u LEFT JOIN posts p ON u.id = p.user_id;"
            ),
            &["LEFT"][..],
        ),
        (
            "view_with_right_join",
            format!(
                "{SCHEMA}
         CREATE VIEW user_posts AS
         SELECT u.name, p.title
         FROM users u RIGHT JOIN posts p ON u.id = p.user_id;"
            ),
            &["RIGHT"][..],
        ),
        (
            "view_with_full_outer_join",
            format!(
                "{SCHEMA}
         CREATE VIEW user_posts AS
         SELECT u.name, p.title
         FROM users u FULL OUTER JOIN posts p ON u.id = p.user_id;"
            ),
            &["FULL", "OUTER"][..],
        ),
        (
            "view_with_cross_join",
            format!(
                "{SCHEMA}
         CREATE VIEW user_posts AS
         SELECT u.name, p.title
         FROM users u CROSS JOIN posts p;"
            ),
            &["CROSS JOIN"][..],
        ),
        (
            "view_with_natural_join",
            format!(
                "{SCHEMA}
         CREATE VIEW combo AS
         SELECT * FROM users NATURAL JOIN posts;"
            ),
            &["NATURAL"][..],
        ),
        (
            "view_with_using_join",
            "
        CREATE TABLE t1 (id INT PRIMARY KEY, name TEXT);
        CREATE TABLE t2 (id INT PRIMARY KEY, value TEXT);
        CREATE VIEW joined AS SELECT * FROM t1 JOIN t2 USING (id);
    "
            .to_owned(),
            &["USING"][..],
        ),
    ] {
        let outcome = std::panic::catch_unwind(|| {
            let output = translate(input);
            assert!(expected.iter().any(|part| output.contains(*part)), "{name} {output}");
            exec_translated(input);
        });
        if let Err(failure) = outcome {
            panic!("{name} {failure:?}");
        }
    }
}

#[test]
fn distinct_on_returns_error() {
    let sql = "
        CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
        SELECT DISTINCT ON (id) * FROM users;
    ";
    let result = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_err(), "Expected error for DISTINCT ON");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("DISTINCT ON"), "Expected DISTINCT ON error: {err}");
}

fn empty_schema() -> ParserDB {
    ParserDB::from_statements(Vec::new(), "test".to_string()).expect("schema should build")
}

#[test]
fn order_by_expr_translation_rejects_with_fill_clause() {
    let schema = empty_schema();
    let options = Pg2SqliteOptions::default();
    let order_by_expr = OrderByExpr {
        expr: Expr::Identifier(Ident::new("created_at")),
        options: OrderByOptions::default(),
        with_fill: Some(WithFill {
            from: Some(Expr::Value(ValueWithSpan::from(Value::Number("1".to_string(), false)))),
            to: None,
            step: None,
        }),
    };

    let error =
        order_by_expr.translate(&schema, &options).expect_err("WITH FILL should not be supported");
    assert!(matches!(
        error,
        Error::TranslationRefusal(refusal)
            if refusal.category() == RefusalCategory::UnsupportedSourceSyntax
                && refusal.detail() == "WITH FILL in ORDER BY"
    ));
}

/// SQLite's `USING` takes no alias, so PostgreSQL's `USING (...) AS j` is
/// refused wherever the join sits.
#[test]
fn join_using_alias_is_refused_forward() {
    for tail in [
        "SELECT j.id FROM users JOIN posts USING (id) AS j;",
        "SELECT j.id FROM users LEFT JOIN posts USING (id) AS j;",
        "SELECT name FROM users WHERE id IN \
         (SELECT j.id FROM posts JOIN comments USING (id) AS j);",
    ] {
        let error = Pg2Sqlite::default()
            .sql(&format!("{SCHEMA}\n{tail}"))
            .unwrap()
            .translate(&Pg2SqliteOptions::default())
            .expect_err(tail);
        let Error::TranslationRefusal(refusal) = error else {
            panic!("expected a refusal for {tail}: {error}");
        };
        assert_eq!(refusal.direction(), TranslationDirection::PostgreSqlToSqlite);
        assert_eq!(refusal.category(), RefusalCategory::UnrepresentableSemantics);
        assert!(refusal.detail().contains("USING (id) AS j"), "{tail}: {}", refusal.detail());
    }
}

/// SQLite rejects `USING (...) AS j`, so a SQLite input carrying it is not
/// SQLite and is refused rather than passed on to PostgreSQL.
#[test]
fn join_using_alias_is_refused_reverse() {
    let translator = Pg2Sqlite::default().sql(SCHEMA).unwrap();
    let schema = translator.build_schema().unwrap();
    let error = translator
        .reverse_sql(
            "SELECT j.id FROM users JOIN posts USING (id) AS j",
            &schema,
            &Pg2SqliteOptions::default(),
        )
        .expect_err("SQLite has no join alias");
    let Error::TranslationRefusal(refusal) = error else {
        panic!("expected a refusal: {error}");
    };
    assert_eq!(refusal.direction(), TranslationDirection::SqliteToPostgreSql);
    assert_eq!(refusal.category(), RefusalCategory::UnsupportedSourceSyntax);
    assert!(refusal.detail().contains("USING (id) AS j"), "{}", refusal.detail());
}

diesel::table! {
    /// Products table for testing qualified wildcards.
    products (id) {
        /// Product ID.
        id -> Integer,
        /// Product name.
        name -> Text,
        /// Product price.
        price -> Nullable<Double>,
    }
}

/// A product record.
#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = products)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Product {
    /// Product ID.
    id: i32,
    /// Product name.
    name: String,
    /// Product price.
    price: Option<f64>,
}

#[test]
fn test_wildcard_semantic() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE products (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            price REAL
        );
        SELECT products.* FROM products;
    ";

    let (translated, select_stmt) =
        helpers::translate::translate_default_statements_and_first_query(sql);

    // Execute DDL
    let mut connection = helpers::apply_ddl(&translated);

    // Insert test data
    diesel::insert_into(products::table)
        .values(&Product { id: 1, name: "Widget".to_string(), price: Some(9.99) })
        .execute(&mut connection)?;
    diesel::insert_into(products::table)
        .values(&Product { id: 2, name: "Gadget".to_string(), price: Some(19.99) })
        .execute(&mut connection)?;

    #[derive(diesel::QueryableByName, Debug)]
    struct ProductResult {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
        price: Option<f64>,
    }

    let results = diesel::sql_query(&select_stmt).load::<ProductResult>(&mut connection)?;

    assert_eq!(results.len(), 2, "Should have 2 products");
    assert_eq!(results[0].id, 1);
    assert_eq!(results[0].name, "Widget");
    assert!((results[0].price.unwrap() - 9.99).abs() < 0.01);
    assert_eq!(results[1].id, 2);
    assert_eq!(results[1].name, "Gadget");
    assert!((results[1].price.unwrap() - 19.99).abs() < 0.01);

    Ok(())
}

fn exec_translated(pg_sql: &str) {
    use diesel::connection::SimpleConnection;
    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    let stmts = Pg2Sqlite::default()
        .sql(pg_sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    for s in &stmts {
        conn.batch_execute(&format!("{s};"))
            .unwrap_or_else(|e| panic!("SQLite rejected translated statement: {s}\n{e}"));
    }
}
