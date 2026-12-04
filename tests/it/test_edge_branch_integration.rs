//! Integration tests for edge branches across view, index, trigger, RLS,
//! function, and reverse translation modules.

use pg2sqlite::{
    errors::Error,
    options::Pg2SqliteOptions,
    prelude::{ReverseTranslator, Translator},
    traits::Schema as _,
};
use sql_traits::structs::ParserDB;
use sqlparser::{
    ast::{
        ConditionalStatements, ConstraintCharacteristics, CreateFunctionBody, CreateIndex,
        CreateTableOptions, CreateTrigger, CreateView, Expr, Function, FunctionArg,
        FunctionArgExpr, FunctionArgOperator, FunctionArgumentList, FunctionArguments, Ident,
        ObjectName, ObjectNamePart, Query, SetExpr, SqlOption, Statement, TableObject,
        TriggerExecBodyType,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
    tokenizer::Span,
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
        panic!("expected INSERT statement");
    }
}

fn parse_expr(sql: &str) -> Expr {
    Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).unwrap().parse_expr().unwrap()
}

fn parse_create_view(sql: &str) -> CreateView {
    let stmt = parse_statement(sql);
    if let Statement::CreateView(view) = stmt {
        view
    } else {
        panic!("expected CREATE VIEW");
    }
}

fn parse_create_index(sql: &str) -> CreateIndex {
    let stmt = parse_statement(sql);
    if let Statement::CreateIndex(index) = stmt {
        index
    } else {
        panic!("expected CREATE INDEX");
    }
}

fn parse_create_trigger(sql: &str) -> CreateTrigger {
    let stmt = parse_statement(sql);
    if let Statement::CreateTrigger(trigger) = stmt {
        trigger
    } else {
        panic!("expected CREATE TRIGGER");
    }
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

/// Translates a whole script and answers the last emitted statement, which is
/// how a query supplies the relations its column references resolve against.
fn translate_script(pg: &str, options: &Pg2SqliteOptions) -> String {
    pg2sqlite::prelude::Pg2Sqlite::default()
        .sql(pg)
        .expect("the script parses")
        .translate_to_sql(options)
        .expect("the script translates")
        .into_vec()
        .pop()
        .expect("the script emits a statement")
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
fn create_view_translation_rejects_additional_unsupported_variants() {
    let schema = empty_schema();
    let options = Pg2SqliteOptions::default();
    let base = parse_create_view("CREATE VIEW v AS SELECT 1");

    let mut or_alter = base.clone();
    or_alter.or_alter = true;
    assert!(
        unsupported_message(or_alter.translate(&schema, &options).unwrap_err())
            .contains("CREATE OR ALTER VIEW")
    );

    let mut secure = base.clone();
    secure.secure = true;
    assert!(
        unsupported_message(secure.translate(&schema, &options).unwrap_err())
            .contains("SECURE VIEW")
    );

    let mut with_options = base.clone();
    with_options.options = CreateTableOptions::With(vec![SqlOption::Ident(ObjectName(vec![
        ObjectNamePart::Identifier(Ident::new("dummy")),
    ]))]);
    assert!(
        unsupported_message(with_options.translate(&schema, &options).unwrap_err())
            .contains("VIEW options")
    );

    let mut cluster_by = base.clone();
    cluster_by.cluster_by = vec![Ident::new("id")];
    assert!(
        unsupported_message(cluster_by.translate(&schema, &options).unwrap_err())
            .contains("CLUSTER BY")
    );

    let mut to_clause = base.clone();
    to_clause.to = Some(ObjectName(vec![ObjectNamePart::Identifier(Ident::new("sink"))]));
    assert!(
        unsupported_message(to_clause.translate(&schema, &options).unwrap_err())
            .contains("TO clause")
    );

    let mut no_schema_binding = base;
    no_schema_binding.with_no_schema_binding = true;
    assert!(
        unsupported_message(no_schema_binding.translate(&schema, &options).unwrap_err())
            .contains("WITH NO SCHEMA BINDING")
    );
}

/// The translator refuses MySQL's `ALTER VIEW ... AS` on its own as well, for
/// a caller that translates a statement without the pipeline's early refusal.
#[test]
fn alter_view_as_statement_is_refused_by_the_translator() {
    let statement = parse_statement("ALTER VIEW v AS SELECT 1");
    let message = unsupported_message(
        statement.translate(&empty_schema(), &Pg2SqliteOptions::default()).unwrap_err(),
    );
    assert!(message.contains("CREATE OR REPLACE VIEW"), "{message}");
}

#[test]
fn create_index_translation_covers_gin_error_branches() {
    let schema = schema_from_sql(
        r#"
        CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT, body TEXT);
        "#,
    );
    let options = Pg2SqliteOptions::default();

    let unsupported_expr = parse_create_index("CREATE INDEX idx_bad ON docs USING GIN (title)");
    let err = unsupported_expr.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("Only to_tsvector()"));

    let no_columns = parse_create_index(
        "CREATE INDEX idx_empty ON docs USING GIN (to_tsvector('english', 'literal'))",
    );
    let err = no_columns.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("Only to_tsvector()"));

    let mut empty_columns =
        parse_create_index("CREATE INDEX idx_no_cols ON docs USING GIN (to_tsvector(title))");
    empty_columns.columns.clear();
    let err = empty_columns.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("must reference at least one column"));

    let missing_table = parse_create_index(
        "CREATE INDEX idx_missing ON missing_docs USING GIN (to_tsvector(title))",
    );
    let err = missing_table.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("Could not find table"));
}

