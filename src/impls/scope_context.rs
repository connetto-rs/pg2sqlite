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
    Builtin, Callee, CalleeKind, Context, Evaluation, Guarantees, NullInput, NullResult,
    PostgreSqlOptions, Resolved, Type, Volatility, builtin_type, evaluate,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{call_type_name, parse_type_name},
        shared_helpers::{declared_in_scope, scalar_query_declared},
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
    Ok(expression_evaluation(expr, schema, options)?.ty().cloned())
}

/// The outcomes PostgreSQL permits for `expr` in the statement's scope.
///
/// # Errors
///
/// Returns a reference's scope refusal.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn expression_evaluation(
    expr: &Expr,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Evaluation, Error> {
    evaluate(
        expr,
        &PostgreSqlDialect {},
        &PostgreSqlOptions::default(),
        &mut ScopeContext { schema, options },
        &Guarantees::new(),
    )
}

/// Whether `expr` may hold an infinity once SQLite's date functions read it.
/// Text holds none in PostgreSQL but reads as one here, and so may a value of
/// a type the statement does not settle.
pub(crate) fn may_hold_infinity(
    expr: &Expr,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> bool {
    use sql_values::postgres::BuiltinType::{
        Bigint, Date, DoublePrecision, Integer, Interval, Numeric, Real, Smallint, Time, TimeTz,
        Timestamp, TimestampTz, Unknown,
    };
    let Ok(evaluation) = expression_evaluation(expr, schema, options) else {
        return true;
    };
    let modelled = matches!(
        evaluation.ty(),
        Some(Type::Builtin(
            Unknown
                | Date
                | Time(_)
                | TimeTz(_)
                | Timestamp(_)
                | TimestampTz(_)
                | Interval(_)
                | Smallint
                | Integer
                | Bigint
                | Numeric(_)
                | Real
                | DoublePrecision
        ))
    );
    !evaluation.is_always_null() && (!modelled || evaluation.may_be_infinite())
}

/// The evaluator builtin named by a call.
fn builtin(function: &Function) -> Option<Builtin> {
    let name = crate::impls::object_name::postgres_catalog_function_name(&function.name)?;
    Builtin::from_postgres_name(&name)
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
        let evaluation = match expression {
            Expr::Value(value) => {
                self.options
                    .parameter_type(&value.value)
                    .and_then(builtin_type)
                    .map(|ty| Evaluation::unknown(Type::Builtin(ty)))
            }
            _ => {
                declared_in_scope(
                    expression,
                    self.schema,
                    self.options,
                    |column| {
                        builtin_type(column.data_type())
                            .map(|ty| Evaluation::unknown(Type::Builtin(ty)))
                    },
                    |expression, schema, options| {
                        expression_evaluation(expression, schema, options).map(Some)
                    },
                )?
            }
        };
        Ok(evaluation.map(|evaluation| Resolved { reference: expression.to_string(), evaluation }))
    }

    fn callees(&mut self, call: &Function) -> Result<Vec<Callee>, Error> {
        let builtin = builtin(call);
        let returns = call_type_name(call, self.schema, self.options)
            .ok()
            .flatten()
            .and_then(|name| parse_type_name(&name))
            .and_then(|data_type| builtin_type(&data_type))
            .map(|ty| {
                if matches!(ty, sql_values::postgres::BuiltinType::Numeric(_)) {
                    Type::Builtin(sql_values::postgres::BuiltinType::Numeric(None))
                } else {
                    Type::Builtin(ty)
                }
            });
        Ok(vec![Callee::new(
            builtin,
            NullInput::CalledOnNull(Vec::new()),
            NullResult::AnyInput,
            if builtin.is_some() { Volatility::Immutable } else { Volatility::Volatile },
            if matches!(
                builtin,
                Some(Builtin::Count | Builtin::Min | Builtin::Max | Builtin::Avg | Builtin::Sum)
            ) {
                CalleeKind::Aggregate
            } else {
                CalleeKind::Normal
            },
            returns,
            false,
            true,
            false,
            0,
        )])
    }

    fn expression(&mut self, expression: &Expr) -> Result<Option<Evaluation>, Error> {
        if let Expr::Subquery(query) = expression {
            return scalar_query_declared(
                query,
                self.schema,
                self.options,
                |column| {
                    builtin_type(column.data_type())
                        .map(|ty| Evaluation::unknown(Type::Builtin(ty)))
                },
                |expression, schema, options| {
                    expression_evaluation(expression, schema, options).map(Some)
                },
            );
        }
        Ok(None)
    }
}
