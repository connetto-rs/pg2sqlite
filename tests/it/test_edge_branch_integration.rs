//! Integration tests for edge branches across view, index, trigger, RLS,
//! function, and reverse translation modules.

use pg2sqlite::{
    errors::Error,
    options::Pg2SqliteOptions,
    prelude::{ReverseTranslator, Translator},
};
use sql_traits::structs::ParserDB;
use sqlparser::{
    ast::{
        Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments,
        Ident, ObjectName, ObjectNamePart, Statement,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
    tokenizer::Span,
};

fn parse_statements(sql: &str) -> Vec<Statement> {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse")
}

fn empty_schema() -> ParserDB {
    ParserDB::from_statements(Vec::new(), "test".to_string()).expect("schema should build")
}

/// Reverse translates `expr` with `table`'s columns in scope, which is what a
/// caller handing in a naked expression must say: a reference no relation
/// declares is refused rather than read off any table carrying the name.
fn reverse_expr_in_table(
    expr: &Expr,
    schema: &ParserDB,
    options: &Pg2SqliteOptions,
    table: &str,
) -> Result<Expr, pg2sqlite::errors::Error> {
    use sql_traits::traits::DatabaseLike;
    let relation = schema
        .table_by_target(
            sql_traits::structs::TargetName::new(table, false),
            sql_traits::structs::IdentifierCase::AsWritten,
        )
        .expect("table lookup should succeed")
        .expect("the fixture declares the table");
    let scope = sql_traits::structs::ColumnScope::for_table(
        relation,
        schema,
        sql_traits::structs::IdentifierCase::AsWritten,
    );
    let base = pg2sqlite::options::TranslationContext::new(options);
    let context = base.with_scope(&scope);
    expr.reverse_translate(schema, &context)
}

fn schema_from_sql(sql: &str) -> ParserDB {
    ParserDB::from_statements(parse_statements(sql), "test".to_string())
        .expect("schema should build from sql")
}

fn unsupported_message(err: Error) -> String {
    match err {
        Error::TranslationRefusal(refusal) => refusal.detail().to_owned(),
        other => panic!("unexpected error type: {other:?}"),
    }
}

#[test]
fn reverse_translation_covers_uncommon_function_variants() {
    let schema = empty_schema();
    let options = Pg2SqliteOptions::default();
    let make_func = |name: &str, args: Vec<FunctionArg>| -> Expr {
        Expr::Function(Function {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args,
                clauses: vec![],
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: vec![],
            parameters: FunctionArguments::None,
            uses_odbc_syntax: false,
            keep: None,
        })
    };

    let bad_instr = make_func("instr", vec![FunctionArg::Unnamed(FunctionArgExpr::Wildcard)]);
    let err = bad_instr
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("INSTR requires exactly 2 arguments"));

    let bad_vec = make_func(
        "vec_distance_l2",
        vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(Ident::new("a"))))],
    );
    let err = bad_vec
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("requires exactly 2 arguments"));

    let bad_vec_f32 = make_func(
        "vec_f32",
        vec![
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(Ident::new("a")))),
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(Ident::new("b")))),
        ],
    );
    let err = bad_vec_f32
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("vec_f32 requires exactly 1 argument"));

    let strftime_with_wildcard = make_func(
        "strftime",
        vec![
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(
                sqlparser::ast::ValueWithSpan::from(sqlparser::ast::Value::SingleQuotedString(
                    "%Y".to_string(),
                )),
            ))),
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard),
        ],
    );
    let err = strftime_with_wildcard
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("Invalid strftime arguments"));

    let datetime_prefixed_offset = make_func(
        "datetime",
        vec![
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(Ident::new("created_at")))),
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(
                sqlparser::ast::ValueWithSpan {
                    value: sqlparser::ast::Value::SingleQuotedString("utc+02:30".to_string()),
                    span: Span::empty(),
                },
            ))),
        ],
    );
    // The zone's sign depends on whether the operand carries one, so the
    // operand needs a declared type, which is what this case always modelled.
    let dated =
        schema_from_sql("CREATE TABLE events(id INTEGER PRIMARY KEY, created_at TIMESTAMP);");
    let translated = reverse_expr_in_table(&datetime_prefixed_offset, &dated, &options, "events")
        .expect("datetime timezone should reverse");
    assert!(translated.to_string().contains("AT TIME ZONE"));
}

/// Parses `sql` with `GenericDialect`, the one dialect beside Oracle that reads
/// `KEEP (DENSE_RANK FIRST | LAST ORDER BY ...)`.
fn parse_generic_expr(sql: &str) -> Expr {
    Parser::new(&sqlparser::dialect::GenericDialect {})
        .try_with_sql(sql)
        .and_then(|mut parser| parser.parse_expr())
        .expect("GenericDialect parses KEEP")
}

/// `KEEP` is Oracle's aggregate clause, which neither PostgreSQL nor SQLite
/// accepts. Only a dialect pg2sqlite does not parse with produces it, so it
/// can reach either direction only through a caller-built tree, and both
/// refuse it there.
#[test]
fn a_call_carrying_keep_is_refused_in_both_directions() {
    let schema = empty_schema();
    let options = Pg2SqliteOptions::default();
    let call = parse_generic_expr("max(1) KEEP (DENSE_RANK LAST ORDER BY 2)");

    let err = call.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("KEEP"));

    let err = call
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("KEEP"));
}
