//! `jsonb` on the replica, stored as text.
//!
//! A literal becomes the text PostgreSQL prints for it during translation. A
//! cast or bound value is the text SQLite's `json` answers, which keeps the
//! order of the keys, duplicate keys and the spelling of numbers. Two
//! documents compare as that text, and SQLite has no form of `jsonb`'s order.

use sql_traits::traits::DatabaseLike;
use sql_values::postgres::PgJsonb;
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArguments, InTarget, OrderByKind, Query, SelectItem, SetExpr, Value, ValueWithSpan,
    helpers::attached_token::AttachedToken,
};
use sqlparser_expr_eval::syntax::unnest;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        bind_once::{bound, is_atomic, read_again},
        expr_helpers::case_when,
        expression_type::{query_output_type_name, type_name},
        function_helpers::{
            is_function_named, simple_function_expr, single_quoted_literal, string_literal,
        },
        interval::keys::output_position,
        object_name::last_ident,
        shared_helpers::{function_argument_exprs, is_default_keyword},
        sqlite_functions::classify,
    },
    options::TranslationContext,
    warnings::{DowngradeLocation, TranslationWarning, WarningSink},
};

/// SQLite's functions whose answer is a document without whitespace.
const DOCUMENT_FUNCTIONS: [&str; 11] = [
    "json",
    "json_array",
    "json_group_array",
    "json_group_object",
    "json_insert",
    "json_object",
    "json_patch",
    "json_quote",
    "json_remove",
    "json_replace",
    "json_set",
];

/// Reports that `text` keeps less of a `jsonb` value than PostgreSQL does.
fn warn<DB: DatabaseLike>(
    construct: &str,
    text: &dyn core::fmt::Display,
    to: &str,
    reason: &str,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) {
    emit(TranslationWarning::LossyDowngrade {
        construct: construct.to_string(),
        from: "JSONB".to_string(),
        to: to.to_string(),
        location: DowngradeLocation::Expression {
            object: options.declared_object(),
            text: text.to_string(),
        },
        reason: reason.to_string(),
    });
}

/// Reports a `jsonb` value, `text`, whose keys and numbers the translation
/// cannot see.
pub(crate) fn warn_of_unseen_value<DB: DatabaseLike>(
    text: &dyn core::fmt::Display,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) {
    warn(
        "jsonb value",
        text,
        "JSON text",
        "PostgreSQL orders the keys, keeps the last of duplicate keys and prints a number as \
         numeric does. SQLite keeps the keys and the numbers as they are written, so 1e2 stays 1e2 \
         and a duplicate key stays twice.",
        options,
        emit,
    );
}

/// Reports a text read from a `jsonb` value by `read`.
fn warn_of_text<DB: DatabaseLike>(
    read: &dyn core::fmt::Display,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) {
    warn(
        "jsonb text",
        read,
        "JSON text",
        "PostgreSQL prints an object or an array with a space after each comma and colon, and \
         SQLite's JSON functions print none.",
        options,
        emit,
    );
}

/// The text `->>` and `#>>` extract from `value`, a document SQLite reads, and
/// `read` the source that extracts it.
///
/// SQLite's `->>` answers a number as an integer or a real and a boolean as 1
/// or 0, where PostgreSQL answers the text the value prints, so only a string
/// is read through it.
///
/// # Errors
///
/// Refuses a `value` that may answer something else each time it is read.
pub(crate) fn extracted_text<DB: DatabaseLike>(
    read: &dyn core::fmt::Display,
    value: Expr,
    nested_documents: bool,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    if nested_documents {
        warn_of_text(read, options, emit);
    }
    if is_arrow_chain(&value) {
        return Ok(text_of(&value));
    }
    read_again(read, value, options, text_of)
}

