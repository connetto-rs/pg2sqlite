//! The answers PostgreSQL gives for a `date`, `timestamp` or `timestamptz`
//! that is `infinity` or `-infinity`.
//!
//! The replica stores such a value as the text `infinity` or `-infinity`, so
//! comparison and ordering need nothing: byte order already places `-infinity`
//! below every four-digit year and `infinity` above it. Everything else the
//! translation emits reads the text through SQLite's date functions or slices
//! it, and either answers `NULL` or garbage for the word. Each such operation
//! runs inside [`guard`], which answers the infinite operand the way
//! PostgreSQL 18 does and leaves the finite path as it was.

use core::ops::ControlFlow;

use sql_traits::utils::walk::walk_expressions_mut;
use sqlparser::ast::{Expr, Value};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        bind_once::{is_atomic, try_bind_once},
        function_helpers::{simple_function_expr, string_literal, trim_postgres_blanks},
        idioms::{
            infinite_epoch_guard, infinite_temporal_guard, split_same_temporal_guard,
            strict_infinite_temporal_guard,
        },
        replay::is_replayable,
        scope_context::may_hold_infinity,
        temporal_literals::INFINITY,
    },
    options::TranslationContext,
};

/// What an operation answers for an infinite operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InfiniteAnswer {
    /// The operand's own infinity, as a cast, a shift or a truncation keeps it.
    Same,
    /// `NULL`, as `to_char`, a cast to a time of day and most `extract` fields
    /// answer.
    Null,
    /// The numeric infinity of the operand's sign, as `extract` answers for
    /// the fields that grow without bound.
    Signed,
}

/// The `finite` lowering of an operation over the temporal `operand`, answering
/// `answer` when the operand is infinite.
///
/// `source` is the operand as written, which decides whether it can be
/// infinite at all and whether naming it twice is safe. An operand that is
/// finite by construction skips the guard. An operand that is itself a guard
/// keeping its own infinity has the operand that guard tests tested instead.
/// Any other operand repeats or binds once, a scalar subquery inside it binding
/// as PostgreSQL evaluates it, once. An operand that does not replay outside
/// its subqueries keeps the finite lowering alone, whose infinite answer is the
/// NULL SQLite's date functions give.
///
/// # Errors
///
/// Passes on the refusals of `finite` and of [`try_bind_once`].
pub(crate) fn guard<DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    source: &Expr,
    operand: Expr,
    answer: InfiniteAnswer,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    finite: impl FnOnce(Expr) -> Result<Expr, Error>,
) -> Result<Expr, Error> {
    tested(
        construct,
        source,
        !may_hold_infinity(source, schema, options),
        operand,
        options,
        |tested, finite| infinite_temporal_guard(tested, answer, finite),
        finite,
    )
}

/// [`guard`] of text cast to a `date`, `timestamp` or `timestamptz`, which
/// tests the text in any case, between whitespace and with a leading `+`, as
/// PostgreSQL reads it. `cast` is the cast as written, which decides whether
/// the text can read as an infinity.
///
/// # Errors
///
/// Passes on the refusals of `finite` and of [`try_bind_once`].
pub(crate) fn text_guard<DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    (cast, source): (&Expr, &Expr),
    text: Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    finite: impl FnOnce(Expr) -> Result<Expr, Error>,
) -> Result<Expr, Error> {
    tested(
        construct,
        source,
        !may_hold_infinity(cast, schema, options),
        text,
        options,
        |text, finite| {
            infinite_temporal_guard(infinity_spelling(text), InfiniteAnswer::Same, finite)
        },
        finite,
    )
}

/// `replace(lower(trim(text, <whitespace>)), '+infinity', 'infinity')`, the
/// stored word for every spelling of an infinity PostgreSQL reads.
fn infinity_spelling(text: Expr) -> Expr {
    let trimmed = trim_postgres_blanks(text);
    simple_function_expr(
        "replace",
        vec![
            simple_function_expr("lower", vec![trimmed], None),
            string_literal("+infinity"),
            string_literal(INFINITY),
        ],
        None,
    )
}

