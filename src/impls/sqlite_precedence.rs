use core::{convert::Infallible, ops::ControlFlow};

use sql_traits::utils::walk::walk_mut;
use sqlparser::ast::{BinaryOperator, Expr, Statement, UnaryOperator, Value, VisitorMut};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The binding strength SQLite gives `expression`.
fn precedence(expression: &Expr) -> u8 {
    match expression {
        Expr::BinaryOp { op, .. } => {
            match op {
                BinaryOperator::Or => 1,
                BinaryOperator::And => 5,
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Match
                | BinaryOperator::Regexp
                | BinaryOperator::Glob
                | BinaryOperator::NotGlob
                | BinaryOperator::NotMatch => 20,
                BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq => 30,
                BinaryOperator::BitwiseAnd
                | BinaryOperator::BitwiseOr
                | BinaryOperator::PGBitwiseShiftLeft
                | BinaryOperator::PGBitwiseShiftRight => 40,
                BinaryOperator::Plus | BinaryOperator::Minus => 50,
                BinaryOperator::Multiply | BinaryOperator::Divide | BinaryOperator::Modulo => 60,
                BinaryOperator::StringConcat
                | BinaryOperator::Arrow
                | BinaryOperator::LongArrow => 70,
                _ => 100,
            }
        }
        Expr::UnaryOp { op: UnaryOperator::Not, .. } => 10,
        Expr::UnaryOp { .. } => 90,
        Expr::Collate { .. } => 80,
        Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsNull { .. }
        | Expr::IsNotNull { .. }
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_)
        | Expr::IsDistinctFrom(_, _)
        | Expr::IsNotDistinctFrom(_, _)
        | Expr::In { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::RLike { .. } => 20,
        _ => 100,
    }
}

/// Groups `operand` when SQLite would bind it outside its parent.
fn group(operand: &mut Expr, minimum: u8) {
    if precedence(operand) < minimum {
        let expression = core::mem::replace(operand, Expr::Value(Value::Null.into()));
        *operand = Expr::Nested(Box::new(expression));
    }
}

struct Grouper;

impl VisitorMut for Grouper {
    type Break = Infallible;

    fn post_visit_expr(&mut self, expression: &mut Expr) -> ControlFlow<Self::Break> {
        let strength = precedence(expression);
        match expression {
            Expr::BinaryOp { left, right, .. }
            | Expr::IsDistinctFrom(left, right)
            | Expr::IsNotDistinctFrom(left, right) => {
                group(left, strength);
                group(right, strength + 1);
            }
            Expr::UnaryOp { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::IsFalse(expr)
            | Expr::IsNotFalse(expr)
            | Expr::IsTrue(expr)
            | Expr::IsNotTrue(expr)
            | Expr::IsUnknown(expr)
            | Expr::IsNotUnknown(expr)
            | Expr::IsNull { expr, .. }
            | Expr::IsNotNull { expr, .. }
            | Expr::In { expr, .. } => group(expr, strength),
            Expr::Between { expr, low, high, .. } => {
                group(expr, strength);
                group(low, strength + 1);
                group(high, strength + 1);
            }
            Expr::Like { expr, pattern, escape_char, .. } => {
                group(expr, strength);
                group(pattern, strength + 1);
                if let Some(escape) = escape_char {
                    group(escape, 36);
                }
            }
            Expr::RLike { expr, pattern, .. } => {
                group(expr, strength);
                group(pattern, strength + 1);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Preserves the expression tree when SQLite reads the printed statement.
pub(crate) fn group_operands(statement: &mut Statement) {
    let _ = walk_mut(statement, &mut Grouper);
}
