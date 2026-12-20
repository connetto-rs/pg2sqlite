//! The SQLite function a PostgreSQL case fold becomes.
//!
//! PostgreSQL folds a text's case by the `LC_CTYPE` of its collation. Under
//! `C` and `POSIX` that touches ASCII letters only, which is what SQLite's
//! `lower` and `upper` do. Under the database default of a UTF-8 locale it
//! folds every cased letter, so `lower('Ä')` answers `ä` where SQLite answers
//! `Ä`, and only the functions the host registers through
//! [`CaseFoldFunctions`] answer as the server does.

use core::fmt::Display;

use sql_traits::structs::Collation;
use sqlparser::ast::{Expr, ObjectNamePart, Value};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::translator_impls::collation::{comparison_collation, undetermined_collation},
    options::TranslationContext,
    traits::CaseFoldFunctions,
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

    /// The registered function folding as the server does.
    fn registered(self, functions: &CaseFoldFunctions) -> &str {
        match self {
            Self::Lower => &functions.lower,
            Self::Upper => &functions.upper,
        }
    }
}

/// The SQLite function folding `operands` to `case` as PostgreSQL does in
/// `call`.
///
/// Every operand ASCII text, or a text collated `C` or `POSIX`, folds through
/// SQLite's own function. Anything else folds by the server's `LC_CTYPE`,
/// through the registered function.
///
/// # Errors
///
/// Refuses operands whose collation PostgreSQL cannot settle, and a fold by
/// the server's `LC_CTYPE` without registered functions. Propagates the
/// errors deriving the collation raises.
pub(crate) fn fold_function<'o, DB: sql_traits::traits::DatabaseLike>(
    case: Case,
    call: &dyn Display,
    operands: &[&Expr],
    schema: &DB,
    options: &'o TranslationContext<'_, DB>,
) -> Result<&'o str, Error> {
    if operands.iter().all(|operand| is_ascii_text(operand)) {
        return Ok(case.builtin());
    }
    let rules = comparison_collation(operands, schema, options)?.rules;
    if matches!(rules.collation, Collation::Unknown | Collation::Absent) {
        return Err(undetermined_collation(call));
    }
    if rules.byte_order {
        return Ok(case.builtin());
    }
    options.get_case_fold_functions().map(|functions| case.registered(functions)).ok_or_else(|| {
        Error::forward_refusal(format!(
            "{call} folds case by the server's LC_CTYPE, which under a UTF-8 locale folds every \
             cased letter, and SQLite's {builtin}() folds ASCII letters only, so a letter such as \
             Ä or ä would keep its case where PostgreSQL changes it. Register functions folding as \
             the server does, with CaseFoldFunctions::register under the diesel feature for a \
             glibc UTF-8 LC_CTYPE, and name them with \
             with_case_fold_functions(CaseFoldFunctions::new(\"pg_lower\", \"pg_upper\")), or \
             with CaseFoldFunctions::new(\"lower\", \"upper\") when the server's LC_CTYPE is C.",
            builtin = case.builtin()
        ))
    })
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
