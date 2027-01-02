//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `Column` type.

use sqlparser::ast::{
    ColumnOption, ColumnOptionDef, ConstraintReferenceMatchKind, Expr, ForeignKeyConstraint,
    FunctionArguments, GeneratedAs, NullsDistinctOption, UnaryOperator, Value, ValueWithSpan,
};

use crate::impls::{
    privileges::sqlite_referenced_table,
    shared_helpers::match_partial_not_supported_error,
    translator_impls::{
        check_roles::in_table, clock_check::refuse_clock_check, expr::sqlite_collation,
        hidden_referenced_rows::no_sqlite_key, withheld::binding_readers,
    },
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Warn that a `NO INHERIT` modifier loses its meaning.
///
/// Provably neutral: `NO INHERIT` only stops a constraint from reaching child
/// tables, SQLite has no table inheritance, and `INHERITS` itself is refused,
/// so no child exists for the constraint to be withheld from. `construct`
/// names the clause and `kept` what survives the drop.
pub(crate) fn warn_no_inherit_dropped(
    construct: &str,
    kept: &str,
    no_inherit: bool,
    emit: crate::warnings::WarningSink<'_>,
) {
    if no_inherit {
        emit(crate::warnings::TranslationWarning::LossyDrop {
            construct: construct.to_string(),
            reason: format!(
                "NO INHERIT only stops a constraint from reaching child tables, and \
                 SQLite has no table inheritance, so the modifier was dropped and the \
                 {kept} itself is kept."
            ),
        });
    }
}

impl crate::traits::translator::TranslatorWithContext for ColumnOptionDef {
    type SQLiteEntry = Option<ColumnOptionDef>;

    #[allow(clippy::too_many_lines)]
    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        let catalog_options = options.with_catalog_expression();
        let definition_options = catalog_options.without_subqueries();
        let options = &definition_options;
        match &self.option {
            ColumnOption::Unique(unique_constraint) => {
                if let Some(characteristics) = unique_constraint.characteristics {
                    return Err(
                        crate::impls::translator_impls::constraint_characteristic::unsupported_key_characteristics(
                            "UNIQUE",
                            characteristics,
                            true,
                        ),
                    );
                }
                // `NULLS DISTINCT` is SQLite's only behaviour and has no
                // spelling there.
                let mut unique = unique_constraint.clone();
                if unique.nulls_distinct == NullsDistinctOption::Distinct {
                    unique.nulls_distinct = NullsDistinctOption::None;
                }
                Ok(Some(ColumnOptionDef { name: self.name.clone(), option: unique.into() }))
            }
            ColumnOption::Default(expr) => {
                Ok(Some(ColumnOptionDef {
                    name: self.name.clone(),
                    option: ColumnOption::Default(parenthesize_default(
                        sqlparser_expr_eval::minimal_parentheses(expr.clone())
                            .translate_with_warnings(schema, options, emit)?,
                    )),
                }))
            }
            ColumnOption::NotNull => Ok(Some(self.clone())),
            ColumnOption::PrimaryKey(pk) => {
                if let Some(characteristics) = pk.characteristics {
                    return Err(
                        crate::impls::translator_impls::constraint_characteristic::unsupported_key_characteristics(
                            "PRIMARY KEY",
                            characteristics,
                            true,
                        ),
                    );
                }
                Ok(Some(self.clone()))
            }
            ColumnOption::Check(check) => {
                if check.enforced == Some(false) {
                    return Ok(None);
                }
                let options = options.without_subqueries();
                let condition =
                    sqlparser_expr_eval::minimal_parentheses(check.expr.as_ref().clone());
                let translated = in_table(
                    &|options, emit| condition.translate_with_warnings(schema, options, emit),
                    &options,
                    emit,
                )
                .and_then(|judged| {
                    let Some(condition) = judged else { return Ok(None) };
                    refuse_clock_check(&check.expr, &condition)?;
                    Ok(Some(binding_readers(&check.expr, condition, &options)))
                });
                match translated {
                    Ok(None) => Ok(None),
                    Ok(Some(condition)) => {
                        warn_no_inherit_dropped(
                            "CHECK ... NO INHERIT",
                            "CHECK",
                            check.no_inherit,
                            emit,
                        );
                        Ok(Some(ColumnOptionDef {
                            name: self.name.clone(),
                            option: ColumnOption::Check(sqlparser::ast::CheckConstraint {
                                name: check.name.clone(),
                                expr: Box::new(condition),
                                enforced: check.enforced,
                                no_inherit: false,
                                on_conflict: check.on_conflict,
                            }),
                        }))
                    }
                    Err(_) if options.is_remove_unsupported_check_constraints_enabled() => Ok(None),
                    Err(error) => Err(error),
                }
            }
            // Silently drop options that are either SQLite defaults or have no
            // SQLite equivalent and no runtime semantic effect.
            ColumnOption::Null | ColumnOption::CharacterSet(_) | ColumnOption::Comment(_) => {
                Ok(None)
            }
            // A collation changes every comparison, ordering, and unique check
            // over the column, so it is mapped or refused by the same rule the
            // expression path uses, never dropped.
            ColumnOption::Collation(collation) => {
                Ok(Some(ColumnOptionDef {
                    name: self.name.clone(),
                    option: ColumnOption::Collation(sqlite_collation(collation)?),
                }))
            }
            // Generated columns: GENERATED ALWAYS AS (expr) [STORED | VIRTUAL]
            // SQLite supports this syntax since version 3.31.0
            ColumnOption::Generated {
                generated_as,
                sequence_options: _,
                generation_expr,
                generation_expr_mode,
                generated_keyword,
            } => {
                if *generated_as == GeneratedAs::ByDefault {
                    return Err(crate::errors::Error::forward_refusal(
                        "SQLite only supports GENERATED ALWAYS, not GENERATED BY DEFAULT"
                            .to_string(),
                    ));
                }

                let translated_expr = generation_expr
                    .as_ref()
                    .map(|e| e.translate_with_warnings(schema, options, emit))
                    .transpose()?;

                // SQLite supports both STORED and VIRTUAL modes
                // VIRTUAL is the default in SQLite if not specified
                Ok(Some(ColumnOptionDef {
                    name: self.name.clone(),
                    option: ColumnOption::Generated {
                        generated_as: *generated_as,
                        sequence_options: None,
                        generation_expr: translated_expr,
                        generation_expr_mode: *generation_expr_mode,
                        generated_keyword: *generated_keyword,
                    },
                }))
            }
            ColumnOption::ForeignKey(
                key @ ForeignKeyConstraint {
                    name,
                    index_name,
                    columns,
                    match_kind,
                    foreign_table: _,
                    referred_columns,
                    on_delete,
                    on_update,
                    characteristics,
                },
            ) => {
                // A column-level foreign key is single-column by
                // construction, so MATCH FULL reads the same as the default
                // MATCH SIMPLE and needs no guard. MATCH PARTIAL is refused
                // for the same reason the table-level spelling is.
                if matches!(match_kind, Some(ConstraintReferenceMatchKind::Partial)) {
                    return Err(match_partial_not_supported_error());
                }
                // A key into a table left off the replica leaves with it, and
                // a key into rows some acting role may not read leaves its
                // referencing check to triggers or the server.
                let referenced = referred_columns
                    .iter()
                    .map(|column| (column.value.as_str(), column.quote_style.is_some()));
                if no_sqlite_key(&key.foreign_table, referenced, schema, options)? {
                    return Ok(None);
                }
                let updated_foreign_table = sqlite_referenced_table(schema, key, options)?;

                Ok(Some(Self {
                    name: self.name.clone(),
                    option: ForeignKeyConstraint {
                        name: name.clone(),
                        index_name: index_name.clone(),
                        columns: columns.clone(),
                        match_kind: *match_kind,
                        foreign_table: updated_foreign_table,
                        referred_columns: referred_columns.clone(),
                        on_delete: on_delete
                            .map(|on_delete| {
                                on_delete.translate_with_warnings(schema, options, emit)
                            })
                            .transpose()?,
                        on_update: on_update
                            .map(|on_update| {
                                on_update.translate_with_warnings(schema, options, emit)
                            })
                            .transpose()?,
                        characteristics: characteristics
                            .map(|c| c.translate_with_warnings(schema, options, emit))
                            .transpose()?,
                    }
                    .into(),
                }))
            }
            other => {
                Err(crate::errors::Error::forward_refusal(format!(
                    "Unsupported column option: {other}"
                )))
            }
        }
    }
}