/// Whether `value` reads keys written out of a column or a literal, which
/// costs little to repeat.
fn is_arrow_chain(value: &Expr) -> bool {
    match value {
        Expr::BinaryOp { left, op: BinaryOperator::Arrow, right } => {
            is_atomic(right) && is_arrow_chain(left)
        }
        other => is_atomic(other),
    }
}

/// `CASE json_type(<value>) WHEN 'text' THEN <value ->> '$'> ELSE
/// NULLIF(<value>, 'null') END`.
fn text_of(value: &Expr) -> Expr {
    let string = match value {
        Expr::BinaryOp { left, op: BinaryOperator::Arrow, right } => {
            Expr::BinaryOp {
                left: left.clone(),
                op: BinaryOperator::LongArrow,
                right: right.clone(),
            }
        }
        _ => {
            Expr::BinaryOp {
                left: Box::new(value.clone()),
                op: BinaryOperator::LongArrow,
                right: Box::new(string_literal(ROOT)),
            }
        }
    };
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(simple_function_expr("json_type", vec![value.clone()], None))),
        conditions: vec![CaseWhen { condition: string_literal("text"), result: string }],
        else_result: Some(Box::new(simple_function_expr(
            "NULLIF",
            vec![value.clone(), string_literal("null")],
            None,
        ))),
    }
}

/// `document`, which `read` reads an element of, as PostgreSQL indexes it. A
/// `jsonb` number, string, boolean or null is the one element of an array
/// there.
///
/// # Errors
///
/// Refuses a `document` that may answer something else each time it is read.
pub(crate) fn indexed<DB: DatabaseLike>(
    read: &dyn core::fmt::Display,
    document: Expr,
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    read_again(read, document, options, as_array)
}

/// `CASE WHEN json_type(<document>) NOT IN ('array', 'object') THEN
/// json_array(json(<document>)) ELSE <document> END`.
fn as_array(document: &Expr) -> Expr {
    let call = |name: &str, argument: Expr| simple_function_expr(name, vec![argument], None);
    let is_lone = Expr::In {
        expr: Box::new(call("json_type", document.clone())),
        target: InTarget::List(vec![string_literal("array"), string_literal("object")]),
        negated: true,
        global: false,
    };
    let array = call("json_array", call("json", document.clone()));
    case_when(is_lone, array, Some(document.clone()))
}

/// The document [`as_array`] reads in `expr`.
pub(crate) fn indexed_document(expr: &Expr) -> Option<&Expr> {
    let Expr::Case { operand: None, else_result: Some(document), .. } = expr else { return None };
    (as_array(document) == *expr).then_some(document)
}

/// SQLite's path to the document itself.
const ROOT: &str = "$";

/// The document whose text [`extracted_text`] reads in `expr`, and the key it
/// reads it at, `None` for the document's own text. Answers `None` for any
/// other expression.
pub(crate) fn extracted_document(expr: &Expr) -> Option<(Expr, Option<Expr>)> {
    let (text, operand) = match expr {
        Expr::Subquery(query) => {
            let (text, operand) = bound_operand(query)?;
            (text, Some(operand))
        }
        other => (other, None),
    };
    let Expr::Case { operand: Some(kind), .. } = text else { return None };
    let Expr::Function(Function { args: FunctionArguments::List(list), .. }) = &**kind else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(value))] = list.args.as_slice() else {
        return None;
    };
    if text_of(value) != *text {
        return None;
    }
    Some(match operand.unwrap_or(value) {
        Expr::BinaryOp { left, op: BinaryOperator::Arrow, right } => {
            ((**left).clone(), Some((**right).clone()))
        }
        document => (document.clone(), None),
    })
}

