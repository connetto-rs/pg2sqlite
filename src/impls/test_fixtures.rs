//! Fixtures shared by the `#[cfg(test)]` modules under `src/`.

#[cfg(not(feature = "std"))]
use alloc::{string::ToString, vec::Vec};

use sql_traits::structs::ParserDB;
use sqlparser::{
    ast::{Insert, Query, Select, SetExpr, Statement},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

/// The schema built from no statements.
pub(crate) fn empty_schema() -> ParserDB {
    ParserDB::from_statements(Vec::new(), "test".to_string()).unwrap()
}

/// Parses `sql` as an expression with the PostgreSQL dialect.
pub(crate) fn parse_expr(sql: &str) -> sqlparser::ast::Expr {
    Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).unwrap().parse_expr().unwrap()
}

/// Parses `sql` and requires its first statement to be a query.
pub(crate) fn parse_query(sql: &str) -> Query {
    let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
    match stmt {
        Statement::Query(query) => *query,
        other => panic!("expected query, got: {other:?}"),
    }
}

/// Parses `sql` and requires its first statement to be an `INSERT`.
pub(crate) fn parse_insert(sql: &str) -> Insert {
    let stmt = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse").remove(0);
    let Statement::Insert(insert) = stmt else {
        panic!("expected insert");
    };
    insert
}

/// The `SELECT` body of `query`, panicking when the body is not a plain select.
pub(crate) fn select_mut(query: &mut Query) -> &mut Select {
    let SetExpr::Select(select) = query.body.as_mut() else {
        panic!("expected select");
    };
    select
}
