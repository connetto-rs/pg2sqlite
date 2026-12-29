//! The SQLite function a PostgreSQL case fold becomes.
//!
//! PostgreSQL folds a text's case by the `LC_CTYPE` of its collation. Under
//! `C` and `POSIX` that touches ASCII letters only, which is what SQLite's
//! `lower` and `upper` do. Under the database default of a UTF-8 locale it
//! folds every cased letter, so `lower('Ä')` answers `ä` where SQLite answers
//! `Ä`.

use core::fmt::Display;

use sql_traits::structs::Collation;
use sqlparser::ast::{Expr, ObjectNamePart, Value};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::translator_impls::collation::{comparison_collation, undetermined_collation},
    options::TranslationContext,
    warnings::{DowngradeLocation, TranslationWarning, WarningSink},
};

/// The case a fold maps a text onto.
#[derive(Clone, Copy)]
pub(crate) enum Case {
    /// `lower`, which `ILIKE` folds through as well.
    Lower,
    /// `upper`.
    Upper,
}

impl Case {
    /// SQLite's own function, which folds ASCII letters only.
    fn builtin(self) -> &'static str {
        match self {
            Self::Lower => "lower",
            Self::Upper => "upper",
        }
    }
}

/// SQLite's function folding `operands` to `case` in `call`, with a warning
/// where PostgreSQL may fold more than the ASCII letters it folds.
///
/// Every operand ASCII text, or a text collated `C` or `POSIX`, folds alike on
/// both engines. Anything else folds by the server's `LC_CTYPE`.
///
/// # Errors
///
/// Refuses operands whose collation PostgreSQL cannot settle. Propagates the
/// errors deriving the collation raises.
pub(crate) fn fold_function<DB: sql_traits::traits::DatabaseLike>(
    case: Case,
    call: &dyn Display,
    operands: &[&Expr],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<&'static str, Error> {
    let builtin = case.builtin();
    if operands.iter().all(|operand| is_ascii_text(operand)) {
        return Ok(builtin);
    }
    let rules = comparison_collation(operands, schema, options)?.rules;
    if matches!(rules.collation, Collation::Unknown | Collation::Absent) {
        return Err(undetermined_collation(call));
    }
    if !rules.byte_order {
        emit(TranslationWarning::LossyDowngrade {
            construct: "case folding".to_string(),
            from: call.to_string(),
            to: format!("SQLite's {builtin}"),
            location: DowngradeLocation::Expression {
                object: options.declared_object(),
                text: call.to_string(),
            },
            reason: "SQLite folds ASCII letters only, so a letter such as Ä or ä keeps its case. \
                     PostgreSQL folds it by the server's LC_CTYPE, unless that is C."
                .to_string(),
        });
    }
    Ok(builtin)
}

/// True for an ASCII literal, or for `encode`, whose `hex`, `base64` and
/// `escape` answers are ASCII, so every collation folds them alike.
#[cfg_attr(feature = "std", recursive::recursive)]
fn is_ascii_text(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_ascii_text(inner),
        Expr::Value(literal) => {
            match &literal.value {
                Value::Null | Value::Number(..) | Value::Boolean(_) => true,
                Value::SingleQuotedString(text) => text.is_ascii(),
                Value::DollarQuotedString(text) => text.value.is_ascii(),
                _ => false,
            }
        }
        Expr::Array(array) => array.elem.iter().all(is_ascii_text),
        Expr::Function(function) => {
            matches!(function.name.0.as_slice(), [ObjectNamePart::Identifier(name)]
                if name.value.eq_ignore_ascii_case("encode"))
        }
        _ => false,
    }
}
