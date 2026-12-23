//! The function a trigger's `EXECUTE FUNCTION` names, and its PL/pgSQL body.

use sql_traits::{
    structs::IdentifierCase,
    traits::{DatabaseLike, FunctionLike},
};
use sqlparser::ast::ObjectName;
use sqlparser_plpgsql::{
    embedded::Block,
    namespace::{FunctionKind, Signature},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{object_name::lookup_target, unlabelled_body::unlabelled_body},
};

/// Returns the PL/pgSQL body of the function a trigger's `EXECUTE FUNCTION`
/// names in `schema`, as a statement tree, if it exists.
///
/// # Errors
///
/// Returns [`Error::LookupError`] if the schema cannot tell whether the
/// function the name reaches is a procedure, and
/// [`Error::TranslationRefusal`] if the body is not PL/pgSQL or an SQL
/// statement in it does not parse.
pub(crate) fn trigger_function_body<DB: DatabaseLike>(
    schema: &DB,
    name: &ObjectName,
) -> Result<Option<Block>, Error> {
    let Some(function) = trigger_function(schema, name)? else { return Ok(None) };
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

/// Returns the function a trigger's `EXECUTE FUNCTION` names, if it exists,
/// found as PostgreSQL does with a lookup that only a function taking no
/// arguments answers.
///
/// # Errors
///
/// Returns [`Error::LookupError`] if the schema cannot tell whether the
/// function the name reaches is a procedure.
pub(crate) fn trigger_function<'s, DB: DatabaseLike>(
    schema: &'s DB,
    name: &ObjectName,
) -> Result<Option<&'s DB::Function>, Error> {
    if lookup_target(name).is_none() {
        return Ok(None);
    }
    Ok(schema.resolve_trigger_function(name, IdentifierCase::AsWritten)?)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{
        ast::{Ident, ObjectName},
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    use super::trigger_function_body;

    /// PostgreSQL refuses each of these bodies when the function is created,
    /// so only the parsed catalog can hold one.
    #[test]
    fn a_body_that_does_not_read_is_reported() {
        for (name, body) in [
            ("trg_missing_begin", "SELECT 1;"),
            ("trg_missing_end", "BEGIN\n    SELECT 1;"),
            ("trg_parse_error", "BEGIN\n    SELECT FROM;\nEND;"),
            ("trg_tokenize_error", "BEGIN\n    SELECT \"unterminated;\nEND;"),
        ] {
            let sql = format!(
                "CREATE FUNCTION {name}() RETURNS trigger AS $$\n{body}\n$$ LANGUAGE plpgsql;"
            );
            let statements =
                Parser::parse_sql(&PostgreSqlDialect {}, &sql).expect("the function parses");
            let schema = ParserDB::from_statements(statements, "test".to_string())
                .expect("the schema builds");
            let error = trigger_function_body(&schema, &ObjectName::from(vec![Ident::new(name)]))
                .expect_err("the body does not read");
            assert!(
                error
                    .to_string()
                    .contains(&format!("Failed to parse trigger function '{name}' body")),
                "{name}: {error}"
            );
        }
    }
}
