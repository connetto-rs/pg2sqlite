//! The conditions a helper's body decides for the arguments it is called
//! with, written as their value, as PostgreSQL plans the body for them.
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
//! PostgreSQL checks `EXECUTE` on every function a statement calls and
//! `SELECT` on every relation it reads before running any branch of it, and
//! runs a helper's statement under a plan kept for any argument once it has
//! run a few times. A branch reading a relation therefore stays, and every
//! call a dropped branch makes is handed to the caller's privilege check.

use core::ops::ControlFlow;

use sql_traits::{
    structs::ParserDB,
    utils::walk::{walk_expressions, walk_relations},
};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, Expr, Function, InTarget, UnaryOperator, Value,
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
        if let Expr::Case { .. } = expr {
            return self.fold_case(expr, check);
        }
        if is_boolean_literal(expr) {
            return Ok(None);
        }
        let Some(Known::Bool(value)) = self.known(expr) else { return Ok(None) };
        if names_relation(expr) {
            return Ok(None);
        }
        check_calls(expr, check)?;
        Ok(Some(Expr::Value(Value::Boolean(value).into())))
    }

    /// [`Decider::fold`] for a `CASE`, which keeps the arms no decided
    /// condition rules out, up to the first one a decided condition selects.
    fn fold_case(
        &self,
        case: &Expr,
        check: &mut dyn FnMut(&Function) -> Result<(), Error>,
    ) -> Result<Option<Expr>, Error> {
        let Expr::Case { case_token, end_token, operand, conditions, else_result } = case else {
            unreachable!("fold hands fold_case a CASE")
        };
        let operand_value = match operand.as_deref() {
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
        let mut last = else_result.as_deref();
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
                    dropped.extend(else_result.as_deref());
                    last = Some(&arm.result);
                    break;
                }
                None => kept.push(arm),
            }
        }
        if dropped.is_empty() || dropped.iter().any(|part| names_relation(part)) {
            return Ok(None);
        }
        let Some(shared) = type_name(case, self.schema, self.options)? else { return Ok(None) };
        let folded = if kept.is_empty() {
            dropped.extend(operand.as_deref());
            last.cloned().unwrap_or_else(|| Expr::Value(Value::Null.into()))
        } else {
            Expr::Case {
                case_token: case_token.clone(),
                end_token: end_token.clone(),
                operand: operand.clone(),
                conditions: kept.into_iter().cloned().collect(),
                else_result: last.cloned().map(Box::new),
            }
        };
        if !type_name(&folded, self.schema, self.options)?
            .is_some_and(|folded| folded.eq_ignore_ascii_case(&shared))
        {
            return Ok(None);
        }
        for part in dropped {
            check_calls(part, check)?;
        }
        Ok(Some(folded))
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

/// Whether `expr` is `TRUE` or `FALSE`, which is its own value.
fn is_boolean_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_boolean_literal(inner),
        Expr::Value(value) => matches!(value.value, Value::Boolean(_)),
        _ => false,
    }
}

/// Whether `part` reads a relation.
fn names_relation(part: &Expr) -> bool {
    walk_relations(part, |_| ControlFlow::Break(())).is_break()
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