/// The expression and the operand of the scalar subquery [`bound`] builds over
/// one operand.
fn bound_operand(query: &Query) -> Option<(&Expr, &Expr)> {
    let SetExpr::Select(select) = &*query.body else { return None };
    let ([SelectItem::UnnamedExpr(form)], [from]) =
        (select.projection.as_slice(), select.from.as_slice())
    else {
        return None;
    };
    let sqlparser::ast::TableFactor::Derived { subquery, .. } = &from.relation else {
        return None;
    };
    let SetExpr::Select(operands) = &*subquery.body else { return None };
    let [SelectItem::ExprWithAlias { expr: operand, .. }] = operands.projection.as_slice() else {
        return None;
    };
    let rebuilt = bound([operand.clone()], |_| Ok(form.clone())).ok()?;
    matches!(&rebuilt, Expr::Subquery(rebuilt) if **rebuilt == *query).then_some((form, operand))
}

/// The text PostgreSQL prints for the `jsonb` document `text`.
///
/// # Errors
///
/// Refuses a text `jsonb` does not read, with PostgreSQL's message.
pub(crate) fn canonical_text(text: &str) -> Result<String, Error> {
    PgJsonb::parse(text).map(|document| document.to_string()).map_err(|error| {
        Error::forward_refusal(format!(
            "{text} is not a jsonb document: PostgreSQL answers `{error}`, so the statement fails \
             there."
        ))
    })
}

/// The text `json` answers for `canonical`, a text PostgreSQL prints for a
/// `jsonb` document.
fn minified(canonical: &str) -> String {
    let (mut in_string, mut escaped) = (false, false);
    canonical
        .chars()
        .filter(|&character| {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = !in_string,
                ' ' => return in_string,
                _ => {}
            }
            true
        })
        .collect()
}

/// `value` as PostgreSQL's assignment into a `jsonb` column takes it, a cast
/// written out for anything not already `jsonb`, or `None` when the value
/// translates as written.
///
/// A literal and `NULL` are left for the column's own conversion, which reads
/// them during translation, and so is `DEFAULT`.
pub(crate) fn assignment_cast<DB: DatabaseLike>(
    value: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<Expr> {
    let as_written = match value {
        Expr::Value(ValueWithSpan { value, .. }) => !matches!(value, Value::Placeholder(_)),
        other => is_default_keyword(other) || is_jsonb_typed(other, schema, options),
    };
    (!as_written).then(|| {
        Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(value.clone()),
            data_type: DataType::JSONB,
            format: None,
        }
    })
}

/// Whether `expr` settles on the `jsonb` type.
pub(crate) fn is_jsonb_typed<DB: DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> bool {
    type_name(expr, schema, options)
        .ok()
        .flatten()
        .is_some_and(|name| name.eq_ignore_ascii_case("jsonb"))
}

/// `translated`, the translation of `source`, as the replica holds a `jsonb`
/// value and compares two of them.
///
/// # Errors
///
/// Refuses what orders two `jsonb` values, and the comparisons that read a
/// `jsonb` value out of rows or an array the translation cannot reach.
pub(crate) fn finish<DB: DatabaseLike>(
    source: &Expr,
    translated: Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let sides_fields =
        |sides: &[&Expr]| jsonb_fields(&sides.iter().copied(), None, schema, options);
    let fields = match source {
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq,
            right,
        }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => sides_fields(&[left, right]),
        Expr::Between { expr, low, high, .. } => sides_fields(&[expr, low, high]),
        Expr::In { expr, target: InTarget::List(items), .. } => {
            jsonb_fields(&core::iter::once(&**expr).chain(items), None, schema, options)
        }
        Expr::In { expr, target: InTarget::Subquery(query), .. } => {
            jsonb_fields(&core::iter::once(&**expr), Some(query), schema, options)
        }
        Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
            let elements = match unnest(right) {
                Expr::Array(array) => array.elem.as_slice(),
                _ => core::slice::from_ref(&**right),
            };
            jsonb_fields(&core::iter::once(&**left).chain(elements), None, schema, options)
        }
        Expr::Case { operand: Some(operand), conditions, .. } => {
            let arms = conditions.iter().map(|arm| &arm.condition);
            jsonb_fields(&core::iter::once(&**operand).chain(arms), None, schema, options)
        }
        _ => None,
    };
    if let Some(fields) = fields {
        let orders = match source {
            Expr::Between { .. } => true,
            Expr::BinaryOp { op, .. }
            | Expr::AnyOp { compare_op: op, .. }
            | Expr::AllOp { compare_op: op, .. } => {
                !matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq)
            }
            _ => false,
        };
        if orders {
            return Err(order_refusal(source));
        }
        return compared(source, translated, &fields, options, emit);
    }
    match source {
        Expr::Function(call) => finished_call(source, call, translated, schema, options, emit),
        Expr::Cast { expr, data_type, .. } => {
            let from_jsonb = is_jsonb_typed(expr, schema, options);
            if from_jsonb && is_text_type(data_type, schema) && !is_document_literal(expr) {
                warn_of_text(source, options, emit);
            }
            if from_jsonb
                || matches!(
                    translated,
                    Expr::Value(ValueWithSpan {
                        value: Value::Null | Value::SingleQuotedString(_),
                        ..
                    })
                )
                || !is_jsonb_typed(source, schema, options)
            {
                return Ok(translated);
            }
            warn_of_unseen_value(source, options, emit);
            Ok(document_text(translated))
        }
        _ => Ok(translated),
    }
}

