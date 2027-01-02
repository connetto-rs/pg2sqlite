//! The collation PostgreSQL runs a comparison under, derived by sql-traits
//! over the column references the translation's scope resolves.

use alloc::borrow::Cow;
use core::fmt::Display;

use sql_traits::{
    structs::{DerivedCollation, ResolvedReference, text_rules_of},
    traits::ColumnCollation,
};
use sqlparser::ast::{DataType, Expr, SetOperator, SetQuantifier};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{arms_common_type, declared_type_name, owned_type_name, parse_type_name},
        shared_helpers::{
            ColumnDeclaration, Combination, DeclaredCollation, function_arg_expr,
            inspect_combined_in_scope,
        },
    },
    options::TranslationContext,
};

/// The collation a comparison over `operands` runs under.
///
/// # Errors
///
/// Propagates the refusals and lookup errors resolving a reference, a call,
/// an operator or a cast raises.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn comparison_collation<DB: sql_traits::traits::DatabaseLike>(
    operands: &[&Expr],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<DerivedCollation, Error> {
    text_rules_of(operands, schema, |reference| {
        resolved_reference(reference, schema, options).map(Some)
    })
}

/// The refusal of `construct` under a collation PostgreSQL cannot settle.
pub(crate) fn undetermined_collation(construct: &dyn Display) -> Error {
    Error::forward_refusal(format!(
        "PostgreSQL could not determine which collation to use for {construct}, because its \
         operands carry two different implicit collations, or a collation the schema does not \
         create, so how it compares text is unknown. Name the collation with COLLATE on one \
         operand."
    ))
}

/// What the scope settles for a reference, its type name and its collation.
struct Carried {
    type_name: Option<String>,
    collation: Result<ColumnCollation<'static>, Error>,
}

/// The type and collation of the column `reference` names. A parameter, a
/// column whose definition the scope cannot inspect, such as one of a table
/// the translation never saw, and a name the scope declines by rule, such as
/// `rowid`, have the database default collation.
fn resolved_reference<DB: sql_traits::traits::DatabaseLike>(
    reference: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<ResolvedReference<'static, DB>, Error> {
    let default = || {
        ResolvedReference {
            data_type: Cow::Owned(
                crate::impls::type_kind::written_type(&DataType::Unspecified, schema).into_owned(),
            ),
            collation: ColumnCollation::DatabaseDefault,
        }
    };
    if matches!(reference, Expr::Value(_)) {
        return Ok(default());
    }
    let carried = inspect_combined_in_scope(
        reference,
        schema,
        options,
        |column| {
            Some(Carried {
                type_name: Some(declared_type_name(column, schema)),
                collation: declared_collation(column, schema),
            })
        },
        |expression, schema, options| {
            Ok(Some(Carried {
                type_name: owned_type_name(expression, schema, options)?,
                collation: options
                    .kept_answer(
                        expression,
                        schema,
                        |answers| &answers.collations,
                        || comparison_collation(&[expression], schema, options),
                    )
                    .map(|derived| derived.collation),
            }))
        },
        &|combination, arms| settled_arms(combination, arms, schema),
    )?;
    let Some(Carried { type_name, collation }) = carried else { return Ok(default()) };
    let data_type = type_name.as_deref().and_then(parse_type_name).unwrap_or(DataType::Unspecified);
    Ok(ResolvedReference {
        data_type: Cow::Owned(
            crate::impls::type_kind::written_type(&data_type, schema).into_owned(),
        ),
        collation: collation?,
    })
}

/// The collation `column` declares, a column of a function called in `FROM`
/// taking the collation of the arguments the call writes.
fn declared_collation<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDeclaration<'_, DB>,
    schema: &DB,
) -> Result<ColumnCollation<'static>, Error> {
    Ok(match column.collation() {
        DeclaredCollation::TypeDefault => ColumnCollation::DatabaseDefault,
        DeclaredCollation::Named(name) => schema.collation_named(name).into_owned(),
        DeclaredCollation::Call { arguments, scope, home } => {
            home.kept_call_collation(arguments, schema, || {
                let arguments: Vec<&Expr> =
                    arguments.iter().filter_map(function_arg_expr).collect();
                comparison_collation(&arguments, schema, &home.defining(None, *scope))
            })?
            .collation
        }
        DeclaredCollation::Unnamed => ColumnCollation::Unknown,
    })
}

/// The type and collation the arms `combination` combines settle on.
fn settled_arms<DB: sql_traits::traits::DatabaseLike>(
    combination: Combination,
    arms: Vec<Option<Carried>>,
    schema: &DB,
) -> Option<Carried> {
    let arms: Vec<Carried> = arms.into_iter().collect::<Option<_>>()?;
    let (type_names, collations): (Vec<_>, Vec<_>) =
        arms.into_iter().map(|arm| (arm.type_name, arm.collation)).unzip();
    let collation = collations
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map(|collations| settled_collation(combination, collations));
    Some(Carried { type_name: arms_common_type(schema)(combination, type_names), collation })
}

/// The collation arms carrying `collations` settle on when `combination`
/// combines them. An arm without a collation leaves it to the others, and a
/// collation other than the default wins over the default. Two different
/// ones leave none under a `UNION ALL` or a `VALUES` list, and an unknown one
/// under the other combinations, which PostgreSQL refuses.
fn settled_collation(
    combination: Combination,
    collations: Vec<ColumnCollation<'static>>,
) -> ColumnCollation<'static> {
    let mut settled = ColumnCollation::Absent;
    for collation in collations {
        settled = match (settled, collation) {
            (_, ColumnCollation::Unknown) => return ColumnCollation::Unknown,
            (settled, ColumnCollation::Absent) => settled,
            (ColumnCollation::Absent | ColumnCollation::DatabaseDefault, other) => other,
            (settled, other) if other == ColumnCollation::DatabaseDefault || other == settled => {
                settled
            }
            _ => {
                let leaves_none = matches!(
                    combination,
                    Combination::Values
                        | Combination::SetOperation {
                            operator: SetOperator::Union,
                            quantifier: SetQuantifier::All,
                        }
                );
                return if leaves_none {
                    ColumnCollation::Absent
                } else {
                    ColumnCollation::Unknown
                };
            }
        };
    }
    settled
}
