//! `||`, `+`, `-` and `*` over `bytea` and pgvector values, which the replica
//! stores as BLOB.
//!
//! SQLite's own operators read a BLOB as text or as a number: `x'01' ||
//! x'02'` answers TEXT, and `x'01' + x'02'` answers 0. So each operator
//! PostgreSQL defines over these types is lowered to a form that keeps the
//! bytes, and each one it does not define is refused, as the server would.

use sqlparser::ast::{BinaryOperator, CastKind, DataType, Expr};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        bind_once::{bind_once, is_atomic},
        expr_helpers::{case_when, is_not_null},
        expression_type::{UNKNOWN, parse_type_name, type_name},
        function_helpers::{simple_function_expr, single_quoted_literal, string_literal},
        replay::is_replayable,
        shared_helpers::{convert_bytea_hex_literal, is_bound_parameter},
        translator_impls::vector::{UnstoredVector, is_vector_data_type},
        type_kind::TypeKind,
    },
    traits::translator::TranslatorWithContext,
};

/// What an operand's type is known to be.
enum Operand {
    /// An untyped literal or a bound parameter, which takes the type of the
    /// other side the way PostgreSQL resolves `unknown`.
    Untyped,
    /// A declared, cast or inferred type.
    Typed(DataType),
    /// Nothing the statement writes decides it.
    Unresolved,
}

/// The two families of BLOB-stored values an operator is defined over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Bytea,
    Vector,
}

/// How an operator over a BLOB-stored operand is lowered.
#[derive(Clone, Copy)]
enum Lowering {
    /// `CAST(l || r AS BLOB)`, which keeps every byte of both.
    BlobConcat(Family),
    /// The `bytea` side's text form, `\x` and lowercase hex digits,
    /// concatenated with text.
    ByteaText { bytea_on_left: bool },
    /// A sqlite-vec element-wise function, NULL when either side is.
    VectorArithmetic(&'static str),
}

/// An operator PostgreSQL resolves over a BLOB-stored operand, with the type
/// it answers.
pub(crate) struct BlobOperator {
    lowering: Lowering,
    result: DataType,
}

/// The operand's type. A type the scope cannot read is unresolved, which
/// matters only beside a BLOB-stored operand, where [`resolve`] refuses it.
fn operand<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Operand {
    if is_bound_parameter(expr) {
        return Operand::Untyped;
    }
    match type_name(expr, schema, options) {
        Ok(Some(name)) if name == UNKNOWN => Operand::Untyped,
        Ok(Some(name)) => parse_type_name(&name).map_or(Operand::Unresolved, Operand::Typed),
        Ok(None) | Err(_) => Operand::Unresolved,
    }
}

fn family<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DataType,
    schema: &DB,
) -> Option<Family> {
    if TypeKind::of(crate::impls::type_kind::written_type(data_type, schema).as_ref(), schema)
        == TypeKind::Bytea
    {
        Some(Family::Bytea)
    } else if is_vector_data_type(
        crate::impls::type_kind::written_type(data_type, schema).as_ref(),
        schema,
    ) {
        Some(Family::Vector)
    } else {
        None
    }
}

/// True for the types PostgreSQL's `anynonarray || text` takes as text.
fn is_text<DB: sql_traits::traits::DatabaseLike>(data_type: &DataType, schema: &DB) -> bool {
    matches!(
        TypeKind::of(crate::impls::type_kind::written_type(data_type, schema).as_ref(), schema),
        TypeKind::Text | TypeKind::VarChar { .. } | TypeKind::Char { .. }
    )
}

/// Resolves `left op right` when an operand is stored as a BLOB, or [`None`]
/// when neither is and SQLite's operator already answers what PostgreSQL's
/// does.
///
/// # Errors
///
/// Refuses an operator PostgreSQL does not define over the operand types, one
/// sqlite-vec has no function for, a `halfvec` or `sparsevec` operand, and an
/// operand whose type the statement does not decide beside a BLOB-stored one.
pub(crate) fn resolve<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<BlobOperator>, Error> {
    if !resolvable(op) {
        return Ok(None);
    }
    let operands = [operand(left, schema, options), operand(right, schema, options)];
    resolve_operands(left, op, right, &operands, schema)
}

/// The type `left op right` answers, the BLOB-stored operators [`resolve`]
/// settles and the text concatenation of two string operands, each operand's
/// type read once.
///
/// # Errors
///
/// As [`resolve`].
pub(crate) fn result_type<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<DataType>, Error> {
    if !resolvable(op) {
        return Ok(None);
    }
    let operands = [operand(left, schema, options), operand(right, schema, options)];
    // `jsonb - key` removes from the document and answers `jsonb`. A document
    // merge is refused, and `jsonb || text` is text concatenation.
    if matches!(op, BinaryOperator::Minus)
        && matches!(&operands[0], Operand::Typed(DataType::JSONB))
    {
        return Ok(Some(DataType::JSONB));
    }
    if let Some(resolved) = resolve_operands(left, op, right, &operands, schema)? {
        return Ok(Some(resolved.result));
    }
    let string = |side: &Operand| {
        match side {
            Operand::Untyped => true,
            Operand::Typed(data_type) => is_text(data_type, schema),
            Operand::Unresolved => false,
        }
    };
    Ok((*op == BinaryOperator::StringConcat && operands.iter().all(string))
        .then_some(DataType::Text))
}

