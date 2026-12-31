//! Primary keys an `INSERT` may leave out because a `BEFORE` row trigger the
//! replica runs supplies them.
//!
//! PostgreSQL checks the key once the trigger has returned the row. The
//! replica runs the trigger after the write ([`replica_filled`]), and SQLite
//! needs a key in the row it writes, both for `NOT NULL` and for a session to
//! record the insert. Such a key therefore defaults to a placeholder, a value
//! its PostgreSQL type does not hold. The table's `BEFORE` triggers read the
//! placeholder as `NULL`, and a row still holding it once they have run
//! breaks `NOT NULL`.
//!
//! [`replica_filled`]: super::replica_filled

use core::ops::ControlFlow;

use sql_traits::{
    traits::{ColumnLike, TableLike},
    utils::walk::{WalkMut, walk_expressions_mut},
};
use sqlparser::{
    ast::{
        BinaryOperator, ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, Expr, Value,
        ValueWithSpan,
    },
    keywords::Keyword,
    tokenizer::Span,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::fillers,
        function_helpers::{integer_literal, simple_function_expr},
        object_name::{declared_column_ident, resolve_declared_table_in},
        translator_impls::{
            plpgsql::fold, replica_filled::for_each_role, trigger_slots::TableKey,
            uuid::is_blob_uuid_representation,
        },
        type_kind::{IntegerWidth, TypeKind},
    },
    options::TranslationContext,
};

/// A primary key column a `BEFORE INSERT` trigger supplies.
pub(crate) struct SuppliedKey {
    /// The column's name.
    pub(crate) column: String,
    /// The value standing for a key not supplied yet, `None` where the
    /// column's type holds every value SQLite could store in it.
    pub(crate) placeholder: Option<Expr>,
}

/// The primary key columns of `table` without a default that a `BEFORE INSERT`
/// row trigger the replica runs for some role served may assign.
///
/// # Errors
///
/// Fails as [`fillers`] does.
pub(crate) fn supplied_keys<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<SuppliedKey>, Error> {
    let key = TableKey::from(table);
    let mut supplied: Vec<SuppliedKey> = Vec::new();
    for_each_role(&key, options, |options| {
        let fillers = fillers(&key, schema, options, false)?;
        if fillers.is_empty() {
            return Ok(());
        }
        for column in table.primary_key_columns(schema)? {
            let name = column.column_name();
            if crate::impls::type_kind::column_default(column, schema).is_some()
                || column.generation_expression().is_some()
                || column.is_generated(schema)
                || supplied.iter().any(|held| held.column == name)
            {
                continue;
            }
            let folded = fold(&declared_column_ident(column));
            if fillers.iter().any(|filler| filler.fills_on_insert(&folded)) {
                supplied.push(SuppliedKey {
                    column: name.to_owned(),
                    placeholder: placeholder(
                        &TypeKind::of(crate::impls::type_kind::column_type(column, schema), schema),
                        options,
                    ),
                });
            }
        }
        Ok(())
    })?;
    Ok(supplied)
}

/// [`supplied_keys`] of the table `create_table` declares, none where `schema`
/// does not hold it.
///
/// # Errors
///
/// Fails as [`supplied_keys`] does, and propagates a failed table lookup.
pub(crate) fn supplied_keys_of<DB: sql_traits::traits::DatabaseLike>(
    create_table: &CreateTable,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<SuppliedKey>, Error> {
    match resolve_declared_table_in(schema, options, create_table)? {
        Some(table) => supplied_keys(table, schema, options),
        None => Ok(Vec::new()),
    }
}

/// A value the storage of `kind` holds and `kind` does not.
fn placeholder<DB: sql_traits::traits::DatabaseLike>(
    kind: &TypeKind<'_, DB>,
    options: &TranslationContext<'_, DB>,
) -> Option<Expr> {
    match kind {
        // A numeric SQLite holds as a scaled integer has fewer digits.
        TypeKind::Integer(IntegerWidth::Small | IntegerWidth::Regular)
        | TypeKind::Boolean
        | TypeKind::Numeric { precision: Some(_), .. } => Some(integer_literal(i64::MAX)),
        TypeKind::Uuid if is_blob_uuid_representation(options) => {
            Some(Expr::Value(ValueWithSpan {
                value: Value::HexStringLiteral(String::new()),
                span: Span::empty(),
            }))
        }
        // PostgreSQL's text holds no NUL.
        TypeKind::Text
        | TypeKind::VarChar { .. }
        | TypeKind::Char { .. }
        | TypeKind::Uuid
        | TypeKind::Date
        | TypeKind::Time { .. }
        | TypeKind::Timestamp { .. }
        | TypeKind::Interval
        | TypeKind::Enum
        | TypeKind::Bit { .. }
        | TypeKind::VarBit { .. }
        | TypeKind::Jsonb => Some(simple_function_expr("char", vec![integer_literal(0)], None)),
        _ => None,
    }
}

/// Whether `key` holds `placeholder`.
pub(crate) fn is_placeholder(key: Expr, placeholder: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(key), op: BinaryOperator::Eq, right: Box::new(placeholder) }
}

/// Has the emitted key `column` hold `placeholder` where a write leaves it
/// `NULL`, past the checks of its type.
pub(crate) fn hold_placeholder(column: &mut ColumnDef, placeholder: &Expr) {
    for option in &mut column.options {
        if let ColumnOption::Check(check) = &mut option.option {
            let checked = core::mem::replace(&mut *check.expr, integer_literal(1));
            *check.expr = Expr::BinaryOp {
                left: Box::new(is_placeholder(
                    Expr::Identifier(column.name.clone()),
                    placeholder.clone(),
                )),
                op: BinaryOperator::Or,
                right: Box::new(Expr::Nested(Box::new(checked))),
            };
        }
    }
    let option = |option| ColumnOptionDef { name: None, option };
    if let Some(not_null) =
        column.options.iter().position(|option| matches!(option.option, ColumnOption::NotNull))
    {
        column.options.insert(not_null + 1, option(ColumnOption::OnConflict(Keyword::REPLACE)));
    }
    let default = match placeholder {
        Expr::Value(_) => placeholder.clone(),
        _ => Expr::Nested(Box::new(placeholder.clone())),
    };
    column.options.push(option(ColumnOption::Default(default)));
}

/// Reads as `NULL` each `NEW` field of `node` holding the placeholder of one
/// of `keys`.
pub(crate) fn read_unsupplied<N: WalkMut>(node: &mut N, keys: &[SuppliedKey]) {
    let _: ControlFlow<()> = walk_expressions_mut(node, |expression| {
        if let Expr::CompoundIdentifier(parts) = expression
            && let [row, column] = parts.as_slice()
            && row.value.eq_ignore_ascii_case("NEW")
            && let Some(placeholder) = keys
                .iter()
                .find(|key| key.column.eq_ignore_ascii_case(&column.value))
                .and_then(|key| key.placeholder.clone())
        {
            let field = core::mem::replace(expression, integer_literal(1));
            *expression = simple_function_expr("NULLIF", vec![field, placeholder], None);
        }
        ControlFlow::Continue(())
    });
}
