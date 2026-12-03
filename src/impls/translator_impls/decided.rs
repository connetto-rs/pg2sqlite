//! The conditions the body of a helper, naming no relation, decides for the
//! arguments it is called with, written as their value, as PostgreSQL plans
//! the body for them.
//!
//! A comparison of literals and of the session reads the replica answers with
//! a literal, as `current_setting('role')` answers the acting role, is
//! decided, and so are the `NOT`, `AND`, `OR`, `IN` and `CASE` over decided
//! operands. A parameter reads the argument bound to it. A branch a decided
//! condition rules out is dropped before any call in it is expanded or
//! refused. `AND` and `OR` are decided left to right, the order PostgreSQL
//! evaluates them in, so an operand left of the deciding one stays. A `CASE`
//! is decided only where the branch left has the type its branches share.
//!
//! PostgreSQL checks `EXECUTE` on every function a statement calls before
//! running any branch of it, and runs a helper's statement under a plan kept
//! for any argument once it has run a few times. Every call a dropped branch
//! makes is therefore handed to the caller's privilege check.

use alloc::borrow::Cow;
use core::ops::ControlFlow;

use sql_traits::{prelude::DatabaseLike, structs::ParserDB, utils::walk::walk_expressions};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, Expr, Function, InTarget, UnaryOperator, Value,
    helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{expression_type::type_name, function_helpers::string_literal_text, session_variable},
    options::TranslationContext,
};

/// A value the translation knows on every request it serves.
#[derive(PartialEq, Eq)]
enum Known {
    Text(String),
    Bool(bool),
}

/// What decides the conditions of one helper's body.
pub(crate) struct Decider<'d, 'o> {
    pub(crate) schema: &'d ParserDB,
    pub(crate) options: &'d TranslationContext<'o>,
    /// The argument a node of the body reads, for a node standing for a
    /// parameter.
    pub(crate) bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
}

impl Decider<'_, '_> {
    /// `expr` with the condition it is, or the conditions of the `CASE` it
    /// is, written as their value, `None` when none of them is decided.
    ///
    /// # Errors
    ///
    /// Propagates what `check` answers for a call a dropped branch makes, and
    /// a failure to type a `CASE`.
    pub(crate) fn fold(
        &self,
        expr: &Expr,
        check: &mut dyn FnMut(&Function) -> Result<(), Error>,
    ) -> Result<Option<Expr>, Error> {
        if let Expr::Case { operand, conditions, else_result, .. } = expr {
            return self.fold_case(operand.as_deref(), conditions, else_result.as_deref(), check);
        }
        if is_boolean_literal(expr) {
            return Ok(None);
        }
        let Some(Known::Bool(value)) = self.known(expr) else { return Ok(None) };
        check_calls(expr, check)?;
        Ok(Some(Expr::Value(Value::Boolean(value).into())))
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
        let operand_value = match operand {
            Some(operand) => {
                match self.known(operand) {
                    Some(value) => Some(value),
                    None => return Ok(None),
                }
            }
            None => None,
        };
        let selects = |arm: &CaseWhen| {
            let value = self.known(&arm.condition)?;
            match (&operand_value, value) {
                (None, Known::Bool(selected)) => Some(selected),
                (Some(Known::Text(operand)), Known::Text(value)) => Some(*operand == value),
                (Some(Known::Bool(operand)), Known::Bool(value)) => Some(*operand == value),
                _ => None,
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
        let shared =
            self.common_type(conditions.iter().map(|arm| &arm.result).chain(else_result))?;
        let left = self.common_type(kept.iter().map(|arm| &arm.result).chain(last))?;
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

    /// The type PostgreSQL settles `results`, the results of a `CASE`, on.
    ///
    /// # Errors
    ///
    /// Propagates a failure to type a result.
    fn common_type<'e>(
        &self,
        results: impl IntoIterator<Item = &'e Expr>,
    ) -> Result<Option<String>, Error> {
        let mut types = Vec::new();
        for result in results {
            types.push(if is_condition(result) {
                Some(Cow::Borrowed("BOOLEAN"))
            } else {
                type_name(result, self.schema, self.options)?
            });
        }
        let types: Vec<Option<&str>> = types.iter().map(Option::as_deref).collect();
        Ok(self.schema.common_type_name(&types).map(Cow::into_owned))
    }

    /// The value `expr` has on every request, when the translation knows it.
    fn known(&self, expr: &Expr) -> Option<Known> {
        let truth = |expr: &Expr| {
            match self.known(expr)? {
                Known::Bool(value) => Some(value),
                Known::Text(_) => None,
            }
        };
        let text = |expr: &Expr| {
            match self.known(expr)? {
                Known::Text(value) => Some(value),
                Known::Bool(_) => None,
            }
        };
        if let Some(argument) = (self.bound)(expr) {
            return self.known(argument);
        }
        match expr {
            Expr::Nested(inner) => self.known(inner),
            Expr::Value(value) => {
                match &value.value {
                    Value::Boolean(value) => Some(Known::Bool(*value)),
                    other => string_literal_text(other).map(|text| Known::Text(text.to_owned())),
                }
            }
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type: DataType::Text,
                format: None,
            } => text(expr).map(Known::Text),
            Expr::Function(_) => {
                let read = session_variable::session_read(expr)?;
                // A read the replica cannot answer stays, and its translation
                // refuses it.
                let Expr::Value(answer) =
                    session_variable::translate_session_read(&read, self.schema, self.options)
                        .ok()?
                else {
                    return None;
                };
                string_literal_text(&answer.value).map(|text| Known::Text(text.to_owned()))
            }
            Expr::BinaryOp {
                left,
                op: op @ (BinaryOperator::Eq | BinaryOperator::NotEq),
                right,
            } => {
                let equal = text(left)? == text(right)?;
                Some(Known::Bool(equal == (*op == BinaryOperator::Eq)))
            }
            Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
                if truth(left)? {
                    truth(right).map(Known::Bool)
                } else {
                    Some(Known::Bool(false))
                }
            }
            Expr::BinaryOp { left, op: BinaryOperator::Or, right } => {
                if truth(left)? {
                    Some(Known::Bool(true))
                } else {
                    truth(right).map(Known::Bool)
                }
            }
            Expr::UnaryOp { op: UnaryOperator::Not, expr } => {
                truth(expr).map(|value| Known::Bool(!value))
            }
            Expr::In { expr, target: InTarget::List(list), negated, .. } => {
                let operand = text(expr)?;
                let mut found = false;
                for item in list {
                    found |= text(item)? == operand;
                }
                Some(Known::Bool(found != *negated))
            }
            _ => None,
        }
    }
}

/// Whether `expr` is a comparison, `AND`, `OR`, `NOT` or `IN`, which answer
/// `boolean`.
fn is_condition(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_condition(inner),
        Expr::BinaryOp { op, .. } => {
            matches!(
                op,
                BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::And
                    | BinaryOperator::Or
            )
        }
        other => matches!(other, Expr::UnaryOp { op: UnaryOperator::Not, .. } | Expr::In { .. }),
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
