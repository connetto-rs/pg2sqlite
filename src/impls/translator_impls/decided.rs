//! The conditions the acting role decides, written as their value, as
//! PostgreSQL plans a statement for them: the body of a helper, naming no
//! relation, for the arguments it is called with, and a policy's condition.
//!
//! A condition is decided where expr-eval reads it as one boolean on every
//! request, never `NULL` and never raising, in the scope
//! [`DecidingContext`] reads it in. A call in a policy's condition to a
//! helper whose body reads no relation reads the expression it expands to. A
//! branch a decided condition rules out is dropped before any call in it is
//! expanded or refused. An `AND` or `OR` whose decided operand leaves it the
//! value of its other operand, a boolean, is written as that operand. A
//! `CASE` is decided only where the branch left has the type its branches
//! share.
//!
//! PostgreSQL checks `EXECUTE` on every function a statement calls before
//! running any branch of it, and runs a helper's statement under a plan kept
//! for any argument once it has run a few times. Every call a dropped branch
//! makes is therefore handed to the caller's privilege check.

use core::ops::ControlFlow;

use sql_traits::utils::walk::walk_expressions;
use sqlparser::{
    ast::{
        BinaryOperator, CaseWhen, Expr, Function, Value, helpers::attached_token::AttachedToken,
    },
    dialect::PostgreSqlDialect,
};
use sqlparser_expr_eval::{
    Evaluation, Guarantees, evaluate, evaluate_comparison, sql_values::postgres::PgValue,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{common_type, type_name},
        scope_context::DecidingContext,
    },
    options::TranslationContext,
};

/// What decides the conditions of one helper's body or one policy's
/// condition.
pub(crate) struct Decider<'d, 'o, DB: sql_traits::traits::DatabaseLike> {
    pub(crate) schema: &'d DB,
    pub(crate) options: &'d TranslationContext<'o, DB>,
    /// What a node of the condition reads, for a node standing for a
    /// parameter or a call.
    pub(crate) bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
}

impl<'d, 'o, DB: sql_traits::traits::DatabaseLike> Decider<'d, 'o, DB> {
    /// Writes `expr` as its value when it is a decided condition, as the arms
    /// its decided conditions leave when it is a `CASE`, and as its boolean
    /// operand when it is an `AND` or `OR` whose other operand is decided and
    /// leaves it that operand's value.
    ///
    /// # Errors
    ///
    /// Propagates what `check` answers for a call a dropped branch makes, and
    /// a failure to type a `CASE` or a kept operand.
    pub(crate) fn fold(
        &self,
        expr: &mut Expr,
        check: &mut dyn FnMut(&Function) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Expr::Case { operand, conditions, else_result, .. } = &*expr {
            if let Some(folded) =
                self.fold_case(operand.as_deref(), conditions, else_result.as_deref(), check)?
            {
                *expr = folded;
            }
            return Ok(());
        }
        if is_boolean_literal(expr) {
            return Ok(());
        }
        match self.truth(expr) {
            Some(value) => {
                check_calls(expr, check)?;
                *expr = Expr::Value(Value::Boolean(value).into());
                Ok(())
            }
            None => self.fold_neutral(expr, check),
        }
    }

    /// [`Decider::fold`] for an `AND` with a decided `TRUE` operand or an
    /// `OR` with a decided `FALSE` operand, which is written as its other
    /// operand where that operand is a boolean.
    fn fold_neutral(
        &self,
        expr: &mut Expr,
        check: &mut dyn FnMut(&Function) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Expr::BinaryOp { left, op, right } = expr else { return Ok(()) };
        let neutral = match op {
            BinaryOperator::And => true,
            BinaryOperator::Or => false,
            _ => return Ok(()),
        };
        let decide = |operand: &Expr| {
            if neutral { self.truth(operand) } else { self.disjunct_truth(operand) }
        };
        let (dropped, kept) = if decide(left) == Some(neutral) {
            (left, right)
        } else if decide(right) == Some(neutral) {
            (right, left)
        } else {
            return Ok(());
        };
        // An untyped literal is read as a boolean only beside one.
        if !self.is_boolean(kept)? {
            return Ok(());
        }
        check_calls(dropped, check)?;
        let kept = core::mem::replace(kept.as_mut(), Expr::Value(Value::Null.into()));
        *expr = kept;
        Ok(())
    }

    /// Whether `expr` answers `boolean`.
    ///
    /// # Errors
    ///
    /// Propagates a failure to type `expr`.
    fn is_boolean(&self, expr: &Expr) -> Result<bool, Error> {
        Ok(type_name(expr, self.schema, self.options)?
            .is_some_and(|name| name.eq_ignore_ascii_case("boolean")))
    }