#[test]
fn create_index_translation_covers_nested_function_extraction_paths() {
    let schema =
        schema_from_sql("CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT, body TEXT);");
    let options = Pg2SqliteOptions::default();

    let nested = parse_create_index(
        "CREATE INDEX idx_nested ON docs USING GIN (to_tsvector(lower(title) || body))",
    );
    let statements = nested.translate(&schema, &options).expect("fts index should translate");
    assert!(
        statements.iter().any(|s| matches!(s, Statement::CreateVirtualTable { .. })),
        "expected FTS5 virtual table"
    );
    assert!(
        statements.iter().any(|s| matches!(s, Statement::CreateTrigger { .. })),
        "expected FTS5 sync triggers"
    );

    let mut none_args =
        parse_create_index("CREATE INDEX idx_none ON docs USING GIN (to_tsvector(title))");
    if let Expr::Function(func) = &mut none_args.columns[0].column.expr {
        func.args = FunctionArguments::None;
    }
    let err = none_args.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("Only to_tsvector()"));
}

#[test]
fn create_trigger_translation_rejects_unsupported_shapes_and_handles_missing_function_body() {
    let schema = schema_from_sql(
        r#"
        CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
        CREATE FUNCTION trigger_fn() RETURNS TRIGGER AS $$
        BEGIN
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        "#,
    );
    let schema_without_fn =
        schema_from_sql("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);");
    let options = Pg2SqliteOptions::default();
    let base = parse_create_trigger(
        "CREATE TRIGGER trg AFTER INSERT ON users FOR EACH ROW EXECUTE FUNCTION trigger_fn()",
    );

    let ok = base.translate(&schema, &options).expect("translation should succeed");
    assert!(!ok.is_empty(), "expected at least one translated trigger");

    let mut with_drop = base.clone();
    with_drop.or_replace = true;
    let translated = with_drop.translate(&schema, &options).expect("translation should succeed");
    assert!(
        translated.iter().any(|(drop, _)| drop.is_some()),
        "expected at least one DROP TRIGGER emitted for OR REPLACE"
    );

    let missing_body_err =
        base.translate(&schema_without_fn, &options).expect_err("missing function body must error");
    assert!(missing_body_err.to_string().contains("Trigger function"));

    let mut has_statements = base.clone();
    has_statements.statements =
        Some(ConditionalStatements::Sequence { statements: vec![parse_statement("SELECT 1")] });
    assert!(
        unsupported_message(has_statements.translate(&schema, &options).unwrap_err())
            .contains("Triggers with statements")
    );

    let mut no_exec_body = base.clone();
    no_exec_body.exec_body = None;
    assert!(
        unsupported_message(no_exec_body.translate(&schema, &options).unwrap_err())
            .contains("without an execution body")
    );

    let mut procedure = base.clone();
    procedure.exec_body.as_mut().expect("exec body").exec_type = TriggerExecBodyType::Procedure;
    assert!(
        unsupported_message(procedure.translate(&schema, &options).unwrap_err())
            .contains("Procedure")
    );

    let mut or_alter = base.clone();
    or_alter.or_alter = true;
    assert!(
        unsupported_message(or_alter.translate(&schema, &options).unwrap_err())
            .contains("OR ALTER")
    );

    let mut with_characteristics = base;
    with_characteristics.characteristics = Some(ConstraintCharacteristics::default());
    assert!(
        unsupported_message(with_characteristics.translate(&schema, &options).unwrap_err())
            .contains("characteristics")
    );
}

