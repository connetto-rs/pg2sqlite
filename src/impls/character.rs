use sql_traits::{
    structs::ColumnDefinition,
    traits::{ColumnLike, DataTypeLike as _, DatabaseLike},
};
use sqlparser::ast::{BinaryOperator, Expr, Ident, ObjectName};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type,
        function_helpers::{number_literal, simple_function_expr, string_literal},
        type_kind::TypeKind,
    },
    options::TranslationContext,
    prelude::Pg2SqliteOptions,
};

pub(crate) fn collated(value: Expr) -> Expr {
    Expr::Collate { expr: Box::new(value), collation: ObjectName::from(vec![Ident::new("RTRIM")]) }
}

pub(crate) fn padded(value: Expr, length: u64) -> Expr {
    let spaces = simple_function_expr(
        "printf",
        vec![string_literal("%*s"), number_literal(&length.to_string()), string_literal("")],
        None,
    );
    collated(simple_function_expr(
        "substr",
        vec![
            Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(value))),
                op: BinaryOperator::StringConcat,
                right: Box::new(spaces),
            },
            number_literal("1"),
            number_literal(&length.to_string()),
        ],
        None,
    ))
}

pub(crate) fn text(value: Expr) -> Expr {
    Expr::Collate {
        expr: Box::new(simple_function_expr("rtrim", vec![value], None)),
        collation: ObjectName::from(vec![Ident::new("BINARY")]),
    }
}

pub(crate) fn assigned(
    value: Expr,
    length: u64,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let functions = options.get_character_functions().ok_or_else(|| {
        Error::forward_refusal(
            "Character assignment requires configured character functions.".to_string(),
        )
    })?;
    Ok(collated(simple_function_expr(
        &functions.assign,
        vec![value, number_literal(&length.to_string())],
        None,
    )))
}

pub(crate) fn constant_default<DB: DatabaseLike>(
    value: &Expr,
    length: u64,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    if !crate::impls::replay::is_replayable(value, options) {
        return Ok(None);
    }
    let evaluation = crate::impls::scope_context::expression_evaluation(value, schema, options)?;
    if evaluation.is_always_null() {
        return Ok(Some(Expr::Value(sqlparser::ast::Value::Null.with_empty_span())));
    }
    let text = match evaluation.constant() {
        Some(sql_values::postgres::PgValue::Text(text)) => text.as_str(),
        Some(sql_values::postgres::PgValue::Bpchar(text)) => text.as_str(),
        _ => return Ok(None),
    };
    let normalized = pg2sqlite_runtime::CharacterFunctions::normalize(text, length)
        .map_err(|error| Error::forward_refusal(error.to_string()))?;
    Ok(Some(string_literal(&normalized)))
}

pub(crate) fn declared_length<DB: DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Option<u64> {
    let TypeKind::Char { length, .. } = TypeKind::of(data_type, schema) else {
        return None;
    };
    length.or_else(|| {
        let name = data_type.name(schema);
        let name = name.rsplit('.').next().unwrap_or(&name).trim_matches('"');
        (!name.eq_ignore_ascii_case("bpchar")).then_some(1)
    })
}

/// Whether the scope establishes a character type for the expression.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn is_character<DB: DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    context: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    match expr {
        Expr::Nested(inner) | Expr::Collate { expr: inner, .. } => {
            return is_character(inner, schema, context);
        }
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2
                && (parts[0].value.eq_ignore_ascii_case("NEW")
                    || parts[0].value.eq_ignore_ascii_case("OLD")) =>
        {
            let fallback = Expr::Identifier(parts[1].clone());
            for definition in context.column_definitions(expr, Some(&fallback)) {
                let Some(definition) = definition? else { continue };
                if let ColumnDefinition::Base { column, database, .. } = definition {
                    return Ok(matches!(
                        TypeKind::of(column.data_type(database), database),
                        TypeKind::Char { .. }
                    ));
                }
                break;
            }
        }
        _ => {}
    }
    match expression_type::type_name(expr, schema, context) {
        Ok(name) => Ok(name.is_some_and(|name| is_character_type_name(&name))),
        Err(Error::UnresolvedColumnReference { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn is_character_type_name(name: &str) -> bool {
    ["char", "character", "bpchar"].iter().any(|candidate| name.eq_ignore_ascii_case(candidate))
}

pub(crate) fn trigger_column_length<DB: DatabaseLike>(
    reference: &Expr,
    column: &Ident,
    context: &TranslationContext<'_, DB>,
) -> Result<Option<u64>, Error> {
    let fallback = Expr::Identifier(column.clone());
    for definition in context.column_definitions(reference, Some(&fallback)) {
        let Some(definition) = definition? else { continue };
        if let ColumnDefinition::Base { column, database, .. } = definition {
            return Ok(declared_length(column.data_type(database), database));
        }
        break;
    }
    Ok(None)
}