/// `translated`, the translation of the call `source`, refusing an order over
/// `jsonb`, comparing the operands of `NULLIF`, reporting the calls that place
/// a key where SQLite does, and bringing the answer of a function the caller
/// registers to the text `json` answers.
///
/// # Errors
///
/// As [`finish`].
fn finished_call<DB: DatabaseLike>(
    source: &Expr,
    call: &Function,
    translated: Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let reads_jsonb = || {
        function_argument_exprs(&call.args)
            .iter()
            .any(|argument| is_jsonb_typed(argument, schema, options))
    };
    if (is_function_named(call, "greatest") || is_function_named(call, "least")) && reads_jsonb() {
        return Err(order_refusal(source));
    }
    if is_function_named(call, "nullif") && reads_jsonb() {
        return compared(source, translated, &[], options, emit);
    }
    let adds_keys = is_function_named(call, "jsonb_insert")
        || is_function_named(call, "jsonb_object")
        || is_function_named(call, "jsonb_set")
            && !matches!(
                function_argument_exprs(&call.args).get(3),
                Some(Expr::Value(ValueWithSpan { value: Value::Boolean(false), .. }))
            );
    if adds_keys {
        warn_of_unseen_value(source, options, emit);
        return Ok(translated);
    }
    if let Expr::Function(emitted) = &translated
        && last_ident(&emitted.name)
            .is_some_and(|name| !classify(&name.value.to_ascii_lowercase()).is_known())
        && is_jsonb_typed(source, schema, options)
    {
        warn_of_unseen_value(source, options, emit);
        return Ok(document_text(translated));
    }
    Ok(translated)
}

/// The fields of the row `side` writes out, none for any other expression.
fn row_fields(side: &Expr) -> &[Expr] {
    match unnest(side) {
        Expr::Tuple(fields) => fields,
        _ => &[],
    }
}