#[test]
fn schema_trigger_function_body_covers_missing_and_error_paths() {
    let function_name =
        |value: &str| sqlparser::ast::ObjectName::from(vec![Ident::new(value.to_owned())]);
    let missing = empty_schema();
    assert!(
        missing
            .trigger_function_body(&function_name("does_not_exist"))
            .expect("lookup should succeed")
            .is_none()
    );

    let mut no_body_stmt = parse_statement(
        "CREATE FUNCTION no_body() RETURNS TRIGGER AS $$ BEGIN RETURN NEW; END; $$ LANGUAGE plpgsql;",
    );
    if let Statement::CreateFunction(func) = &mut no_body_stmt {
        func.function_body = Some(CreateFunctionBody::AsAfterOptions(Expr::Identifier(
            Ident::new("body_placeholder"),
        )));
    }
    let no_body_schema = ParserDB::from_statements(vec![no_body_stmt], "test".to_string())
        .expect("schema should build");
    assert!(
        no_body_schema
            .trigger_function_body(&function_name("no_body"))
            .expect("lookup should succeed")
            .is_none()
    );
}

#[test]
fn reverse_translation_covers_uncommon_query_variants() {
    let schema = empty_schema();
    let options = Pg2SqliteOptions::default();

    let mut all_query = parse_query("SELECT ALL 1");
    if let SetExpr::Select(select) = all_query.body.as_mut() {
        select.distinct = Some(sqlparser::ast::Distinct::All);
        select.group_by = sqlparser::ast::GroupByExpr::All(vec![]);
        select.named_window = vec![sqlparser::ast::NamedWindowDefinition(
            Ident::new("w2"),
            sqlparser::ast::NamedWindowExpr::NamedWindow(Ident::new("w1")),
        )];
    }
    all_query.order_by = Some(sqlparser::ast::OrderBy {
        kind: sqlparser::ast::OrderByKind::All(sqlparser::ast::OrderByOptions {
            sort: Some(sqlparser::ast::OrderBySort::Asc),
            nulls_first: Some(false),
        }),
        interpolate: None,
        siblings: false,
    });
    let translated_query = all_query
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("reverse query");
    assert!(translated_query.order_by.is_some());

    let set_operation = SetExpr::SetOperation {
        op: sqlparser::ast::SetOperator::Union,
        set_quantifier: sqlparser::ast::SetQuantifier::All,
        left: Box::new(SetExpr::Query(Box::new(parse_query("SELECT 1")))),
        right: Box::new(SetExpr::Values(sqlparser::ast::Values {
            explicit_row: false,
            rows: vec![sqlparser::ast::Parens {
                opening_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                content: vec![Expr::Value(sqlparser::ast::ValueWithSpan::from(
                    sqlparser::ast::Value::Number("1".to_string(), false),
                ))],
                closing_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
            }],
            value_keyword: false,
        })),
    };
    let _ = set_operation
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("reverse set operation");

    let passthroughs: Vec<SetExpr> = vec![
        SetExpr::Insert(parse_statement("INSERT INTO t VALUES (1)")),
        SetExpr::Update(parse_statement("UPDATE t SET c = 1")),
        SetExpr::Delete(parse_statement("DELETE FROM t")),
        SetExpr::Merge(parse_statement(
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET c = 1",
        )),
        SetExpr::Table(Box::new(sqlparser::ast::Table {
            table_name: Some(sqlparser::ast::Ident::new("t")),
            schema_name: None,
        })),
    ];
    for passthrough in passthroughs {
        let out = passthrough
            .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
            .expect("reverse set expr");
        assert_eq!(out, passthrough);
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

#[test]
fn forward_expr_translation_covers_remaining_fts_extract_and_timezone_paths() {
    let schema = schema_from_sql(
        r#"
        CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT, body TEXT, created_at TEXT);
        CREATE TABLE composite_docs(
            id INTEGER,
            tenant_id INTEGER,
            title TEXT,
            PRIMARY KEY(id, tenant_id)
        );
        "#,
    );
    let empty = empty_schema();
    let options = Pg2SqliteOptions::default();

    let no_columns = parse_expr("to_tsvector('english', 'literal') @@ to_tsquery('hello & world')");
    let err = no_columns.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("Could not determine table name"));

    let missing_table = parse_expr("to_tsvector(title) @@ to_tsquery('hello')");
    let err = missing_table.translate(&empty, &options).unwrap_err();
    assert!(unsupported_message(err).contains("Could not determine table name"));

    // GIN index declared but tsquery argument is a non-literal expression: gate
    // passes, the literal-argument check fires.
    let tsquery_not_literal_err = pg2sqlite::prelude::Pg2Sqlite::default()
        .sql(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT); \
             CREATE INDEX docs_fts ON docs USING GIN (to_tsvector('english', title)); \
             SELECT id FROM docs WHERE to_tsvector('english', title) @@ to_tsquery(title);",
        )
        .expect("parse")
        .translate(&options)
        .unwrap_err();
    let tsquery_err_msg = unsupported_message(tsquery_not_literal_err);
    assert!(tsquery_err_msg.contains("to_tsquery"), "unexpected error: {tsquery_err_msg}");

    // A naked expression has no active relation scope, so it must refuse
    // instead of selecting the first schema table with a matching column.
    let no_index_schema = schema_from_sql("CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT);");
    let no_index = parse_expr("to_tsvector(title) @@ to_tsquery('hello')");
    let err = no_index.translate(&no_index_schema, &options).unwrap_err();
    assert!(
        unsupported_message(err).contains("Could not determine table name"),
        "an unscoped expression must not guess a table"
    );

    let extract_epoch = parse_expr("EXTRACT(EPOCH FROM created_at)");
    let translated_epoch =
        extract_epoch.translate(&schema, &options).expect("EXTRACT(EPOCH) should now be supported");
    assert!(
        translated_epoch.to_string().contains("unixepoch(created_at, 'subsec')"),
        "EXTRACT(EPOCH) should keep the fraction, got: {translated_epoch}"
    );

    // `created_at` is declared TEXT here, so the cast is what says which of the
    // two AT TIME ZONE directions applies. This exercises the `utc±HH:MM`
    // prefix path, where a naive operand keeps the offset's sign.
    let translated = translate_script(
        "CREATE TABLE tz_docs(created_at TEXT); \
         SELECT created_at::timestamp AT TIME ZONE 'utc+02:30' FROM tz_docs;",
        &options,
    );
    assert!(translated.contains("'+02:30'"), "got: {translated}");

    let at_tz_invalid_offset = parse_expr("created_at AT TIME ZONE '+25:00'");
    let err = at_tz_invalid_offset.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("AT TIME ZONE supports only literal"));

    let at_tz_non_literal = parse_expr("created_at AT TIME ZONE tz_value");
    let err = at_tz_non_literal.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("AT TIME ZONE supports only literal"));
}

