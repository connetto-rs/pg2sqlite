//! Submodule defining a schema for the translation between `PostgreSQL` and
//! `SQLite`.

use sql_traits::{
    structs::{IdentifierCase, TargetName},
    traits::{DatabaseLike, FunctionLike},
};
use sqlparser::ast::{ObjectName, ObjectNamePart};
use sqlparser_plpgsql::{
    embedded::Block,
    namespace::{FunctionKind, Signature},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, impls::unlabelled_body::unlabelled_body};

/// Trait to define a schema for the translation between `PostgreSQL` and
/// `SQLite`.
pub trait Schema: DatabaseLike {
    /// Returns the PL/pgSQL body of the function a trigger's `EXECUTE
    /// FUNCTION` names, as a statement tree, if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::LookupError`] if the schema cannot tell whether the
    /// function the name reaches is a procedure, and
    /// [`Error::TranslationRefusal`] if the body is not PL/pgSQL or an SQL
    /// statement in it does not parse.
    fn trigger_function_body(&self, name: &ObjectName) -> Result<Option<Block>, Error> {
        let Some(function) = trigger_function(self, name)? else { return Ok(None) };
        let Some(text) = function.body() else { return Ok(None) };
        // Trigger lookup resolves functions taking no arguments.
        let signature = Signature {
            name: function.stored_name().into_owned(),
            parameters: Vec::new(),
            kind: FunctionKind::Trigger,
        };
        unlabelled_body(&signature, text, |error| {
            Error::unsupported_source_syntax(format!(
                "Failed to parse trigger function '{name}' body: {error}"
            ))
        })
        .map(Some)
    }
}

/// Returns the function a trigger's `EXECUTE FUNCTION` names, if it exists,
/// found as PostgreSQL does with a lookup that only a function taking no
/// arguments answers.
///
/// # Errors
///
/// Returns [`Error::LookupError`] if the schema cannot tell whether the
/// function the name reaches is a procedure.
pub(crate) fn trigger_function<'s, S: DatabaseLike>(
    schema: &'s S,
    name: &ObjectName,
) -> Result<Option<&'s S::Function>, Error> {
    if lookup_target(name).is_none() {
        return Ok(None);
    }
    Ok(schema.resolve_trigger_function(name, IdentifierCase::AsWritten)?)
}

/// Reads a written function or relation reference as the name to resolve,
/// keeping each part spelled as the statement wrote it so that quoting
/// decides whether the part folds and an unqualified name goes through the
/// search path.
///
/// Returns [`None`] for a reference no catalog lookup can answer: a part built
/// while the statement runs, or a name reaching past a schema into another
/// catalog.
pub(crate) fn lookup_target(name: &ObjectName) -> Option<TargetName<'_>> {
    fn written(part: &ObjectNamePart) -> Option<(&str, bool)> {
        match part {
            ObjectNamePart::Identifier(ident) => {
                Some((ident.value.as_str(), ident.quote_style.is_some()))
            }
            ObjectNamePart::Function(_) => None,
        }
    }

    match name.0.as_slice() {
        [function] => {
            let (value, quoted) = written(function)?;
            Some(TargetName::new(value, quoted))
        }
        [schema, function] => {
            let (schema_value, schema_quoted) = written(schema)?;
            let (value, quoted) = written(function)?;
            Some(TargetName::new(value, quoted).with_schema(schema_value, schema_quoted))
        }
        _ => None,
    }
}

impl<S: DatabaseLike> Schema for S {}
