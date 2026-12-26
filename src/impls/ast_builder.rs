use sqlparser::{
    ast::{
        Assignment, BeginEndStatements, ColumnDef, ConditionalStatements, CreateTable,
        CreateTableOptions, CreateTrigger, CreateView, Delete, Expr, FromTable,
        HiveDistributionStyle, Ident, Insert, ObjectName, ObjectType, Query, SelectItem,
        SqliteTableOption, SqliteTableOptions, Statement, TableObject, TriggerEvent, TriggerObject,
        TriggerObjectKind, TriggerPeriod, Update, Values, ViewColumnDef,
        helpers::attached_token::AttachedToken,
    },
    keywords::Keyword,
    tokenizer::{Token, TokenWithSpan, Word},
};

use super::{
    function_helpers::{simple_function_expr, string_literal},
    query_builder::{from_relation, make_query, plain_table_factor, single_expr_query},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

pub(crate) fn keyword_token(value: &str, keyword: Keyword) -> AttachedToken {
    AttachedToken(TokenWithSpan::wrap(Token::Word(Word {
        value: value.into(),
        quote_style: None,
        keyword,
    })))
}

pub(crate) fn trigger(
    name: ObjectName,
    table_name: ObjectName,
    period: TriggerPeriod,
    event: TriggerEvent,
    for_each_row: bool,
    condition: Option<Expr>,
    statements: Vec<Statement>,
) -> Statement {
    Statement::CreateTrigger(trigger_definition(
        name,
        table_name,
        period,
        event,
        for_each_row,
        condition,
        statements,
    ))
}

pub(crate) fn trigger_definition(
    name: ObjectName,
    table_name: ObjectName,
    period: TriggerPeriod,
    event: TriggerEvent,
    for_each_row: bool,
    condition: Option<Expr>,
    statements: Vec<Statement>,
) -> CreateTrigger {
    CreateTrigger {
        or_alter: false,
        temporary: false,
        or_replace: false,
        is_constraint: false,
        name,
        period: Some(period),
        period_before_table: true,
        events: vec![event],
        table_name,
        referenced_table_name: None,
        referencing: Vec::new(),
        trigger_object: for_each_row.then_some(TriggerObjectKind::ForEach(TriggerObject::Row)),
        condition,
        exec_body: None,
        statements_as: false,
        statements: Some(begin_end(statements)),
        characteristics: None,
    }
}

/// `BEGIN statements END`.
pub(crate) fn begin_end(statements: Vec<Statement>) -> ConditionalStatements {
    ConditionalStatements::BeginEnd(BeginEndStatements {
        begin_token: keyword_token("BEGIN", Keyword::BEGIN),
        statements,
        end_token: keyword_token("END", Keyword::END),
    })
}

pub(crate) fn insert(table: ObjectName, columns: Vec<ObjectName>, source: Query) -> Statement {
    Statement::Insert(insert_body(table, columns, source))
}

pub(crate) fn insert_body(table: ObjectName, columns: Vec<ObjectName>, source: Query) -> Insert {
    Insert {
        insert_token: AttachedToken::empty(),
        optimizer_hints: Vec::new(),
        or: None,
        ignore: false,
        into: true,
        table: TableObject::TableName(table),
        table_alias: None,
        columns,
        overwrite: false,
        source: Some(Box::new(source)),
        assignments: Vec::new(),
        partitioned: None,
        after_columns: Vec::new(),
        overriding: None,
        has_table_keyword: false,
        on: None,
        returning: None,
        output: None,
        replace_into: false,
        by_name: false,
        priority: None,
        insert_alias: None,
        settings: None,
        format_clause: None,
        multi_table_insert_type: None,
        multi_table_into_clauses: Vec::new(),
        multi_table_when_clauses: Vec::new(),
        multi_table_else_clause: None,
    }
}

pub(crate) fn values(rows: Vec<Vec<Expr>>) -> Query {
    make_query(
        None,
        sqlparser::ast::SetExpr::Values(Values {
            explicit_row: false,
            value_keyword: false,
            rows: rows.into_iter().map(sqlparser::ast::Parens::with_empty_span).collect(),
        }),
    )
}

pub(crate) fn delete(table: ObjectName, selection: Option<Expr>) -> Statement {
    Statement::Delete(Delete {
        delete_token: AttachedToken::empty(),
        optimizer_hints: Vec::new(),
        tables: Vec::new(),
        from: FromTable::WithFromKeyword(from_relation(plain_table_factor(table))),
        using: None,
        selection,
        returning: None,
        output: None,
        order_by: Vec::new(),
        limit: None,
        on_cluster: None,
        settings: None,
    })
}
pub(crate) fn update(
    table: ObjectName,
    assignments: Vec<Assignment>,
    selection: Option<Expr>,
) -> Statement {
    Statement::Update(Update {
        update_token: AttachedToken::empty(),
        optimizer_hints: Vec::new(),
        table: from_relation(plain_table_factor(table))
            .pop()
            .expect("a table relation contains one item"),
        assignments,
        from: None,
        selection,
        returning: None,
        output: None,
        or: None,
        order_by: Vec::new(),
        limit: None,
        on_cluster: None,
        settings: None,
    })
}
/// A `CreateTable` with every clause absent, so a field added upstream
/// fails to compile here rather than leaking through a spread.
#[must_use]
pub(crate) fn blank_create_table(name: ObjectName) -> CreateTable {
    CreateTable {
        name,
        columns: Vec::new(),
        constraints: Vec::new(),
        if_not_exists: false,
        sqlite_table_options: SqliteTableOptions { leading_comma: false, options: Vec::new() },
        or_replace: false,
        temporary: false,
        unlogged: false,
        external: false,
        dynamic: false,
        global: None,
        transient: false,
        volatile: false,
        iceberg: false,
        snapshot: false,
        hive_distribution: HiveDistributionStyle::NONE,
        hive_formats: None,
        table_options: CreateTableOptions::None,
        file_format: None,
        location: None,
        query: None,
        like: None,
        clone: None,
        version: None,
        comment: None,
        on_commit: None,
        on_cluster: None,
        primary_key: None,
        order_by: None,
        partition_by: None,
        cluster_by: None,
        clustered_by: None,
        inherits: None,
        partition_of: None,
        for_values: None,
        copy_grants: false,
        enable_schema_evolution: None,
        change_tracking: None,
        of_type: None,
        data_retention_time_in_days: None,
        max_data_extension_time_in_days: None,
        default_ddl_collation: None,
        with_aggregation_policy: None,
        with_row_access_policy: None,
        with_storage_lifecycle_policy: None,
        with_tags: None,
        external_volume: None,
        with_connection: None,
        base_location: None,
        catalog: None,
        catalog_sync: None,
        storage_serialization_policy: None,
        target_lag: None,
        warehouse: None,
        refresh_mode: None,
        initialize: None,
        require_user: false,
        diststyle: None,
        distkey: None,
        sortkey: None,
        backup: None,
        multiset: None,
        fallback: None,
        with_data: None,
    }
}

/// `CREATE TABLE IF NOT EXISTS <name> (<columns>) STRICT`.
pub(crate) fn create_table(name: ObjectName, columns: Vec<ColumnDef>) -> Statement {
    let mut table = blank_create_table(name);
    table.columns = columns;
    table.if_not_exists = true;
    table.sqlite_table_options.options = vec![SqliteTableOption::Strict];
    Statement::CreateTable(table)
}

pub(crate) fn create_view(
    name: ObjectName,
    columns: Vec<ViewColumnDef>,
    query: Query,
) -> Statement {
    Statement::CreateView(CreateView {
        or_alter: false,
        or_replace: false,
        materialized: false,
        secure: false,
        name,
        name_before_not_exists: false,
        columns,
        query: Box::new(query),
        options: CreateTableOptions::None,
        cluster_by: Vec::new(),
        comment: None,
        with_no_schema_binding: false,
        if_not_exists: false,
        temporary: false,
        copy_grants: false,
        to: None,
        params: None,
        check_option: None,
    })
}

/// `DROP VIEW [IF EXISTS] name`.
pub(crate) fn drop_view(name: ObjectName, if_exists: bool) -> Statement {
    drop_object(ObjectType::View, name, if_exists)
}

/// `DROP TABLE [IF EXISTS] name`.
pub(crate) fn drop_table(name: ObjectName, if_exists: bool) -> Statement {
    drop_object(ObjectType::Table, name, if_exists)
}

/// `DROP <object_type> [IF EXISTS] name`.
pub(crate) fn drop_object(object_type: ObjectType, name: ObjectName, if_exists: bool) -> Statement {
    Statement::Drop {
        object_type,
        if_exists,
        names: vec![name],
        cascade: false,
        restrict: false,
        purge: false,
        temporary: false,
        table: None,
    }
}

pub(crate) fn select_statement(query: Query) -> Statement {
    Statement::Query(Box::new(query))
}
pub(crate) fn select_expression_statement(expression: Expr, selection: Option<Expr>) -> Statement {
    select_statement(single_expr_query(expression, Vec::new(), selection))
}

pub(crate) fn raise_statement(
    action: &str,
    message: Option<&str>,
    selection: Option<Expr>,
) -> Statement {
    let arguments = core::iter::once(Expr::Identifier(Ident::new(action)))
        .chain(message.map(string_literal))
        .collect();
    select_expression_statement(simple_function_expr("RAISE", arguments, None), selection)
}

pub(crate) fn select_items(expressions: Vec<Expr>) -> Vec<SelectItem> {
    expressions.into_iter().map(SelectItem::UnnamedExpr).collect()
}
