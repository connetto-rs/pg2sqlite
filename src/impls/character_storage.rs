use sql_traits::traits::{ColumnLike, DataTypeLike as _, DatabaseLike, TableLike};
use sqlparser::ast::{
    AlterTable, AlterTableOperation, Assignment, AssignmentTarget, BinaryOperator, ColumnOption,
    CreateTable, DropTrigger, Expr, Ident, ObjectName, Query, Statement, TriggerEvent,
    TriggerPeriod,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        character::{assigned, declared_length},
        object_name::{
            append_suffix, declared_column_ident, last_ident_value_or_display,
            resolve_translation_table, sqlite_unqualified_object_name,
        },
        translator_impls::reentry::{self, MaintainedEvent},
        type_kind::written_type,
    },
    options::TranslationContext,
};

pub(crate) fn materialize<'query, DB: DatabaseLike>(
    written: &'query CreateTable,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(CreateTable, &'query Query)>, Error> {
    use sql_values::postgres::BuiltinType;
    use sqlparser::ast::{ColumnDef, DataType};
    use sqlparser_expr_eval::Type;

    let Some(query) = written.query.as_deref() else { return Ok(None) };
    let Some(table) = resolve_translation_table(schema, &written.name)? else {
        return Err(Error::TableNotFoundInSchema { table_name: written.name.to_string() });
    };
    let scope = crate::options::table_column_scope(Some(table), schema);
    let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
    let mut columns = Vec::new();
    let mut has_character = false;
    for column in table.columns(schema)? {
        let name = Ident::with_quote('"', column.column_name().to_string());
        let inferred = crate::impls::scope_context::expression_type(
            &Expr::Identifier(name.clone()),
            schema,
            scoped.as_ref().unwrap_or(options),
        )?;
        let spelling = match inferred {
            Some(Type::Builtin(builtin)) => {
                has_character |= matches!(builtin, BuiltinType::Bpchar(_));
                if matches!(builtin, BuiltinType::Unknown) {
                    "text".to_string()
                } else {
                    builtin.to_string()
                }
            }
            _ => column.data_type(schema).name(schema).into_owned(),
        };
        let data_type = crate::impls::expression_type::parse_type_name(&spelling)
            .unwrap_or(DataType::Unspecified);
        columns.push(ColumnDef { name, data_type, options: Vec::new() });
    }
    if !has_character {
        return Ok(None);
    }
    if columns.iter().any(|column| column.data_type == DataType::Unspecified) {
        return Err(Error::forward_refusal(format!(
            "The output types of CREATE TABLE {} AS cannot be resolved.",
            written.name
        )));
    }
    let mut declared = written.clone();
    declared.columns = columns;
    declared.query = None;
    Ok(Some((declared, query)))
}