/// [`guard`] of the timestamp `to_timestamp` renders from the `epoch` seconds
/// written as `source`, either infinity for a REAL infinity.
///
/// # Errors
///
/// Passes on the refusals of [`try_bind_once`].
pub(crate) fn epoch_guard<DB: sql_traits::traits::DatabaseLike>(
    source: &Expr,
    epoch: Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    finite: impl FnOnce(Expr) -> Expr,
) -> Result<Expr, Error> {
    let source_finite = !may_hold_infinity(source, schema, options);
    tested("to_timestamp", source, source_finite, epoch, options, infinite_epoch_guard, |epoch| {
        Ok(finite(epoch))
    })
}

/// [`guard`] with the infinity test `wrap` builds around the finite lowering,
/// which a `source_finite` operand skips.
fn tested<DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    source: &Expr,
    source_finite: bool,
    operand: Expr,
    options: &TranslationContext<'_, DB>,
    wrap: impl FnOnce(Expr, Expr) -> Expr,
    finite: impl FnOnce(Expr) -> Result<Expr, Error>,
) -> Result<Expr, Error> {
    if source_finite {
        return finite(operand);
    }
    let operand = match split_same_temporal_guard(operand) {
        Ok((tested, inner)) => return Ok(wrap(tested, finite(inner)?)),
        Err(operand) => *operand,
    };
    let source = without_subqueries(source);
    if !is_atomic(&operand) && !is_replayable(&source, options) {
        return finite(operand);
    }
    try_bind_once(construct, [&source], [operand], options, |[value]| {
        Ok(wrap(value.clone(), finite(value.clone())?))
    })
}

/// [`guard`] of an operation over the temporal `operand` and an `other`
/// operand, both as written and translated, that answers NULL for a NULL
/// `other` whether or not `operand` is infinite, as a strict PostgreSQL
/// operator does.
///
/// An `other` that does not replay outside its subqueries keeps the finite
/// lowering alone.
///
/// # Errors
///
/// Passes on the refusals of `finite` and of [`try_bind_once`].
pub(crate) fn strict_guard<DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    (source, operand): (&Expr, Expr),
    (other_source, other): (&Expr, Expr),
    answer: InfiniteAnswer,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    finite: impl FnOnce(Expr, Expr) -> Result<Expr, Error>,
) -> Result<Expr, Error> {
    let other_source = without_subqueries(other_source);
    if !may_hold_infinity(source, schema, options)
        || (!is_atomic(&other) && !is_replayable(&other_source, options))
    {
        return finite(operand, other);
    }
    let source = without_subqueries(source);
    let (tested, inner) = match split_same_temporal_guard(operand) {
        Ok((tested, inner)) => (tested, Some(inner)),
        Err(operand) if !is_atomic(&operand) && !is_replayable(&source, options) => {
            return finite(*operand, other);
        }
        Err(operand) => (*operand, None),
    };
    try_bind_once(
        construct,
        [&source, &other_source],
        [tested, other],
        options,
        |[tested, other]| {
            let operand = inner.unwrap_or_else(|| tested.clone());
            let guarded =
                infinite_temporal_guard(tested.clone(), answer, finite(operand, other.clone())?);
            Ok(strict_infinite_temporal_guard(other.clone(), guarded))
        },
    )
}

/// `source` with every scalar subquery in it read as NULL, which decides
/// whether the rest replays.
fn without_subqueries(source: &Expr) -> Expr {
    let mut source = source.clone();
    let _: ControlFlow<()> = walk_expressions_mut(&mut source, |expr| {
        if matches!(expr, Expr::Subquery(_)) {
            *expr = Expr::Value(Value::Null.with_empty_span());
        }
        ControlFlow::Continue(())
    });
    source
}
