//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `TableConstraint` type.

use sqlparser::ast::{
    BinaryOperator, ConstraintReferenceMatchKind, Expr, ForeignKeyConstraint, Ident, IndexColumn,
    NullsDistinctOption, TableConstraint,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        expr_helpers::{is_not_null, is_null},
        privileges::sqlite_referenced_table,
        shared_helpers::match_partial_not_supported_error,
        translator_impls::{
            clock_check::refuse_clock_check,
            constraint_characteristic::unsupported_key_characteristics,
            hidden_referenced_rows::no_sqlite_key,
        },
    },
    traits::translator::TranslatorWithContext,
};

/// A constraint can translate to none, as a dropped CHECK does, to one, or
/// to several: a composite `MATCH FULL` foreign key needs a CHECK beside
/// it because SQLite ignores the MATCH clause. A foreign key into a table left
/// off the replica leaves with that table and keeps only its CHECK, as does
/// one into rows some acting role may not read, whose referencing check goes
/// to triggers or the server.
impl crate::traits::translator::TranslatorWithContext for TableConstraint {
    type SQLiteEntry = Vec<TableConstraint>;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        match self {
            Self::Check(check_constraint) => {
                translate_check_constraint(check_constraint, schema, options, emit)
            }
            Self::ForeignKey(fk_constraint) => {
                translate_foreign_key(fk_constraint, schema, options, emit)
            }
            Self::PrimaryKey(pk_constraint) => {
                let mut updated_pk = pk_constraint.clone();
                let definition_options = options.without_subqueries();
                updated_pk.columns = translate_index_columns(
                    &pk_constraint.columns,
                    schema,
                    &definition_options,
                    emit,
                )?;
                if let Some(characteristics) = pk_constraint.characteristics {
                    return Err(unsupported_key_characteristics(
                        "PRIMARY KEY",
                        characteristics,
                        false,
                    ));
                }
                updated_pk.include = drop_include("PRIMARY KEY", &pk_constraint.include, emit);
                Ok(vec![Self::PrimaryKey(updated_pk)])
            }
            Self::Unique(unique_constraint) => {
                let mut updated_unique = unique_constraint.clone();
                let definition_options = options.without_subqueries();
                updated_unique.columns = translate_index_columns(
                    &unique_constraint.columns,
                    schema,
                    &definition_options,
                    emit,
                )?;
                if let Some(characteristics) = unique_constraint.characteristics {
                    return Err(unsupported_key_characteristics("UNIQUE", characteristics, false));
                }
                updated_unique.include = drop_include("UNIQUE", &unique_constraint.include, emit);
                // `NOT DISTINCT` becomes a companion index instead.
                updated_unique.nulls_distinct = NullsDistinctOption::None;
                Ok(vec![Self::Unique(updated_unique)])
            }
            // Consumed by the CREATE TABLE path, which carries the requirement
            // onto the column, and a constraint translated on its own would
            // drop it.
            Self::NotNull(not_null) => {
                Err(crate::errors::Error::forward_refusal(format!(
                    "{not_null} is the column's own not-null requirement, and SQLite carries \
                         NOT NULL on the column rather than in the table's constraint list. \
                         The CREATE TABLE path moves it onto the column it names, so the \
                         constraint cannot translate on its own. Translate the table as a whole."
                )))
            }
            // Outcome 2 of the reporting policy in `statement.rs`. The
            // passthrough that used to stand here emitted every one of these
            // verbatim, and none has a SQLite form, so each produced SQL that
            // could not run. There is no wildcard arm on purpose: a new
            // `sqlparser` variant fails to compile until it is classified.
            Self::Exclude(exclude) => {
                if let Some(characteristics) = exclude
                    .characteristics
                    .filter(|characteristics| characteristics.enforced.is_some())
                {
                    return Err(unsupported_key_characteristics("EXCLUDE", characteristics, false));
                }
                Err(exclusion_refusal(exclude))
            }
            Self::Index(index) => {
                Err(crate::errors::Error::forward_refusal(format!(
                    "{index} cannot be translated. SQLite declares an index with a CREATE INDEX \
                         statement of its own rather than inside the table body."
                )))
            }
            Self::FulltextOrSpatial(constraint) => {
                Err(crate::errors::Error::forward_refusal(format!(
                    "{constraint} cannot be translated. SQLite offers full-text search through the \
                         FTS5 virtual table rather than a key on an ordinary table."
                )))
            }
            Self::PrimaryKeyUsingIndex(constraint) | Self::UniqueUsingIndex(constraint) => {
                Err(crate::errors::Error::forward_refusal(format!(
                    "USING INDEX {} cannot be translated. It adopts an existing index as the \
                         constraint, and SQLite has no way to promote an index that way. Declare the \
                         constraint on the table instead.",
                    constraint.index_name
                )))
            }
        }
    }
}