#[test]
fn forward_function_translation_covers_named_filter_and_none_argument_paths() {
    // `amount > 0` inside FILTER reads the column's declared type, so the
    // relation it belongs to has to be declared and in scope.
    let schema = schema_from_sql("CREATE TABLE events(id INTEGER PRIMARY KEY, amount INTEGER);");
    let options = Pg2SqliteOptions::default();

    let named_concat = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("concat"))]),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![
                FunctionArg::Named {
                    name: Ident::new("a"),
                    arg: FunctionArgExpr::Expr(Expr::Value(sqlparser::ast::ValueWithSpan::from(
                        sqlparser::ast::Value::SingleQuotedString("x".to_string()),
                    ))),
                    operator: FunctionArgOperator::RightArrow,
                },
                FunctionArg::Named {
                    name: Ident::new("b"),
                    arg: FunctionArgExpr::Expr(Expr::Value(sqlparser::ast::ValueWithSpan::from(
                        sqlparser::ast::Value::SingleQuotedString("y".to_string()),
                    ))),
                    operator: FunctionArgOperator::RightArrow,
                },
            ],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let translated =
        named_concat.translate(&schema, &options).expect("named concat should translate");
    assert!(translated.to_string().contains("||"));

    let wildcard_concat = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("concat"))]),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![FunctionArg::Unnamed(FunctionArgExpr::Wildcard)],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let err = wildcard_concat.translate(&schema, &options).unwrap_err();
    assert!(unsupported_message(err).contains("CONCAT requires at least one argument"));

    let filtered_named = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("sum"))]),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![FunctionArg::Named {
                name: Ident::new("amount"),
                arg: FunctionArgExpr::Expr(Expr::Identifier(Ident::new("amount"))),
                operator: FunctionArgOperator::Equals,
            }],
            clauses: vec![],
        }),
        filter: Some(Box::new(parse_expr("amount > 0"))),
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let _ = &filtered_named;
    let filtered_sql = translate_script(
        "CREATE TABLE filtered_events(amount INTEGER); \
         SELECT count(*) FILTER (WHERE amount > 0) FROM filtered_events;",
        &options,
    );
    // FILTER is kept natively: SQLite has supported FILTER on aggregates
    // since 3.30, and the CASE lowering put NULLs into json_group_array.
    assert!(filtered_sql.contains("FILTER"), "native FILTER expected: {filtered_sql}");
    assert!(!filtered_sql.contains("CASE WHEN"), "no CASE lowering expected: {filtered_sql}");

    let filtered_no_args = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("count"))]),
        args: FunctionArguments::None,
        filter: Some(Box::new(parse_expr("1 = 1"))),
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let passthrough = filtered_no_args
        .translate(&schema, &options)
        .expect("FILTER with FunctionArguments::None should pass through");
    assert!(passthrough.to_string().contains("count"));
}