/// Which fields of the rows a comparison reads are `jsonb` on one of its
/// `sides` or in the rows of `query`. Answers an empty list when it compares
/// single values that are `jsonb`, and `None` when it reads no `jsonb`.
fn jsonb_fields<'e, DB: DatabaseLike>(
    sides: &(impl Iterator<Item = &'e Expr> + Clone),
    query: Option<&Query>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<Vec<bool>> {
    let is_jsonb = |side: &Expr| is_jsonb_typed(side, schema, options);
    let queried =
        |position| query.is_some_and(|query| answers_jsonb(query, position, schema, options));
    let width = sides.clone().map(|side| row_fields(side).len()).max().unwrap_or_default();
    if width == 0 {
        return (sides.clone().any(is_jsonb) || queried(0)).then(Vec::new);
    }
    let fields: Vec<bool> = (0..width)
        .map(|position| {
            queried(position)
                || sides.clone().any(|side| {
                    match unnest(side) {
                        Expr::Subquery(rows) => answers_jsonb(rows, position, schema, options),
                        row => row_fields(row).get(position).is_some_and(is_jsonb),
                    }
                })
        })
        .collect();
    fields.contains(&true).then_some(fields)
}

/// Whether the column `query` answers at `position` is `jsonb`.
fn answers_jsonb<DB: DatabaseLike>(
    query: &Query,
    position: usize,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> bool {
    query_output_type_name(query, position, schema, options)
        .ok()
        .flatten()
        .is_some_and(|name| name.eq_ignore_ascii_case("jsonb"))
}

/// Whether `expr` is a `jsonb` literal, whose text the translation writes.
fn is_document_literal(expr: &Expr) -> bool {
    match unnest(expr) {
        Expr::TypedString(_) => true,
        Expr::Cast { expr, .. } => {
            matches!(unnest(expr), Expr::Value(literal)
            if !matches!(literal.value, Value::Placeholder(_)))
        }
        _ => false,
    }
}

/// The refusal of `construct`, which orders `jsonb` values.
pub(crate) fn order_refusal(construct: &dyn core::fmt::Display) -> Error {
    Error::forward_refusal(format!(
        "{construct} orders jsonb values, which the replica holds as text. PostgreSQL orders them \
         by kind, by size and then by value, and SQLite orders the text by its bytes. Order by a \
         value read out of the document, as (doc ->> 'n')::integer."
    ))
}

/// Refuses `item` as an `ORDER BY` item when it is `jsonb`.
///
/// # Errors
///
/// The refusal itself.
pub(crate) fn reject_order_by<DB: DatabaseLike>(
    item: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    if is_jsonb_typed(item, schema, options) {
        return Err(order_refusal(&format_args!("ORDER BY {item}")));
    }
    Ok(())
}

/// Refuses an `ORDER BY` of the set operation `query` over a `jsonb` column of
/// its output, which names the column by position or as its first `SELECT`
/// does.
///
/// # Errors
///
/// The refusal itself.
pub(crate) fn reject_order_by_output<DB: DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(OrderByKind::Expressions(items)) = query.order_by.as_ref().map(|order| &order.kind)
    else {
        return Ok(());
    };
    let columns = first_projection(&query.body);
    for item in items {
        if output_position(&item.expr, columns)
            .is_some_and(|position| answers_jsonb(query, position, schema, options))
        {
            return Err(order_refusal(&format_args!("ORDER BY {}", item.expr)));
        }
    }
    Ok(())
}

/// The projection of the first `SELECT` of `body`, which names the output of a
/// set operation.
fn first_projection(body: &SetExpr) -> &[SelectItem] {
    match body {
        SetExpr::Select(select) => &select.projection,
        SetExpr::Query(query) => first_projection(&query.body),
        SetExpr::SetOperation { left, .. } => first_projection(left),
        _ => &[],
    }
}

/// `translated`, the translation of the comparison `source`, over the text
/// `json` answers for each side, or for the `fields` of each side that are
/// `jsonb` when the sides are rows.
///
/// # Errors
///
/// Refuses a comparison that reads rows or an array the text cannot be written
/// around.
fn compared<DB: DatabaseLike>(
    source: &Expr,
    mut translated: Expr,
    fields: &[bool],
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    if !compare_documents(&mut translated, fields)? {
        return Err(Error::forward_refusal(format!(
            "{source} compares jsonb values as documents, and SQLite would compare the stored \
             text, whose spacing may differ between two equal documents. List the values, as \
             doc IN ('1'::jsonb, '2'::jsonb), or select them as one named column."
        )));
    }
    warn(
        "jsonb comparison",
        source,
        "a comparison of JSON text",
        "PostgreSQL compares the documents, so 1.0 equals 1. The replica compares the text \
         SQLite's json answers for each side, where a number written another way, another order of \
         the keys or a duplicate key makes two texts differ.",
        options,
        emit,
    );
    Ok(translated)
}

/// Compares the sides of `comparison` as the text `json` answers for them, or
/// for their `fields` that are `jsonb` when the sides are rows. Answers `false`
/// for a shape it cannot write that text into.
///
/// # Errors
///
/// Refuses a literal side `jsonb` does not read.
fn compare_documents(comparison: &mut Expr, fields: &[bool]) -> Result<bool, Error> {
    match comparison {
        Expr::Nested(inner) => compare_documents(inner, fields),
        Expr::BinaryOp { left, op: BinaryOperator::Eq | BinaryOperator::NotEq, right }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => compare_sides([&mut **left, right], fields),
        Expr::In { expr, target: InTarget::List(items), .. } => {
            compare_sides(core::iter::once(&mut **expr).chain(items), fields)
        }
        Expr::In { expr, target: InTarget::Subquery(query), .. } => {
            Ok(compare_side(expr, fields)? && compare_rows(&mut query.body, fields)?)
        }
        Expr::Case { operand: Some(operand), conditions, .. } => {
            let arms = conditions.iter_mut().map(|arm| &mut arm.condition);
            compare_sides(core::iter::once(&mut **operand).chain(arms), fields)
        }
        Expr::Function(Function { args: FunctionArguments::List(list), .. }) => {
            let arguments = list.args.iter_mut().filter_map(|argument| {
                match argument {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(side)) => Some(side),
                    _ => None,
                }
            });
            compare_sides(arguments, fields)
        }
        _ => Ok(false),
    }
}