/// The constraints holding `key`, its `CHECK` alone when no SQLite key does.
fn translate_foreign_key<DB: sql_traits::traits::DatabaseLike>(
    key: &ForeignKeyConstraint,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
) -> Result<Vec<TableConstraint>, crate::errors::Error> {
    let referenced = key
        .referred_columns
        .iter()
        .map(|column| (column.value.as_str(), column.quote_style.is_some()));
    if no_sqlite_key(&key.foreign_table, referenced, schema, options)? {
        return Ok(match_full_guard(key)?.into_iter().collect());
    }
    let mut updated = key.clone();
    updated.foreign_table = sqlite_referenced_table(schema, key, options)?;
    updated.on_delete = key
        .on_delete
        .map(|action| action.translate_with_warnings(schema, options, emit))
        .transpose()?;
    updated.on_update = key
        .on_update
        .map(|action| action.translate_with_warnings(schema, options, emit))
        .transpose()?;
    updated.characteristics = key
        .characteristics
        .map(|characteristics| characteristics.translate_with_warnings(schema, options, emit))
        .transpose()?;
    let mut constraints = vec![TableConstraint::ForeignKey(updated)];
    constraints.extend(match_full_guard(key)?);
    Ok(constraints)
}

/// The refusal of the exclusion constraint `exclude`.
pub(crate) fn exclusion_refusal(exclude: &dyn core::fmt::Display) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "{exclude} cannot be translated. An exclusion constraint enforces that no two rows \
         satisfy a comparison, which SQLite has no constraint for. Express it with a trigger that \
         raises, or with a unique index where the comparison is equality."
    ))
}

