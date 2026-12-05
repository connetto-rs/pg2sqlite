//! The conditions the acting role decides, written as their value, as
//! PostgreSQL plans a statement for them: the body of a helper, naming no
//! relation, for the arguments it is called with, and a policy's condition.
//!
//! A comparison of literals and of the session reads the replica answers with
//! a literal, as `current_setting('role')` answers the acting role, is
//! decided, and so are the `NOT`, `AND`, `OR`, `IN` and `CASE` over decided
//! operands and a subquery selecting a decided value from nothing. A
//! parameter reads the argument bound to it, and a call in a policy's
//! condition to a helper whose body reads no relation reads the expression it
//! expands to. A branch a decided condition rules out is dropped before any
//! call in it is expanded or refused. `AND` and `OR` are decided left to
//! right, the order PostgreSQL evaluates them in, so an operand left of the
//! deciding one stays. An `AND` or `OR` whose decided operand leaves it the
//! value of its other operand, a boolean, is written as that operand. A
//! `CASE` is decided only where the branch left has the type its branches
//! share.
//!
//! PostgreSQL checks `EXECUTE` on every function a statement calls before
//! running any branch of it, and runs a helper's statement under a plan kept
//! for any argument once it has run a few times. Every call a dropped branch
//! makes is therefore handed to the caller's privilege check.

use core::ops::ControlFlow;

use sql_traits::{structs::ParserDB, utils::walk::walk_expressions};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, Expr, Function, InTarget, UnaryOperator, Value,
    helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expression_type::{common_type, type_name},
        function_helpers::{scalar_subquery_projection, string_literal_text},
        session_variable,
    },
    options::TranslationContext,
};

/// A value the translation knows on every request it serves.
#[derive(PartialEq, Eq)]
enum Known {
    Text(String),
    Bool(bool),
}

/// What decides the conditions of one helper's body or one policy's
/// condition.
pub(crate) struct Decider<'d, 'o> {
    pub(crate) schema: &'d ParserDB,
    pub(crate) options: &'d TranslationContext<'o>,
    /// What a node of the condition reads, for a node standing for a
    /// parameter or a call.
    pub(crate) bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
}

impl Decider<'_, '_> {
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
        match self.known(expr) {
            Some(Known::Bool(value)) => {
                check_calls(expr, check)?;
                *expr = Expr::Value(Value::Boolean(value).into());
                Ok(())
            }
            Some(Known::Text(_)) => Ok(()),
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
            BinaryOperator::And => Known::Bool(true),
            BinaryOperator::Or => Known::Bool(false),
            _ => return Ok(()),
        };
        let (dropped, kept) = if self.known(left).as_ref() == Some(&neutral) {
            (left, right)
        } else if self.known(right).as_ref() == Some(&neutral) {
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
            Expr::Subquery(_) => self.known(scalar_subquery_projection(expr)?),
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