/// [`compare_side`] of each of `sides`, `false` when one of them is `false`.
///
/// # Errors
///
/// As [`compare_side`].
fn compare_sides<'e>(
    sides: impl IntoIterator<Item = &'e mut Expr>,
    fields: &[bool],
) -> Result<bool, Error> {
    for side in sides {
        if !compare_side(side, fields)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// [`compare_side`] of the columns `rows` answers, `false` when they are not
/// written out.
///
/// # Errors
///
/// As [`compare_side`].
fn compare_rows(rows: &mut SetExpr, fields: &[bool]) -> Result<bool, Error> {
    match rows {
        SetExpr::Select(select) => {
            let mut columns = Vec::with_capacity(select.projection.len());
            for item in &mut select.projection {
                let (SelectItem::UnnamedExpr(column)
                | SelectItem::ExprWithAlias { expr: column, .. }) = item
                else {
                    return Ok(false);
                };
                columns.push(column);
            }
            compare_columns(columns, fields)
        }
        SetExpr::Query(query) => compare_rows(&mut query.body, fields),
        SetExpr::SetOperation { left, right, .. } => {
            Ok(compare_rows(left, fields)? && compare_rows(right, fields)?)
        }
        SetExpr::Values(values) => {
            for row in &mut values.rows {
                if !compare_columns(row.iter_mut().collect(), fields)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Replaces the one column, or the columns that are `jsonb` among `fields`,
/// with the text `json` answers for them. Answers `false` when `columns` are
/// not that many.
///
/// # Errors
///
/// As [`compare_side`].
fn compare_columns(columns: Vec<&mut Expr>, fields: &[bool]) -> Result<bool, Error> {
    let fields = if fields.is_empty() { &[true] } else { fields };
    if columns.len() != fields.len() {
        return Ok(false);
    }
    for (column, _) in columns.into_iter().zip(fields).filter(|(_, is_jsonb)| **is_jsonb) {
        compare_value(column)?;
    }
    Ok(true)
}

/// Replaces `side`, or its `fields` that are `jsonb` when it is a row, with the
/// text `json` answers for it. Answers `false` when the row is not written out.
///
/// # Errors
///
/// Refuses a literal `jsonb` does not read.
fn compare_side(side: &mut Expr, fields: &[bool]) -> Result<bool, Error> {
    if fields.is_empty() {
        compare_value(side)?;
        return Ok(true);
    }
    match side {
        Expr::Nested(inner) => compare_side(inner, fields),
        Expr::Tuple(row) => compare_columns(row.iter_mut().collect(), fields),
        Expr::Subquery(query) => compare_rows(&mut query.body, fields),
        _ => Ok(false),
    }
}

/// Replaces `value` with the text `json` answers for it.
///
/// # Errors
///
/// Refuses a literal `jsonb` does not read.
fn compare_value(value: &mut Expr) -> Result<(), Error> {
    if let Some(text) = single_quoted_literal(value) {
        *value = string_literal(&minified(&canonical_text(text)?));
        return Ok(());
    }
    let written = core::mem::replace(value, Expr::Value(Value::Null.with_empty_span()));
    *value = document_text(written);
    Ok(())
}

/// The text `json` answers for the translated `value`, which is `value` when
/// SQLite's JSON functions wrote it.
pub(crate) fn document_text(value: Expr) -> Expr {
    if is_document_text(&value) { value } else { simple_function_expr("json", vec![value], None) }
}

/// Whether the translated `value` answers a document without whitespace.
fn is_document_text(value: &Expr) -> bool {
    match value {
        Expr::Nested(inner) => is_document_text(inner),
        Expr::Value(literal) => literal.value == Value::Null,
        Expr::BinaryOp { op: BinaryOperator::Arrow, .. } => true,
        Expr::Function(call) => {
            last_ident(&call.name).is_some_and(|name| {
                DOCUMENT_FUNCTIONS.iter().any(|known| name.value.eq_ignore_ascii_case(known))
            })
        }
        Expr::Case { conditions, else_result, .. } => {
            conditions
                .iter()
                .map(|arm| &arm.result)
                .chain(else_result.as_deref())
                .all(is_document_text)
        }
        _ => false,
    }
}

/// Whether a cast to `data_type` answers text.
pub(crate) fn is_text_type<DB: DatabaseLike>(data_type: &DataType, schema: &DB) -> bool {
    matches!(
        crate::impls::type_kind::TypeKind::of(
            crate::impls::type_kind::written_type(data_type, schema).as_ref(),
            schema
        ),
        crate::impls::type_kind::TypeKind::Text
            | crate::impls::type_kind::TypeKind::VarChar { .. }
            | crate::impls::type_kind::TypeKind::Char { .. }
            | crate::impls::type_kind::TypeKind::Json
    )
}

/// A cast to `jsonb`: a literal as the text PostgreSQL prints for it, and
/// anything else as its own translation, which [`finish`] passes through
/// `json`.
///
/// # Errors
///
/// Refuses a literal `jsonb` does not read.
pub(crate) fn cast_operand(
    operand: &Expr,
    translated: impl FnOnce() -> Result<Expr, Error>,
) -> Result<Expr, Error> {
    match operand {
        Expr::Value(ValueWithSpan { value, .. }) => {
            document_literal(value).unwrap_or_else(translated)
        }
        _ => translated(),
    }
}

/// A string literal of any PostgreSQL spelling as the text PostgreSQL prints
/// for the `jsonb` document it holds, or `None` for any other value.
///
/// # Errors
///
/// Refuses a literal `jsonb` does not read.
pub(crate) fn document_literal(value: &Value) -> Option<Result<Expr, Error>> {
    let canonical = match value {
        Value::SingleQuotedString(text) => canonical_text(text),
        other => {
            canonical_text(&crate::impls::translator_impls::expr::postgres_string_literal_text(
                other,
            )?)
        }
    };
    Some(canonical.map(|canonical| string_literal(&canonical)))
}
