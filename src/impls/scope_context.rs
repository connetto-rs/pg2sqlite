//! The expr-eval [`Context`] over a translation's own scope.
//!
//! It resolves a column, a variable or a parameter from the statement's scope,
//! and a call or a scalar subquery from the types the statement settles, and
//! leaves operators, casts and the built-in calls to expr-eval's PostgreSQL
//! rules. [`DecidingContext`] extends it for a condition the acting role
//! decides.

use core::{convert::Infallible, ops::ControlFlow};

use sql_traits::{
    traits::{DataTypeLike as _, FunctionLike},
    utils::walk::walk_expressions,
};
use sqlparser::{
    ast::{BinaryOperator, DataType, Expr, Function, InTarget, Query},
    dialect::PostgreSqlDialect,
};
use sqlparser_expr_eval::{
    Builtin, Callee, CalleeKind, Context, Evaluation, Guarantees, NullInput, NullResult, Planning,
    QueryEvaluation, Raises, Resolved, Rows, TextRules, Type, Volatility, builtin_type, evaluate,
    function_volatility,
    sql_values::postgres::{BuiltinType, PgValue},
    syntax::{and_or_terms, is_reference, unnest},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{call_type_name, parse_type_name},
        function_helpers::{query_projection, string_literal_text},
        server_settings::readable_by_every_role,
        session_variable::{self, SessionRead},
        shared_helpers::{declared_in_scope, scalar_query_declared},
        translator_impls::sql_helper::{declared_helper, never_raises},
    },
    options::TranslationContext,
};

/// The scope expr-eval reads a translated expression's references in.
struct ScopeContext<'s, 'o, 'c, DB: sql_traits::traits::DatabaseLike> {
    schema: &'s DB,
    options: &'o TranslationContext<'c, DB>,
}

/// The type PostgreSQL gives `expr`, as far as the statement settles it.
///
/// # Errors
///
/// Returns the refusal a reference in `expr` raises when its scope cannot be
/// read.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn expression_type<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Type>, Error> {
    Ok(expression_evaluation(expr, schema, options)?.ty().cloned())
}

/// The outcomes PostgreSQL permits for `expr` in the statement's scope.
///
/// # Errors
///
/// Returns a reference's scope refusal.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn expression_evaluation<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Evaluation, Error> {
    evaluate(expr, &PostgreSqlDialect {}, &mut ScopeContext { schema, options }, &Guarantees::new())
}

/// Normalizes literal casts in the expression's own scope.
pub(crate) fn bare_literals<DB: sql_traits::traits::DatabaseLike>(
    expression: Expr,
    destination: Option<&DataType>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    sqlparser_expr_eval::bare_literals(
        expression,
        destination,
        &mut ScopeContext { schema, options },
    )
}

/// Whether `expr` may hold an infinity once SQLite's date functions read it.
/// Text holds none in PostgreSQL but reads as one here, and so may a value of
/// a type the statement does not settle.
pub(crate) fn may_hold_infinity<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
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

/// Always `value`.
fn boolean(value: bool) -> Evaluation {
    Evaluation::known(PgValue::Boolean(value), Type::Builtin(BuiltinType::Boolean))
}

/// The evaluator builtin named by a call.
fn builtin(function: &Function) -> Option<Builtin> {
    let name = crate::impls::object_name::postgres_catalog_function_name(&function.name)?;
    Builtin::from_postgres_name(&name)
}

/// The scope a condition the acting role decides is read in, the
/// translation's scope where a node standing for a parameter or a call reads
/// what `bound` answers, a session read the replica answers with a literal
/// reads that literal, a subquery selecting from nothing returns its one
/// row, and an `OR` and each `AND` term of it run left to right.
pub(crate) struct DecidingContext<'d, 'c, DB: sql_traits::traits::DatabaseLike> {
    scope: ScopeContext<'d, 'd, 'c, DB>,
    bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
}

