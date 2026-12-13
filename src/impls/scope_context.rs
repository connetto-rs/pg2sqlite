//! The expr-eval [`Context`] over a translation's own scope.
//!
//! It resolves a column, a variable or a parameter from the statement's scope,
//! and a call or a scalar subquery from the types the statement settles, and
//! leaves operators, casts and the built-in calls to expr-eval's PostgreSQL
//! rules.

use core::convert::Infallible;

use sql_traits::structs::ParserDB;
use sqlparser::{
    ast::{Expr, Function},
    dialect::PostgreSqlDialect,
};
use sqlparser_expr_eval::{
    Callee, Context, Evaluation, Guarantees, PostgreSqlOptions, Resolved, Type, builtin_type,
    evaluate,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{parse_type_name, type_name},
        shared_helpers::declared_in_scope,
    },
    options::TranslationContext,
};

/// The scope expr-eval reads a translated expression's references in.
struct ScopeContext<'s, 'o, 'c> {
    schema: &'s ParserDB,
    options: &'o TranslationContext<'c>,
}

/// The type PostgreSQL gives `expr`, as far as the statement settles it.
///
/// # Errors
///
/// Returns the refusal a reference in `expr` raises when its scope cannot be
/// read.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn expression_type(
    expr: &Expr,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<Type>, Error> {
    let evaluation = evaluate(
        expr,
        &PostgreSqlDialect {},
        &PostgreSqlOptions::default(),
        &mut ScopeContext { schema, options },
        &Guarantees::new(),
    )?;
    Ok(evaluation.ty().cloned())
}

impl Context for ScopeContext<'_, '_, '_> {
    type Reference = String;
    type Type = Infallible;
    type Operator = Infallible;
    type Function = Infallible;
    type Cast = Infallible;
    type OperatorFamily = Infallible;
    type Error = Error;

    fn reference(&mut self, expression: &Expr) -> Result<Option<Resolved<String>>, Error> {
        let ty = match expression {
            Expr::Value(value) => {
                self.options.parameter_type(&value.value).and_then(builtin_type).map(Type::Builtin)
            }
            _ => {
                declared_in_scope(
                    expression,
                    self.schema,
                    self.options,
                    |column| builtin_type(column.data_type()).map(Type::Builtin),
                    expression_type,
                )?
            }
        };
        Ok(ty.map(|ty| {
            Resolved { reference: expression.to_string(), evaluation: Evaluation::unknown(ty) }
        }))
    }

    fn callees(&mut self, _call: &Function) -> Result<Vec<Callee>, Error> {
        Ok(Vec::new())
    }

    fn expression(&mut self, expression: &Expr) -> Result<Option<Evaluation>, Error> {
        if !matches!(expression, Expr::Function(_) | Expr::Subquery(_)) {
            return Ok(None);
        }
        // A type the statement cannot settle leaves the node to expr-eval, so
        // the expression's own translation raises the refusal it earns.
        Ok(type_name(expression, self.schema, self.options)
            .ok()
            .flatten()
            .and_then(|name| parse_type_name(&name))
            .and_then(|data_type| builtin_type(&data_type))
            .map(|ty| Evaluation::unknown(Type::Builtin(ty))))
    }
}