pub(crate) fn populate<DB: DatabaseLike>(
    query: &Query,
    storage: ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Statement, Error> {
    use crate::traits::translator::TranslatorWithContext as _;

    let written = options.written_schema().unwrap_or(schema);
    let pinned = crate::impls::translator_impls::view_outputs::pin_outputs(query, written)?;
    let translated = pinned.translate_with_warnings(schema, options, emit)?;
    Ok(ast_builder::insert(storage, Vec::new(), translated))
}

pub(crate) fn triggers<DB: DatabaseLike>(
    written: &CreateTable,
    emitted: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let columns = written.columns.iter().filter_map(|column| {
        if column.options.iter().any(|option| {
            matches!(option.option, ColumnOption::Generated { generation_expr: Some(_), .. })
        }) {
            return None;
        }
        let declared = written_type(&column.data_type, schema);
        declared_length(declared.as_ref(), schema).map(|length| (column.name.clone(), length))
    });
    build(&written.name, emitted, columns, options)
}

pub(crate) fn refresh<DB: DatabaseLike>(
    altered: &AlterTable,
    emitted: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let adds_character = altered.operations.iter().any(|operation| {
        let AlterTableOperation::AddColumn { column_def, .. } = operation else { return false };
        declared_length(written_type(&column_def.data_type, schema).as_ref(), schema).is_some()
    });
    if !adds_character {
        return Ok(Vec::new());
    }
    let Some(table) = resolve_translation_table(schema, &altered.name)? else {
        return Err(Error::TableNotFoundInSchema { table_name: altered.name.to_string() });
    };
    let columns = table.columns(schema)?.filter_map(|column| {
        if column.generation_expression().is_some() {
            return None;
        }
        declared_length(column.data_type(schema), schema)
            .map(|length| (declared_column_ident(column), length))
    });
    let mut statements: Vec<_> = ["insert", "update"]
        .into_iter()
        .map(|verb| {
            Statement::DropTrigger(DropTrigger {
                if_exists: true,
                trigger_name: append_suffix(emitted, &format!("_pg2sqlite_character_{verb}")),
                table_name: None,
                option: None,
            })
        })
        .collect();
    statements.extend(build(&altered.name, emitted, columns, options)?);
    Ok(statements)
}

fn build<DB: DatabaseLike>(
    written: &ObjectName,
    emitted: &ObjectName,
    columns: impl IntoIterator<Item = (Ident, u64)>,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let mut assignments = Vec::new();
    let mut changed = None;
    for (column, length) in columns {
        let value = Expr::CompoundIdentifier(vec![Ident::new("NEW"), column.clone()]);
        let normalized = assigned(value.clone(), length, options)?;
        let differs = Expr::BinaryOp {
            left: Box::new(Expr::Collate {
                expr: Box::new(value),
                collation: ObjectName::from(vec![Ident::new("BINARY")]),
            }),
            op: BinaryOperator::NotEq,
            right: Box::new(normalized),
        };
        changed = Some(match changed {
            Some(earlier) => {
                Expr::BinaryOp {
                    left: Box::new(Expr::Nested(Box::new(earlier))),
                    op: BinaryOperator::Or,
                    right: Box::new(Expr::Nested(Box::new(differs))),
                }
            }
            None => differs,
        });
        assignments.push(Assignment {
            value: assigned(Expr::Identifier(column.clone()), length, options)?,
            target: AssignmentTarget::ColumnName(ObjectName::from(vec![column])),
        });
    }
    let Some(changed) = changed else { return Ok(Vec::new()) };
    let marker = reentry::marker_table(written);
    let changed = Expr::BinaryOp {
        left: Box::new(Expr::Nested(Box::new(changed))),
        op: BinaryOperator::And,
        right: Box::new(reentry::unmarked(&marker, "NEW")),
    };
    let at_row = Expr::BinaryOp {
        left: Box::new(Expr::Identifier(Ident::new("rowid"))),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::CompoundIdentifier(vec![Ident::new("NEW"), Ident::new("rowid")])),
    };
    let update =
        ast_builder::update(sqlite_unqualified_object_name(emitted), assignments, Some(at_row));
    [
        ("insert", TriggerEvent::Insert, MaintainedEvent::Insert),
        ("update", TriggerEvent::Update(Vec::new()), MaintainedEvent::Update),
    ]
    .into_iter()
    .map(|(verb, event, maintained)| {
        let name = append_suffix(emitted, &format!("_pg2sqlite_character_{verb}"));
        if options.has_declared_object_name(&last_ident_value_or_display(&name)) {
            return Err(Error::forward_refusal(format!(
                "Character normalization trigger {name} conflicts with a declared object."
            )));
        }
        Ok(ast_builder::trigger(
            name,
            emitted.clone(),
            TriggerPeriod::After,
            event,
            true,
            Some(changed.clone()),
            vec![reentry::mark(&marker, maintained), update.clone(), reentry::unmark(&marker)],
        ))
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use sql_traits::{
        prelude::ParserDBDialect,
        structs::{ColumnMetadata, ParserDB, ParserDBBuilder, TableAttribute, TableMetadata},
    };
    use sqlparser::{
        ast::{CastKind, ColumnDef, DataType, Value},
        dialect::PostgreSqlDialect,
    };

    use super::*;
    use crate::options::Pg2SqliteOptions;

    fn create_as() -> CreateTable {
        let mut table =
            ast_builder::blank_create_table(ObjectName::from(vec![Ident::new("copied")]));
        table.query = Some(Box::new(ast_builder::values(vec![vec![
            Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(Expr::Value(Value::SingleQuotedString("x".to_string()).into())),
                data_type: DataType::Char(None),
                format: None,
            },
            Expr::Value(Value::Number("1".to_string(), false).into()),
        ]])));
        table
    }

    fn character_column() -> ColumnDef {
        ColumnDef {
            name: Ident::new("value"),
            data_type: DataType::Char(None),
            options: Vec::new(),
        }
    }

    fn builder() -> ParserDBBuilder {
        ParserDBBuilder::new("test".to_string(), ParserDBDialect::new(&PostgreSqlDialect {}))
    }

    #[test]
    fn missing_catalog_refuses_create_as() {
        let written = create_as();
        let schema = ParserDB::from(builder());
        let options = Pg2SqliteOptions::default();
        assert!(matches!(
            materialize(&written, &schema, &TranslationContext::new(&options)),
            Err(Error::TableNotFoundInSchema { table_name }) if table_name == "copied"
        ));
    }

    #[test]
    fn missing_catalog_refuses_character_trigger_refresh() {
        let schema = ParserDB::from(builder());
        let options = Pg2SqliteOptions::default();
        let altered = AlterTable {
            name: ObjectName::from(vec![Ident::new("missing")]),
            if_exists: false,
            only: false,
            operations: vec![AlterTableOperation::AddColumn {
                column_keyword: true,
                if_not_exists: false,
                column_def: character_column(),
                column_position: None,
            }],
            location: None,
            on_cluster: None,
            table_type: None,
            end_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
        };
        assert!(matches!(
            refresh(&altered, &altered.name, &schema, &TranslationContext::new(&options)),
            Err(Error::TableNotFoundInSchema { table_name }) if table_name == "missing"
        ));
    }

    #[test]
    fn unresolved_output_type_refuses_character_materialization() -> Result<(), Error> {
        let written = create_as();
        let mut stored = ast_builder::blank_create_table(written.name.clone());
        stored.columns = vec![
            character_column(),
            ColumnDef {
                name: Ident::new("other"),
                data_type: DataType::Custom(ObjectName::from(vec![Ident::new("(")]), Vec::new()),
                options: Vec::new(),
            },
        ];
        let stored = Arc::new(stored);
        let mut metadata = TableMetadata::default();
        let mut builder = builder();
        for definition in &stored.columns {
            let column = Arc::new(TableAttribute::new(Arc::clone(&stored), definition.clone()));
            metadata.add_column(Arc::clone(&column));
            builder = builder.add_column(column, ColumnMetadata::default());
        }
        let schema = ParserDB::from(builder.add_table(stored, metadata)?);
        let options = Pg2SqliteOptions::default();
        let result = materialize(&written, &schema, &TranslationContext::new(&options));
        assert!(matches!(
            result,
            Err(Error::TranslationRefusal(refusal))
                if refusal.to_string().contains("output types of CREATE TABLE copied AS")
        ));
        Ok(())
    }
}