impl<'d, 'c, DB: sql_traits::traits::DatabaseLike> DecidingContext<'d, 'c, DB> {
    /// The deciding scope of `schema` under `options`, where `bound` answers
    /// what a node standing for a parameter or a call reads.
    pub(crate) fn new(
        schema: &'d DB,
        options: &'d TranslationContext<'c, DB>,
        bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
    ) -> Self {
        Self { scope: ScopeContext { schema, options }, bound }
    }

    /// What `node`, which stands for `read`, evaluates to, `read` cast to the
    /// type `node` casts to as PostgreSQL converts an argument to its
    /// parameter's type.
    fn bound_evaluation(&mut self, node: &Expr, read: &Expr) -> Result<Evaluation, Error> {
        let converted;
        let read = match node {
            Expr::Cast { kind, data_type, format, .. } => {
                converted = Expr::Cast {
                    kind: kind.clone(),
                    expr: Box::new(read.clone()),
                    data_type: data_type.clone(),
                    format: format.clone(),
                };
                &converted
            }
            _ => read,
        };
        evaluate(read, &PostgreSqlDialect {}, self, &Guarantees::new())
    }

    /// The literal the session read `node` answers on every request the
    /// replica serves, and a text never `NULL` and never raising for a read
    /// of PostgreSQL's own setting every role reads.
    fn session_answer(&self, node: &Expr) -> Option<Evaluation> {
        let read = session_variable::session_read(node)?;
        // A read the replica cannot answer stays, and its translation refuses
        // it.
        let Ok(Expr::Value(answer)) =
            session_variable::translate_session_read(&read, self.scope.schema, self.scope.options)
        else {
            return match read {
                SessionRead::ServerSetting(name) if readable_by_every_role(&name) => {
                    Some(
                        Evaluation::unknown(Type::Builtin(BuiltinType::Text))
                            .with_null(false)
                            .with_raises(Raises::Never),
                    )
                }
                _ => None,
            };
        };
        let text = PgValue::Text(string_literal_text(&answer.value)?.to_owned());
        Some(match read {
            SessionRead::ActingRole(_) | SessionRead::LoginRole => {
                Evaluation::known(text, Type::Builtin(BuiltinType::Name))
                    .with_collation(TextRules::C)
            }
            SessionRead::SelectedRole | SessionRead::Setting(_) | SessionRead::ServerSetting(_) => {
                Evaluation::known(text, Type::Builtin(BuiltinType::Text))
            }
        })
    }

    /// The boolean the `AND` chain of `left` and `right` answers, or the `OR`
    /// chain when `and` is `false`, as PostgreSQL runs the terms left to
    /// right up to the first deciding one. That is the deciding boolean once
    /// a term answers it and no term left of it may raise, and the other one
    /// once every term answers the other one.
    ///
    /// # Errors
    ///
    /// Returns the refusal resolving a call in a term raises.
    fn ordered_chain(
        &mut self,
        left: &Expr,
        right: &Expr,
        and: bool,
    ) -> Result<Option<Evaluation>, Error> {
        let deciding = !and;
        let mut undecided = false;
        for term in and_or_terms(left, right, and) {
            let evaluation = if and {
                evaluate(term, &PostgreSqlDialect {}, self, &Guarantees::new())?
            } else {
                self.disjunct(term)?
            };
            match evaluation.constant() {
                Some(&PgValue::Boolean(value)) if value == deciding => {
                    return Ok(Some(boolean(deciding)));
                }
                Some(&PgValue::Boolean(_)) => {}
                _ if evaluation.may_raise() => return Ok(None),
                _ => undecided = true,
            }
        }
        Ok((!undecided).then(|| boolean(!deciding)))
    }

    /// What `term` of an `OR` evaluates to. PostgreSQL splits only an `AND`
    /// at the top of a condition into quals it orders by cost, so an `AND`
    /// term runs left to right.
    ///
    /// # Errors
    ///
    /// Returns the refusal resolving a call in `term` raises.
    pub(crate) fn disjunct(&mut self, term: &Expr) -> Result<Evaluation, Error> {
        if let Expr::BinaryOp { left, op: BinaryOperator::And, right } = unnest(term)
            && let Some(evaluation) = self.ordered_chain(left, right, true)?
        {
            return Ok(evaluation);
        }
        evaluate(term, &PostgreSqlDialect {}, self, &Guarantees::new())
    }