/// Whether [`resolve`] reads the operator at all.
const fn resolvable(op: &BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::StringConcat
            | BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
    )
}

/// [`resolve`] over the operand types already read.
fn resolve_operands<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    [left_type, right_type]: &[Operand; 2],
    schema: &DB,
) -> Result<Option<BlobOperator>, Error> {
    let typed = |side: &Operand| {
        match side {
            Operand::Typed(data_type) => Some(data_type.clone()),
            _ => None,
        }
    };
    let sides = [typed(left_type), typed(right_type)];
    // An array operand makes `||` an append, which the array lowering owns.
    if sides.iter().flatten().any(|data_type| matches!(data_type, DataType::Array(_))) {
        return Ok(None);
    }
    if let Some(unstored) = sides.iter().flatten().find_map(|data_type| {
        UnstoredVector::declared(
            crate::impls::type_kind::written_type(data_type, schema).as_ref(),
            schema,
        )
    }) {
        return Err(unstored.refusal());
    }
    let Some((blob_on_left, blob_type, blob_family)) =
        sides.iter().enumerate().find_map(|(index, side)| {
            let data_type = side.as_ref()?;
            family(data_type, schema).map(|found| (index == 0, data_type.clone(), found))
        })
    else {
        return Ok(None);
    };
    let other = if blob_on_left { right_type } else { left_type };
    let other_family = match other {
        Operand::Untyped => Some(blob_family),
        Operand::Typed(data_type) => family(data_type, schema),
        Operand::Unresolved => {
            let unresolved = if blob_on_left { right } else { left };
            return Err(Error::forward_refusal(format!(
                "{op} beside a {blob_type} value needs the type of {unresolved}, which the \
                 statement does not decide, and the operator PostgreSQL picks depends on it. \
                 Cast {unresolved} to the type it holds."
            )));
        }
    };
    let undefined = || {
        let describe = |side: &Operand| {
            match side {
                Operand::Typed(data_type) => format!("{data_type}"),
                _ => String::from("an untyped value"),
            }
        };
        Error::forward_refusal(format!(
            "{op} over {} and {} has no PostgreSQL operator, so the server refuses it with \
             `operator does not exist`.",
            describe(left_type),
            describe(right_type)
        ))
    };
    let lowering = match (blob_family, op) {
        (Family::Bytea, BinaryOperator::StringConcat) if other_family == Some(Family::Bytea) => {
            Lowering::BlobConcat(Family::Bytea)
        }
        (Family::Bytea, BinaryOperator::StringConcat) if matches!(other, Operand::Typed(data_type) if is_text(data_type, schema)) =>
        {
            return Ok(Some(BlobOperator {
                lowering: Lowering::ByteaText { bytea_on_left: blob_on_left },
                result: DataType::Text,
            }));
        }
        (Family::Vector, _) if other_family != Some(Family::Vector) => return Err(undefined()),
        (Family::Vector, BinaryOperator::StringConcat) => Lowering::BlobConcat(Family::Vector),
        (Family::Vector, BinaryOperator::Plus) => Lowering::VectorArithmetic("vec_add"),
        (Family::Vector, BinaryOperator::Minus) => Lowering::VectorArithmetic("vec_sub"),
        (Family::Vector, _) => {
            return Err(Error::forward_refusal(
                "* over two vectors multiplies them element by element in pgvector, and \
                 sqlite-vec has no function that does. Multiply the elements in the application."
                    .to_owned(),
            ));
        }
        (Family::Bytea, _) => return Err(undefined()),
    };
    Ok(Some(BlobOperator { lowering, result: blob_type }))
}