/// Parenthesize a translated `DEFAULT` operand when SQLite would reject it
/// bare.
///
/// SQLite's `DEFAULT` clause takes a literal value, a signed number, a bare
/// keyword, or a parenthesized expression. A bare function call, cast, or
/// operator is a syntax error, so `DEFAULT json_array()` and
/// `DEFAULT CAST(x AS TEXT)` have to become `DEFAULT (json_array())` and
/// `DEFAULT (CAST(x AS TEXT))`.
pub(crate) fn parenthesize_default(expr: Expr) -> Expr {
    let accepted_bare = match &expr {
        // A literal, an already parenthesized expression, or a bare word.
        Expr::Value(_) | Expr::Nested(_) | Expr::Identifier(_) => true,
        // A signed number, but not a signed expression.
        Expr::UnaryOp { op: UnaryOperator::Plus | UnaryOperator::Minus, expr: inner } => {
            matches!(inner.as_ref(), Expr::Value(ValueWithSpan { value: Value::Number(..), .. }))
        }
        // Keyword functions such as `CURRENT_TIMESTAMP` carry no argument list
        // and render without parentheses, which SQLite accepts as a bare word.
        Expr::Function(func) => matches!(func.args, FunctionArguments::None),
        _ => false,
    };
    if accepted_bare { expr } else { Expr::Nested(Box::new(expr)) }
}