    /// [`Decider::fold`] for a `CASE` over `operand`, `conditions` and
    /// `else_result`, which keeps the arms no decided condition rules out, up
    /// to the first one a decided condition selects.
    fn fold_case(
        &self,
        operand: Option<&Expr>,
        conditions: &[CaseWhen],
        else_result: Option<&Expr>,
        check: &mut dyn FnMut(&Function) -> Result<(), Error>,
    ) -> Result<Option<Expr>, Error> {
        let selects = |arm: &CaseWhen| {
            match operand {
                Some(operand) => self.equality(operand, &arm.condition),
                None => self.truth(&arm.condition),
            }
        };
        let mut kept = Vec::new();
        let mut dropped = Vec::new();
        let mut last = else_result;
        for (position, arm) in conditions.iter().enumerate() {
            match selects(arm) {
                Some(false) => dropped.extend([&arm.condition, &arm.result]),
                Some(true) => {
                    dropped.push(&arm.condition);
                    dropped.extend(
                        conditions[position + 1..]
                            .iter()
                            .flat_map(|arm| [&arm.condition, &arm.result]),
                    );
                    dropped.extend(else_result);
                    last = Some(&arm.result);
                    break;
                }
                None => kept.push(arm),
            }
        }
        if dropped.is_empty() {
            return Ok(None);
        }
        let results = conditions.iter().map(|arm| &arm.result).chain(else_result);
        let shared = common_type(results, self.schema, self.options)?;
        let results = kept.iter().map(|arm| &arm.result).chain(last);
        let left = common_type(results, self.schema, self.options)?;
        if !shared.is_some_and(|shared| left.is_some_and(|left| left.eq_ignore_ascii_case(&shared)))
        {
            return Ok(None);
        }
        let folded = if kept.is_empty() {
            dropped.extend(operand);
            last.cloned().unwrap_or_else(|| Expr::Value(Value::Null.into()))
        } else {
            Expr::Case {
                case_token: AttachedToken::empty(),
                end_token: AttachedToken::empty(),
                operand: operand.cloned().map(Box::new),
                conditions: kept.into_iter().cloned().collect(),
                else_result: last.cloned().map(Box::new),
            }
        };
        for part in dropped {
            check_calls(part, check)?;
        }
        Ok(Some(folded))
    }

    /// The scope a condition is decided in.
    fn context(&self) -> DecidingContext<'d, 'o, DB> {
        DecidingContext::new(self.schema, self.options, self.bound)
    }

    /// The boolean `expr` answers on every request, when it is one.
    pub(crate) fn truth(&self, expr: &Expr) -> Option<bool> {
        let evaluation = self.context().reading(&[expr], |context| {
            evaluate(expr, &PostgreSqlDialect {}, context, &Guarantees::new())
        });
        constant_boolean(&evaluation.ok()?)
    }

    /// The boolean `term` answers on every request as a term of an `OR`,
    /// when it is one.
    fn disjunct_truth(&self, term: &Expr) -> Option<bool> {
        let evaluation = self.context().reading(&[term], |context| context.disjunct(term));
        constant_boolean(&evaluation.ok()?)
    }

    /// The boolean `operand = value` answers on every request, when it is
    /// one, as a simple `CASE` compares its operand with an arm's value.
    fn equality(&self, operand: &Expr, value: &Expr) -> Option<bool> {
        let evaluation = self.context().reading(&[operand, value], |context| {
            evaluate_comparison(
                operand,
                value,
                None,
                &PostgreSqlDialect {},
                context,
                &Guarantees::new(),
            )
        });
        constant_boolean(&evaluation.ok()?)
    }
}

/// The boolean `evaluation` always is, never `NULL` and never raising.
fn constant_boolean<T: Clone + Ord + core::fmt::Debug>(evaluation: &Evaluation<T>) -> Option<bool> {
    match evaluation.constant()? {
        PgValue::Boolean(value) => Some(*value),
        _ => None,
    }
}

/// Whether `expr` is `TRUE` or `FALSE`, which is its own value.
fn is_boolean_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_boolean_literal(inner),
        Expr::Value(value) => matches!(value.value, Value::Boolean(_)),
        _ => false,
    }
}

/// Hands every call `part` makes to `check`.
fn check_calls(
    part: &Expr,
    check: &mut dyn FnMut(&Function) -> Result<(), Error>,
) -> Result<(), Error> {
    let flow = walk_expressions(part, |expr| {
        match expr {
            Expr::Function(call) => {
                check(call).map_or_else(ControlFlow::Break, ControlFlow::Continue)
            }
            _ => ControlFlow::Continue(()),
        }
    });
    match flow {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}