/// Emits the lowering [`resolve`] chose.
///
/// # Errors
///
/// Propagates the translation of either operand, the refusal a malformed
/// `bytea` literal earns, and the refusal for an operand a repeated form
/// cannot bind once.
pub(crate) fn translate<DB: sql_traits::traits::DatabaseLike>(
    resolved: &BlobOperator,
    left: &Expr,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let mut side = |source: &Expr| -> Result<Expr, Error> {
        let translated = source.translate_with_warnings(schema, options, emit)?;
        match resolved.lowering {
            Lowering::BlobConcat(Family::Bytea) => convert_bytea_hex_literal(translated),
            Lowering::BlobConcat(Family::Vector) if single_quoted_literal(source).is_some() => {
                Ok(simple_function_expr("vec_f32", vec![translated], None))
            }
            _ => Ok(translated),
        }
    };
    let (left_sql, right_sql) = (side(left)?, side(right)?);
    match resolved.lowering {
        Lowering::BlobConcat(_) => {
            Ok(Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
                    left: Box::new(left_sql),
                    op: BinaryOperator::StringConcat,
                    right: Box::new(right_sql),
                }))),
                data_type: DataType::Blob(None),
                format: None,
            })
        }
        Lowering::ByteaText { bytea_on_left } => {
            let (bytea_source, bytea_sql, text_sql) = if bytea_on_left {
                (left, left_sql, right_sql)
            } else {
                (right, right_sql, left_sql)
            };
            let rendered = Expr::BinaryOp {
                left: Box::new(string_literal("\\x")),
                op: BinaryOperator::StringConcat,
                right: Box::new(lower_hex("||", bytea_source, bytea_sql, options)?),
            };
            let (left_sql, right_sql) =
                if bytea_on_left { (rendered, text_sql) } else { (text_sql, rendered) };
            Ok(Expr::BinaryOp {
                left: Box::new(left_sql),
                op: BinaryOperator::StringConcat,
                right: Box::new(right_sql),
            })
        }
        Lowering::VectorArithmetic(function) => {
            strict_vector_call(function, [left, right], [left_sql, right_sql], options)
        }
    }
}

/// `lower(hex(x))`, NULL when `x` is, as PostgreSQL's strict `encode` answers.
///
/// SQLite's `hex(NULL)` is the empty string.
///
/// # Errors
///
/// Refuses an operand the guard cannot bind once.
pub(crate) fn lower_hex<DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    source: &Expr,
    translated: Expr,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    strict(construct, [source], [translated], options, |[value]| {
        simple_function_expr(
            "lower",
            vec![simple_function_expr("hex", vec![value.clone()], None)],
            None,
        )
    })
}

/// The sqlite-vec `function` over two vectors, NULL when either is.
///
/// sqlite-vec refuses a NULL argument, where pgvector's operators are strict
/// and answer NULL.
///
/// # Errors
///
/// Refuses an operand the guard cannot bind once.
pub(crate) fn strict_vector_call<DB: sql_traits::traits::DatabaseLike>(
    function: &str,
    sources: [&Expr; 2],
    translated: [Expr; 2],
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    strict(function, sources, translated, options, |[left, right]| {
        simple_function_expr(function, vec![left.clone(), right.clone()], None)
    })
}

/// `body` over the operands, NULL when any of them is, as a strict
/// PostgreSQL function answers.
///
/// Only an operand that can be NULL is checked, and it is bound once only when
/// it is more than a column or a literal. An operand that may answer
/// differently when read again, a subquery or a volatile call, is read once
/// inside `body` and left unchecked, so a NULL there reaches SQLite as before.
fn strict<const N: usize, DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    sources: [&Expr; N],
    translated: [Expr; N],
    options: &crate::options::TranslationContext<'_, DB>,
    body: impl Fn(&[Expr; N]) -> Expr,
) -> Result<Expr, Error> {
    let guarded = |operands: &[Expr; N], checked: [bool; N]| {
        let condition = operands
            .iter()
            .zip(checked)
            .filter(|(_, checked)| *checked)
            .map(|(operand, _)| is_not_null(operand.clone()))
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::And,
                    right: Box::new(right),
                }
            });
        match condition {
            Some(condition) => case_when(condition, body(operands), None),
            None => body(operands),
        }
    };
    let nullable: [bool; N] = core::array::from_fn(|index| !is_never_null(&translated[index]));
    let binds = (0..N).any(|index| nullable[index] && !is_atomic(&translated[index]));
    if !binds {
        return Ok(guarded(&translated, nullable));
    }
    if sources.iter().all(|source| is_replayable(source, options)) {
        return bind_once(construct, sources, translated, options, |operands| {
            guarded(operands, nullable)
        });
    }
    let checked = core::array::from_fn(|index| nullable[index] && is_atomic(&translated[index]));
    Ok(guarded(&translated, checked))
}

/// True for a non-NULL literal, and for `vec_f32` over one, which answers a
/// vector or fails and never answers NULL.
fn is_never_null(expr: &Expr) -> bool {
    match expr {
        Expr::Value(value) => !matches!(value.value, sqlparser::ast::Value::Null),
        Expr::Function(call)
            if crate::impls::object_name::last_ident(&call.name)
                .is_some_and(|name| name.value.eq_ignore_ascii_case("vec_f32")) =>
        {
            crate::impls::shared_helpers::function_argument_exprs(&call.args)
                .first()
                .is_some_and(|argument| single_quoted_literal(argument).is_some())
        }
        _ => false,
    }
}
