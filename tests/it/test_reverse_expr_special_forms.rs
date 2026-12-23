//! Tests for reverse translation of special expression forms (IS DISTINCT FROM,
//! IS UNKNOWN, AT TIME ZONE, OVERLAY, ANY/ALL, SIMILAR TO, IS NORMALIZED).

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, ReverseTranslator};
use sqlparser::{
    ast::{Expr, SelectItem, SetExpr, Statement},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

fn test_schema() -> sql_traits::structs::ParserDB {
    let ddl = "CREATE TABLE t (a INT, b INT, ts TEXT, txt TEXT);";
    Pg2Sqlite::default().sql(ddl).unwrap().build_schema().unwrap()
}

fn parse_first_projection_expr(sql: &str) -> Expr {
    let mut statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap();
    let stmt = statements.remove(0);

    let Statement::Query(query) = stmt else {
        panic!("expected query");
    };
    let SetExpr::Select(select) = *query.body else {
        panic!("expected SELECT body");
    };

    match &select.projection[0] {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => expr.clone(),
        other => panic!("unexpected projection item: {other:?}"),
    }
}

fn reverse_expr(expr: &Expr) -> String {
    let options = Pg2SqliteOptions::default();
    expr.reverse_translate(&test_schema(), &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap()
        .to_string()
}

#[test]
fn reverse_special_expressions_preserve_postgresql_forms() {
    for (statement, expected) in [
        ("SELECT a IS DISTINCT FROM b FROM t;", "IS DISTINCT FROM"),
        ("SELECT (a > b) IS UNKNOWN FROM t;", "IS UNKNOWN"),
        ("SELECT ts AT TIME ZONE '+02:00' FROM t;", "AT TIME ZONE"),
        ("SELECT OVERLAY(txt PLACING 'X' FROM 2 FOR 1) FROM t;", "OVERLAY"),
        ("SELECT a > ANY(ARRAY[1, 2, 3]) FROM t;", "ANY"),
        ("SELECT a <> ALL(ARRAY[1, 2, 3]) FROM t;", "ALL"),
        ("SELECT txt SIMILAR TO '%x%' FROM t;", "SIMILAR TO"),
        ("SELECT txt IS NORMALIZED FROM t;", "IS NORMALIZED"),
    ] {
        let expression = parse_first_projection_expr(statement);
        let output = reverse_expr(&expression);
        assert!(output.contains(expected), "{statement} expected {expected}, got {output}");
        Parser::parse_sql(&PostgreSqlDialect {}, &format!("SELECT {output}"))
            .unwrap_or_else(|error| panic!("{statement} {error}"));
    }
}
