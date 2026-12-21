//! Additional reverse-statement edge coverage.

use pg2sqlite::prelude::{Pg2SqliteOptions, ReverseTranslator};
use sql_traits::structs::ParserDB;
use sqlparser::{
    ast::{
        Function, FunctionArgumentList, FunctionArguments, Ident, ObjectName, ObjectNamePart,
        Query, SetExpr, Statement, TableObject,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
};

fn parse_statements(sql: &str) -> Vec<Statement> {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse")
}

fn parse_statement(sql: &str) -> Statement {
    parse_statements(sql).remove(0)
}

fn parse_query(sql: &str) -> Query {
    let stmt = parse_statement(sql);
    if let Statement::Query(query) = stmt {
        *query
    } else {
        panic!("expected query statement");
    }
}

fn parse_insert(sql: &str) -> sqlparser::ast::Insert {
    let stmt = parse_statement(sql);
    if let Statement::Insert(insert) = stmt {
        insert
    } else {
        panic!("expected insert statement");
    }
}

fn schema() -> ParserDB {
    ParserDB::from_statements(
        parse_statements(
            r#"
            CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, payload TEXT);
            CREATE TABLE posts(id INTEGER PRIMARY KEY, user_id INTEGER, title TEXT);
            "#,
        ),
        "test".to_string(),
    )
    .expect("schema should build")
}

fn table_function(name: &str) -> Function {
    Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    }
}

#[test]
fn reverse_statement_covers_table_function_and_query_setexpr_variants() {
    let schema = schema();
    let options = Pg2SqliteOptions::default();

    // PostgreSQL inserts into a table or a view, never into a call, so this
    // shape is refused rather than carried across as SQL the server cannot
    // parse.
    let mut insert_with_table_fn = parse_insert("INSERT INTO users(id, name) VALUES (1, 'a')");
    insert_with_table_fn.table = TableObject::TableFunction(table_function("remote_users"));
    let error = Statement::Insert(insert_with_table_fn)
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect_err("a table-function INSERT has no PostgreSQL form");
    assert!(
        error.to_string().contains("table function is not supported"),
        "the refusal names the shape, got: {error}"
    );

    let mut base_query = parse_query("SELECT 1");
    for set_expr in [
        SetExpr::Insert(parse_statement("INSERT INTO users(id, name) VALUES (1, 'a')")),
        SetExpr::Update(parse_statement("UPDATE users SET name = 'x'")),
        SetExpr::Delete(parse_statement("DELETE FROM users WHERE id = 1")),
    ] {
        *base_query.body = set_expr;
        let stmt = Statement::Query(Box::new(base_query.clone()));
        let out = stmt
            .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
            .expect("query should reverse");
        assert!(matches!(out.statement, Statement::Query(_)));
    }

    let delete_with_using =
        parse_statement("DELETE FROM users USING posts WHERE users.id = posts.user_id");
    let out = delete_with_using
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("delete using should reverse");
    assert!(matches!(out.statement, Statement::Delete(_)));

    let mut delete_with_tables = parse_statement("DELETE FROM users WHERE id = 1");
    if let Statement::Delete(delete) = &mut delete_with_tables {
        delete.tables = vec![ObjectName(vec![ObjectNamePart::Identifier(Ident::new("users"))])];
    }
    let out = delete_with_tables
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("delete tables list should reverse");
    assert!(matches!(out.statement, Statement::Delete(_)));
}