/// Translates an enforced table-level `CHECK`.
fn translate_check_constraint<DB: sql_traits::traits::DatabaseLike>(
    check_constraint: &sqlparser::ast::CheckConstraint,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<TableConstraint>, crate::errors::Error> {
    if check_constraint.enforced == Some(false) {
        return Ok(Vec::new());
    }
    let catalog_options = options.with_catalog_expression();
    let options = catalog_options.without_subqueries();
    let condition =
        sqlparser_expr_eval::minimal_parentheses(check_constraint.expr.as_ref().clone());
    let translated = super::check_roles::in_table(
        &|options, emit| condition.translate_with_warnings(schema, options, emit),
        &options,
        emit,
    )
    .and_then(|judged| {
        let Some(translated_expr) = judged else { return Ok(None) };
        refuse_clock_check(&check_constraint.expr, &translated_expr)?;
        Ok(Some(super::withheld::binding_readers(
            &check_constraint.expr,
            translated_expr,
            &options,
        )))
    });
    match translated {
        Ok(None) => Ok(Vec::new()),
        Ok(Some(translated_expr)) => {
            crate::impls::translator_impls::column_option::warn_no_inherit_dropped(
                "CHECK ... NO INHERIT",
                "CHECK",
                check_constraint.no_inherit,
                emit,
            );
            Ok(vec![TableConstraint::Check(sqlparser::ast::CheckConstraint {
                name: check_constraint.name.clone(),
                expr: Box::new(translated_expr),
                enforced: check_constraint.enforced,
                no_inherit: false,
                on_conflict: check_constraint.on_conflict,
            })])
        }
        Err(_) if options.is_remove_unsupported_check_constraints_enabled() => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Drops a constraint's `INCLUDE` list, reporting the loss.
///
/// `INCLUDE` adds non-key payload columns to the index behind the constraint
/// and changes no constraint semantics, so dropping it is result-neutral;
/// SQLite rejects the clause with `near "INCLUDE": syntax error`.
fn drop_include(
    kind: &str,
    include: &[Ident],
    emit: crate::warnings::WarningSink<'_>,
) -> Vec<Ident> {
    if !include.is_empty() {
        emit(crate::warnings::TranslationWarning::LossyDrop {
            construct: format!(
                "{kind} … INCLUDE ({})",
                include.iter().map(|column| column.value.as_str()).collect::<Vec<_>>().join(", ")
            ),
            reason: "INCLUDE adds non-key payload columns to the backing index and changes no \
                     constraint semantics. SQLite has no such clause."
                .to_owned(),
        });
    }
    Vec::new()
}
fn translate_index_columns<DB: sql_traits::traits::DatabaseLike>(
    columns: &[IndexColumn],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<IndexColumn>, crate::errors::Error> {
    columns.iter().map(|column| column.translate_with_warnings(schema, options, emit)).collect()
}

/// The CHECK that makes a composite `MATCH FULL` foreign key behave the way
/// PostgreSQL does, or `None` when the declaration needs none.
///
/// PostgreSQL's MATCH FULL says the key columns are either wholly NULL, which
/// exempts the row, or wholly non-NULL, which requires a match. SQLite parses
/// the MATCH clause and then always behaves as MATCH SIMPLE, where one NULL
/// anywhere exempts the row, so the mixture was accepted in silence. The
/// foreign key already gives both of PostgreSQL's cases; all that is missing
/// is refusing the mixture, which is what this CHECK does, and it covers
/// UPDATE as well as INSERT. Measured against PostgreSQL 17 and SQLite 3.46.0,
/// the pair accepts and refuses exactly the same rows.
///
/// One column needs nothing, since with a single column the two readings
/// coincide. `MATCH SIMPLE` and an absent clause are what SQLite already does.
fn match_full_guard(
    fk: &sqlparser::ast::ForeignKeyConstraint,
) -> Result<Option<TableConstraint>, crate::errors::Error> {
    match fk.match_kind {
        None | Some(ConstraintReferenceMatchKind::Simple) => return Ok(None),
        Some(ConstraintReferenceMatchKind::Partial) => {
            return Err(match_partial_not_supported_error());
        }
        Some(ConstraintReferenceMatchKind::Full) => {}
    }
    if fk.columns.len() < 2 {
        return Ok(None);
    }

    let all_null =
        fk.columns.iter().map(|column| is_null(Expr::Identifier(column.clone()))).reduce(and);
    let none_null =
        fk.columns.iter().map(|column| is_not_null(Expr::Identifier(column.clone()))).reduce(and);
    let (Some(all_null), Some(none_null)) = (all_null, none_null) else {
        return Ok(None);
    };

    Ok(Some(TableConstraint::Check(sqlparser::ast::CheckConstraint {
        // Named, because an anonymous CHECK reports its whole expression and
        // says nothing about the constraint it stands for.
        name: Some(Ident::new(guard_name(fk))),
        expr: Box::new(Expr::BinaryOp {
            left: Box::new(Expr::Nested(Box::new(all_null))),
            op: BinaryOperator::Or,
            right: Box::new(Expr::Nested(Box::new(none_null))),
        }),
        enforced: None,
        no_inherit: false,
        on_conflict: None,
    })))
}

/// `left AND right`.
fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
}

/// The guard's constraint name: the foreign key's own name when it has one,
/// and its column list otherwise. A CHECK name is scoped to its table, so the
/// table name is not needed to keep it unique.
fn guard_name(fk: &sqlparser::ast::ForeignKeyConstraint) -> String {
    let stem = fk.name.as_ref().map_or_else(
        || fk.columns.iter().map(|column| column.value.as_str()).collect::<Vec<_>>().join("_"),
        |name| name.value.clone(),
    );
    format!("{stem}_match_full")
}
