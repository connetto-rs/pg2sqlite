//! The collation PostgreSQL runs a comparison under, derived by sql-traits
//! over the column references the translation's scope resolves.

use alloc::borrow::Cow;
use core::fmt::Display;

use sql_traits::{
    structs::{DerivedCollation, ParserDB, ResolvedReference, text_rules_of},
    traits::{ColumnCollation, DatabaseLike},
};
use sqlparser::ast::{DataType, Expr};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{arms_common_type, declared_type_name, owned_type_name, parse_type_name},
        shared_helpers::{
            ColumnDeclaration, DeclaredCollation, function_arg_expr, inspect_combined_in_scope,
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
pub(crate) fn comparison_collation(
    operands: &[&Expr],
    schema: &ParserDB,
    options: &TranslationContext<'_>,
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

/// The type and collation of the column or parameter `reference` names. A
/// parameter of unknown type, a column whose definition the scope cannot
/// inspect, such as one of a table the translation never saw, and a name the
/// scope declines by rule, such as `rowid`, have the database default
/// collation.
fn resolved_reference(
    reference: &Expr,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<ResolvedReference<'static, ParserDB>, Error> {
    let default = || {
        ResolvedReference {
            data_type: Cow::Owned(DataType::Unspecified),
            collation: ColumnCollation::DatabaseDefault,
        }
    };
    if let Expr::Value(value) = reference {
        return Ok(options.parameter_type(&value.value).map_or_else(default, |data_type| {
            ResolvedReference {
                data_type: Cow::Owned(data_type.clone()),
                collation: ColumnCollation::DatabaseDefault,
            }
        }));
    }
    let carried = inspect_combined_in_scope(
        reference,
        schema,
        options,
        |column| {
            Some(Carried {
                type_name: Some(declared_type_name(column)),
                collation: declared_collation(column, schema, options),
            })
        },
        |expression, schema, options| {
            Ok(Some(Carried {
                type_name: owned_type_name(expression, schema, options)?,
                collation: comparison_collation(&[expression], schema, options)
                    .map(|derived| derived.collation),
            }))
        },
        &|arms| settled_arms(arms, schema),
    )?;
    let Some(Carried { type_name, collation }) = carried else { return Ok(default()) };
    let data_type = type_name.as_deref().and_then(parse_type_name).unwrap_or(DataType::Unspecified);
    Ok(ResolvedReference { data_type: Cow::Owned(data_type), collation: collation? })
}

/// The collation `column` declares, a column of a function called in `FROM`
/// taking the collation of the arguments the call writes.
fn declared_collation(
    column: &ColumnDeclaration<'_>,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<ColumnCollation<'static>, Error> {
    Ok(match column.collation() {
        DeclaredCollation::TypeDefault => ColumnCollation::DatabaseDefault,
        DeclaredCollation::Named(name) => schema.collation_named(name).into_owned(),
        DeclaredCollation::Call { arguments, scope } => {
            let arguments: Vec<&Expr> = arguments.iter().filter_map(function_arg_expr).collect();
            comparison_collation(&arguments, schema, &options.with_definition_scope(*scope))?
                .collation
        }
        DeclaredCollation::Unnamed => ColumnCollation::Unknown,
    })
}

/// The type and collation the arms of a set operation, or the rows of a
/// `VALUES` list, settle on. A collation other than the default wins over
/// it, and two different ones leave none.
fn settled_arms(arms: Vec<Option<Carried>>, schema: &ParserDB) -> Option<Carried> {
    let arms: Vec<Carried> = arms.into_iter().collect::<Option<_>>()?;
    let mut collation = Ok(ColumnCollation::DatabaseDefault);
    let mut type_names = Vec::with_capacity(arms.len());
    for arm in arms {
        type_names.push(arm.type_name);
        collation = match (collation, arm.collation) {
            (Err(error), _) | (_, Err(error)) => Err(error),
            (Ok(ColumnCollation::DatabaseDefault), Ok(other)) => Ok(other),
            (Ok(settled), Ok(other))
                if other == ColumnCollation::DatabaseDefault || other == settled =>
            {
                Ok(settled)
            }
            (Ok(_), Ok(_)) => Ok(ColumnCollation::Unknown),
        };
    }
    Some(Carried { type_name: arms_common_type(schema)(type_names), collation })
}