    /// How PostgreSQL plans `argument` where an inlined helper reads it, as a
    /// constant when it is built of literals and immutable calls alone.
    ///
    /// # Errors
    ///
    /// Returns the refusal resolving a call in `argument` raises.
    fn argument_planning(&mut self, argument: &Expr) -> Result<Planning, Error> {
        let opaque = walk_expressions(argument, |node| {
            if is_reference(node)
                || matches!(
                    node,
                    Expr::Subquery(_)
                        | Expr::Exists { .. }
                        | Expr::In { target: InTarget::Subquery(_) | InTarget::Table { .. }, .. }
                )
            {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break();
        if opaque {
            return Ok(Planning::RunTime);
        }
        let volatility = function_volatility(argument, &PostgreSqlDialect {}, self)?;
        Ok(if volatility == Volatility::Immutable { Planning::Constant } else { Planning::RunTime })
    }

    /// Whether `expr` calls a function that is neither a built-in expr-eval
    /// reads, a session read nor a declared function returning one row, so
    /// may return a set of rows.
    fn may_return_set(&self, expr: &Expr) -> bool {
        walk_expressions(expr, |node| {
            match node {
                Expr::Function(call)
                    if builtin(call).is_none()
                        && session_variable::session_read_of_function(call).is_none()
                        && !matches!(
                            declared_helper(&call.name, self.scope.schema, self.scope.options),
                            Ok(Some(helper)) if !helper.returns_set()
                        ) =>
                {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        })
        .is_break()
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Context for DecidingContext<'_, '_, DB> {
    type Reference = String;
    type Type = Infallible;
    type Operator = Infallible;
    type Function = Infallible;
    type Cast = Infallible;
    type OperatorFamily = Infallible;
    type Error = Error;

    fn reference(&mut self, expression: &Expr) -> Result<Option<Resolved<String>>, Error> {
        self.scope.reference(expression)
    }

    fn callees(&mut self, call: &Function) -> Result<Vec<Callee>, Error> {
        let mut callees = self.scope.callees(call)?;
        let (schema, options) = (self.scope.schema, self.scope.options);
        if let Ok(Some(helper)) = declared_helper(&call.name, schema, options)
            && never_raises(&call.name, helper, schema, options)
        {
            for callee in &mut callees {
                callee.error = false;
            }
        }
        Ok(callees)
    }

    fn expression(&mut self, expression: &Expr) -> Result<Option<Evaluation>, Error> {
        if let Some(read) = (self.bound)(expression) {
            return self.bound_evaluation(expression, read).map(Some);
        }
        if let Expr::BinaryOp { left, op: BinaryOperator::Or, right } = expression {
            return self.ordered_chain(left, right, false);
        }
        Ok(self.session_answer(expression))
    }

    fn planning(&mut self, expression: &Expr) -> Result<Planning, Error> {
        if let Some(argument) = (self.bound)(expression) {
            return self.argument_planning(argument);
        }
        Ok(match expression {
            // A statement parameter, which a custom plan binds as a constant
            // and a generic plan reads at run time.
            Expr::Value(_) => Planning::MaybeConstant,
            // A column, and a session read, which is stable.
            _ => Planning::RunTime,
        })
    }

    fn query(
        &mut self,
        query: &Query,
        guarantees: &Guarantees<String>,
    ) -> Result<QueryEvaluation, Error> {
        let Some(projected) =
            query_projection(query).filter(|projected| !self.may_return_set(projected))
        else {
            return Ok(QueryEvaluation::unknown());
        };
        let column = evaluate(projected, &PostgreSqlDialect {}, self, guarantees)?;
        let error = column.may_raise();
        Ok(QueryEvaluation::new(Rows::ONE, Some(vec![column]), error))
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Context for ScopeContext<'_, '_, '_, DB> {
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
                        builtin_type(column.data_type().spelled(self.schema).as_ref())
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
                    builtin_type(column.data_type().spelled(self.schema).as_ref())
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