#[test]
fn reverse_function_translation_covers_argument_error_and_passthrough_shapes() {
    let schema = empty_schema();
    // `custom_fn` is declared because the subject here is the passthrough
    // plumbing. An undeclared name is refused, which
    // `tests/it/test_reverse_unknown_functions.rs` pins.
    let options = Pg2SqliteOptions::default().with_user_defined_functions(["custom_fn"]);

    let instr_bad_arg = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("instr"))]),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![
                FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(Ident::new("name")))),
                FunctionArg::Unnamed(FunctionArgExpr::Wildcard),
            ],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let err = instr_bad_arg
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("Expected expression argument in function"));

    let passthrough_none = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("custom_fn"))]),
        args: FunctionArguments::None,
        filter: Some(Box::new(parse_expr("1 = 1"))),
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let translated = passthrough_none
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("passthrough function should reverse");
    assert!(translated.to_string().contains("custom_fn"));

    let passthrough_named = Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("custom_fn"))]),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![
                FunctionArg::Named {
                    name: Ident::new("x"),
                    arg: FunctionArgExpr::Expr(Expr::Identifier(Ident::new("value"))),
                    operator: FunctionArgOperator::RightArrow,
                },
                FunctionArg::Unnamed(FunctionArgExpr::Wildcard),
            ],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
        parameters: FunctionArguments::None,
        uses_odbc_syntax: false,
        keep: None,
    });
    let translated = passthrough_named
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("named-arg passthrough function should reverse");
    let translated_sql = translated.to_string();
    assert!(translated_sql.contains("x => value"));
    assert!(translated_sql.contains('*'));
}

#[test]
fn reverse_insert_translation_covers_replace_table_function_and_partitioned_paths() {
    let schema = schema_from_sql("CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT);");
    let options = Pg2SqliteOptions::default();

    let mut replace_with_table_fn =
        parse_insert("INSERT OR REPLACE INTO docs (id, title) VALUES (1, 'a')");
    replace_with_table_fn.table = TableObject::TableFunction(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("remote_docs"))]),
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
    });
    let err = replace_with_table_fn
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .unwrap_err();
    assert!(unsupported_message(err).contains("table function is not supported"));

    let mut with_partitioned = parse_insert("INSERT INTO docs (id, title) VALUES (1, 'a')");
    with_partitioned.partitioned = Some(vec![parse_expr("id + 1")]);
    let reversed = with_partitioned
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("insert with partitioned expressions should reverse");
    assert!(reversed.partitioned.is_some());

    let with_conflict = parse_insert(
        "INSERT INTO docs (id, title) VALUES (1, 'a')
         ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title WHERE id > 0",
    );
    let reversed = with_conflict
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("upsert should reverse");
    assert!(reversed.on.is_some());

    let fail_insert = parse_insert("INSERT OR FAIL INTO docs (id, title) VALUES (1, 'a')");
    let reversed = fail_insert
        .reverse_translate(&schema, &pg2sqlite::options::TranslationContext::new(&options))
        .expect("or fail should reverse");
    assert!(reversed.on.is_none());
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

/// An aggregate over an interval is rebuilt over the interval's comparison
/// key, which carries none of the call's clauses, so `KEEP` there is refused
/// rather than dropped from the rebuilt call.
#[test]
fn an_interval_aggregate_carrying_keep_is_refused() {
    let schema = schema_from_sql("CREATE TABLE t (iv INTERVAL, n INTEGER);");
    let options = Pg2SqliteOptions::default();
    for call in [
        "max(iv) KEEP (DENSE_RANK LAST ORDER BY n)",
        "count(DISTINCT iv) KEEP (DENSE_RANK LAST ORDER BY n)",
        "sum(iv) KEEP (DENSE_RANK LAST ORDER BY n)",
    ] {
        let select = Parser::parse_sql(
            &sqlparser::dialect::GenericDialect {},
            &format!("SELECT {call} FROM t"),
        )
        .expect("GenericDialect parses KEEP")
        .remove(0);
        let err = select.translate(&schema, &options).unwrap_err();
        let message = unsupported_message(err);
        assert!(message.contains("KEEP"), "{call} should be refused for KEEP, got: {message}");
    }
}
