//! SQLite idioms this crate invents: builder and recognizer side by side.
//!
//! The forward direction lowers a PostgreSQL construct onto a SQLite shape no
//! grammar owns, and the reverse direction must read that exact shape back to
//! translate the crate's own output.

use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentList, FunctionArguments, UnaryOperator, Value, ValueWithSpan,
    helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        expr_helpers::{case_when, concat, is_not_null, is_null, not_predicate},
        function_helpers::{
            integer_literal, number_literal, simple_function_expr, single_quoted_literal,
            string_literal,
        },
        object_name::last_ident,
    },
    traits::UuidRepresentation,
};

// ── ILIKE case folding ──────────────────────────────────────────────────────

/// `lower(<expr>)`, the case fold ILIKE lowers onto.
#[must_use]
pub(crate) fn wrap_with_lower(expr: Expr) -> Expr {
    simple_function_expr("lower", vec![expr], None)
}

/// The argument of a `lower(...)` call the forward ILIKE rewrite emitted.
///
/// Rebuilding the call through the builder and comparing is what keeps the two
/// directions in step: a `lower` carrying a window, a filter, a modifier, or a
/// different spelling is not what the rewrite emits, so it is not restored.
#[must_use]
pub(crate) fn forward_lower_argument(expr: &Expr) -> Option<&Expr> {
    let Expr::Function(function) = expr else {
        return None;
    };
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))] = list.args.as_slice() else {
        return None;
    };
    (wrap_with_lower(argument.clone()) == *expr).then_some(argument)
}

// ── random() over the unit interval ─────────────────────────────────────────

/// PostgreSQL's `random()` (a double in `[0, 1)`) as
/// `(CAST(random() AS REAL) + 9223372036854775808.0) / 18446744073709551616.0`.
///
/// The shift-then-divide form avoids `ABS(-9223372036854775808)` overflow in
/// SQLite, whose `random()` answers a signed 64-bit integer.
#[must_use]
pub(crate) fn uniform_random_float() -> Expr {
    let random_call = simple_function_expr("random", vec![], None);
    let random_as_real = Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(random_call),
        data_type: DataType::Real,
        format: None,
    };
    let shifted = Expr::BinaryOp {
        left: Box::new(random_as_real),
        op: BinaryOperator::Plus,
        right: Box::new(number_literal("9223372036854775808.0")),
    };
    Expr::BinaryOp {
        left: Box::new(Expr::Nested(Box::new(shifted))),
        op: BinaryOperator::Divide,
        right: Box::new(number_literal("18446744073709551616.0")),
    }
}

/// True when `expr` is exactly what [`uniform_random_float`] builds.
#[must_use]
pub(crate) fn is_uniform_random_float(expr: &Expr) -> bool {
    let Expr::BinaryOp { left, op: BinaryOperator::Divide, right } = expr else {
        return false;
    };
    // Outer divisor must be the normalization constant.
    let Expr::Value(ValueWithSpan { value: Value::Number(divisor, _), .. }) = right.as_ref() else {
        return false;
    };
    if divisor != "18446744073709551616.0" {
        return false;
    }
    // Left side must be a parenthesized addition.
    let Expr::Nested(inner) = left.as_ref() else {
        return false;
    };
    let Expr::BinaryOp { left: cast_expr, op: BinaryOperator::Plus, right: addend } =
        inner.as_ref()
    else {
        return false;
    };
    // Addend must be the shift constant.
    let Expr::Value(ValueWithSpan { value: Value::Number(shift, _), .. }) = addend.as_ref() else {
        return false;
    };
    if shift != "9223372036854775808.0" {
        return false;
    }
    // Cast must be CAST(random() AS REAL).
    let Expr::Cast { expr: inner_expr, data_type: DataType::Real, kind: CastKind::Cast, .. } =
        cast_expr.as_ref()
    else {
        return false;
    };
    // Inner expression must be random().
    let Expr::Function(func) = inner_expr.as_ref() else {
        return false;
    };
    let name = func.name.0.last().and_then(|p| p.as_ident()).map(|i| i.value.to_ascii_lowercase());
    name.as_deref() == Some("random")
        && matches!(&func.args, FunctionArguments::List(l) if l.args.is_empty())
}

// ── gen_random_uuid() with no UUID function named ───────────────────────────

/// A version 4 UUID in the form `representation` stores, lowercase
/// hyphenated text when none is set.
///
/// `random() & 3` picks the digit holding the variant bits, never negative as
/// `random() % 4` can be.
#[must_use]
pub(crate) fn random_uuid(representation: Option<UuidRepresentation>) -> Expr {
    let bytes = |count| {
        let blob = simple_function_expr("randomblob", vec![integer_literal(count)], None);
        simple_function_expr("hex", vec![blob], None)
    };
    // `substr` as the parser reads it back.
    let part = |text: Expr, from: Expr, length: Option<Expr>| {
        Expr::Substring {
            expr: Box::new(text),
            substring_from: Some(Box::new(from)),
            substring_for: length.map(Box::new),
            special: true,
            shorthand: true,
        }
    };
    // The digits of `count` bytes but the first, whose place a fixed one takes.
    let after_first = |count| part(bytes(count), integer_literal(2), None);
    let choice = Expr::BinaryOp {
        left: Box::new(simple_function_expr("random", vec![], None)),
        op: BinaryOperator::BitwiseAnd,
        right: Box::new(integer_literal(3)),
    };
    let position = Expr::BinaryOp {
        left: Box::new(integer_literal(1)),
        op: BinaryOperator::Plus,
        right: Box::new(Expr::Nested(Box::new(choice))),
    };
    let variant = part(string_literal("89AB"), position, Some(integer_literal(1)));
    let (name, digits) = if representation == Some(UuidRepresentation::Blob) {
        ("unhex", vec![bytes(6), string_literal("4"), after_first(2), variant, after_first(8)])
    } else {
        (
            "lower",
            vec![
                bytes(4),
                string_literal("-"),
                bytes(2),
                string_literal("-4"),
                after_first(2),
                string_literal("-"),
                variant,
                after_first(2),
                string_literal("-"),
                bytes(6),
            ],
        )
    };
    simple_function_expr(name, digits.into_iter().reduce(concat).into_iter().collect(), None)
}

/// True when `expr` is exactly what [`random_uuid`] builds for either
/// representation.
#[must_use]
pub(crate) fn is_random_uuid(expr: &Expr) -> bool {
    let Expr::Function(function) = expr else {
        return false;
    };
    let representation = match last_ident(&function.name).map(|name| name.value.as_str()) {
        Some("unhex") => UuidRepresentation::Blob,
        Some("lower") => UuidRepresentation::Text,
        _ => return false,
    };
    random_uuid(Some(representation)) == *expr
}

// ── LOCALTIMESTAMP and LOCALTIME ────────────────────────────────────────────

/// True when `args` is exactly `('now', 'localtime')`, the list the reverse
/// of `datetime(...)` and `time(...)` reads as PostgreSQL's `localtimestamp`
/// and `localtime`.
#[must_use]
pub(crate) fn is_now_localtime_args(args: &FunctionArguments) -> bool {
    let FunctionArguments::List(list) = args else { return false };
    let [first, second] = list.args.as_slice() else { return false };
    let is_now = matches!(
        first,
        FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(s), ..
        }))) if s == "now"
    );
    let is_localtime = matches!(
        second,
        FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(s), ..
        }))) if s == "localtime"
    );
    is_now && is_localtime
}

// ── ascii over a possibly empty string ──────────────────────────────────────

/// PostgreSQL's `ascii(x)` as `CASE WHEN x = '' THEN 0 ELSE unicode(x) END`.
///
/// `x` is read twice; callers refuse volatile operands before invoking this.
#[must_use]
pub(crate) fn ascii_code_point(expr: Expr) -> Expr {
    case_when(
        Expr::BinaryOp {
            left: Box::new(expr.clone()),
            op: BinaryOperator::Eq,
            right: Box::new(string_literal("")),
        },
        integer_literal(0),
        Some(simple_function_expr("unicode", vec![expr], None)),
    )
}

/// The argument of the [`ascii_code_point`] shape, or `None` for anything
/// else. Rebuild-and-compare, like [`forward_lower_argument`].
#[must_use]
pub(crate) fn ascii_code_point_argument(expr: &Expr) -> Option<&Expr> {
    let Expr::Case { else_result: Some(else_result), .. } = expr else {
        return None;
    };
    let Expr::Function(unicode_call) = else_result.as_ref() else {
        return None;
    };
    let FunctionArguments::List(list) = &unicode_call.args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))] = list.args.as_slice() else {
        return None;
    };
    (ascii_code_point(argument.clone()) == *expr).then_some(argument)
}

// ── membership over delimited text ──────────────────────────────────────────

/// `x = ANY(string_to_array(a, d))`, and its `<> ALL` negation, as
/// `CASE WHEN a IS NOT NULL THEN a <> '' AND instr(x, d) = 0
/// AND instr(d || a || d, d || x || d) > 0 END`, under `NOT (...)` when
/// negated.
///
/// Surrounding both the text and the left side with the delimiter is what
/// makes the search find a whole element rather than a substring of one.
/// The rest is PostgreSQL's answer for the degenerate operands, measured at
/// PostgreSQL 17 over every combination of an empty, NULL and
/// delimiter-carrying text and left side. An empty text splits into no
/// elements, where surrounding it with delimiters alone would read as one
/// empty element. The split never produces an element carrying the
/// delimiter, so a left side that carries one is no element even when the
/// delimited text holds it verbatim. A NULL text answers NULL for every left
/// side, which the delimiter test alone would turn into false, so the whole
/// predicate hangs off `a IS NOT NULL`. A NULL left side answers NULL
/// through `instr()`, which is how an unset session setting denies a row.
///
/// `text` is read three times and `left` twice; callers refuse volatile
/// operands before invoking this.
#[must_use]
pub(crate) fn delimited_membership(left: Expr, text: Expr, delimiter: char, negated: bool) -> Expr {
    let mut encoded = [0u8; 4];
    let delimiter: &str = delimiter.encode_utf8(&mut encoded);
    let surrounded =
        |inner: Expr| concat(concat(string_literal(delimiter), inner), string_literal(delimiter));
    let whole_element = Expr::BinaryOp {
        left: Box::new(simple_function_expr(
            "instr",
            vec![left.clone(), string_literal(delimiter)],
            None,
        )),
        op: BinaryOperator::Eq,
        right: Box::new(integer_literal(0)),
    };
    let text_is_present = is_not_null(text.clone());
    let text_is_split = Expr::BinaryOp {
        left: Box::new(text.clone()),
        op: BinaryOperator::NotEq,
        right: Box::new(string_literal("")),
    };
    let found = Expr::BinaryOp {
        left: Box::new(simple_function_expr(
            "instr",
            vec![surrounded(text), surrounded(left)],
            None,
        )),
        op: BinaryOperator::Gt,
        right: Box::new(integer_literal(0)),
    };
    let membership = Expr::BinaryOp {
        left: Box::new(Expr::BinaryOp {
            left: Box::new(text_is_split),
            op: BinaryOperator::And,
            right: Box::new(whole_element),
        }),
        op: BinaryOperator::And,
        right: Box::new(found),
    };
    let guarded = case_when(text_is_present, membership, None);
    if negated { not_predicate(guarded) } else { guarded }
}

/// The operands of a [`delimited_membership`] shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DelimitedMembership<'e> {
    /// The value tested for membership.
    pub left: &'e Expr,
    /// The delimited text.
    pub text: &'e Expr,
    /// The single character the text is split on.
    pub delimiter: char,
    /// True for the `<> ALL` negation.
    pub negated: bool,
}

/// The operands of the [`delimited_membership`] shape, or `None` for anything
/// else. Rebuild-and-compare, like [`forward_lower_argument`].
#[must_use]
pub(crate) fn delimited_membership_operands(expr: &Expr) -> Option<DelimitedMembership<'_>> {
    let (body, negated) = match expr {
        Expr::UnaryOp { op: UnaryOperator::Not, expr: nested } => {
            match nested.as_ref() {
                Expr::Nested(inner) => (inner.as_ref(), true),
                _ => return None,
            }
        }
        _ => (expr, false),
    };
    let Expr::Case { conditions, .. } = body else {
        return None;
    };
    let [CaseWhen { result, .. }] = conditions.as_slice() else {
        return None;
    };
    let Expr::BinaryOp { right: found, .. } = result else {
        return None;
    };
    let Expr::BinaryOp { left: search, .. } = found.as_ref() else {
        return None;
    };
    let Expr::Function(search) = search.as_ref() else {
        return None;
    };
    let FunctionArguments::List(list) = &search.args else {
        return None;
    };
    let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(text)),
        FunctionArg::Unnamed(FunctionArgExpr::Expr(left)),
    ] = list.args.as_slice()
    else {
        return None;
    };
    let (delimiter, text) = surrounded_operand(text)?;
    let (_, left) = surrounded_operand(left)?;
    (delimited_membership(left.clone(), text.clone(), delimiter, negated) == *expr)
        .then_some(DelimitedMembership { left, text, delimiter, negated })
}

/// The delimiter and operand of `d || operand || d`, as the concatenation
/// parses.
fn surrounded_operand(expr: &Expr) -> Option<(char, &Expr)> {
    let Expr::BinaryOp { left: inner, op: BinaryOperator::StringConcat, .. } = expr else {
        return None;
    };
    let Expr::BinaryOp { left: delimiter, op: BinaryOperator::StringConcat, right: operand } =
        inner.as_ref()
    else {
        return None;
    };
    Some((single_character(single_quoted_literal(delimiter)?)?, operand))
}

/// The one character `text` spells, or `None` for any other length.
#[must_use]
pub(crate) fn single_character(text: &str) -> Option<char> {
    let mut characters = text.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => Some(character),
        _ => None,
    }
}

// ── infinite dates and timestamps ───────────────────────────────────────────

/// The REAL infinity of the replica, `9e999` or `-9e999`, which SQLite reads
/// as IEEE ±infinity and which stands for PostgreSQL's numeric `Infinity`.
#[must_use]
pub(crate) fn numeric_infinity(negative: bool) -> Expr {
    let positive = number_literal("9e999");
    if negative {
        Expr::UnaryOp { op: UnaryOperator::Minus, expr: Box::new(positive) }
    } else {
        positive
    }
}

/// Whether `expr` is the negative [`numeric_infinity`], or `None` when it is
/// neither.
#[must_use]
pub(crate) fn numeric_infinity_sign(expr: &Expr) -> Option<bool> {
    [false, true].into_iter().find(|&negative| *expr == numeric_infinity(negative))
}

/// `CASE operand WHEN 'infinity' THEN … WHEN '-infinity' THEN … ELSE finite
/// END`, answering an infinite `date`, `timestamp` or `timestamptz` operand
/// as `answer` says and every other one through `finite`.
///
/// A NULL operand falls to `finite`, which answers NULL for it. `operand` is
/// read twice, once here and once inside `finite`.
#[must_use]
pub(crate) fn infinite_temporal_guard(
    operand: Expr,
    answer: crate::impls::temporal_infinity::InfiniteAnswer,
    finite: Expr,
) -> Expr {
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(operand)),
        conditions: infinite_temporal_arms(answer),
        else_result: Some(Box::new(finite)),
    }
}

/// The operand and the finite lowering of an [`infinite_temporal_guard`] that
/// keeps the operand's own infinity, parenthesised or not, or `expr` back for
/// anything else.
pub(crate) fn split_same_temporal_guard(expr: Expr) -> Result<(Expr, Expr), Box<Expr>> {
    use crate::impls::temporal_infinity::InfiniteAnswer;
    match expr {
        Expr::Nested(inner) => {
            split_same_temporal_guard(*inner).map_err(|inner| Box::new(Expr::Nested(inner)))
        }
        Expr::Case { operand: Some(operand), conditions, else_result: Some(finite), .. }
            if conditions == infinite_temporal_arms(InfiniteAnswer::Same) =>
        {
            Ok((*operand, *finite))
        }
        other => Err(Box::new(other)),
    }
}

/// The two `WHEN` arms of an [`infinite_temporal_guard`].
fn infinite_temporal_arms(
    answer: crate::impls::temporal_infinity::InfiniteAnswer,
) -> Vec<CaseWhen> {
    use crate::impls::{
        temporal_infinity::InfiniteAnswer,
        temporal_literals::{INFINITY, NEGATIVE_INFINITY},
    };
    [(INFINITY, false), (NEGATIVE_INFINITY, true)]
        .into_iter()
        .map(|(text, negative)| {
            CaseWhen {
                condition: string_literal(text),
                result: match answer {
                    InfiniteAnswer::Same => string_literal(text),
                    InfiniteAnswer::Null => Expr::Value(Value::Null.with_empty_span()),
                    InfiniteAnswer::Signed => numeric_infinity(negative),
                },
            }
        })
        .collect()
}

/// `CASE epoch WHEN 9e999 THEN 'infinity' WHEN -9e999 THEN '-infinity' ELSE
/// finite END`, the timestamp an epoch of `epoch` seconds stands for.
#[must_use]
pub(crate) fn infinite_epoch_guard(epoch: Expr, finite: Expr) -> Expr {
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(epoch)),
        conditions: infinite_epoch_arms(),
        else_result: Some(Box::new(finite)),
    }
}

fn infinite_epoch_arms() -> Vec<CaseWhen> {
    use crate::impls::temporal_literals::{INFINITY, NEGATIVE_INFINITY};
    [(false, INFINITY), (true, NEGATIVE_INFINITY)]
        .into_iter()
        .map(|(negative, text)| {
            CaseWhen { condition: numeric_infinity(negative), result: string_literal(text) }
        })
        .collect()
}

/// The finite lowering inside an [`infinite_epoch_guard`], or `None` for
/// anything else.
#[must_use]
pub(crate) fn infinite_epoch_guard_finite(expr: &Expr) -> Option<&Expr> {
    let Expr::Case { operand: Some(_), conditions, else_result: Some(finite), .. } = expr else {
        return None;
    };
    (infinite_epoch_arms() == *conditions).then_some(finite.as_ref())
}

/// `CASE WHEN other IS NULL THEN NULL ELSE guarded END`, the
/// [`infinite_temporal_guard`] `guarded` of an operation that answers NULL
/// for a NULL `other` operand over an infinite one too.
#[must_use]
pub(crate) fn strict_infinite_temporal_guard(other: Expr, guarded: Expr) -> Expr {
    crate::impls::expr_helpers::case_when(
        is_null(other),
        Expr::Value(Value::Null.with_empty_span()),
        Some(guarded),
    )
}

/// The finite lowering inside an [`infinite_temporal_guard`], bare or under a
/// [`strict_infinite_temporal_guard`], or `None` for anything else.
#[must_use]
pub(crate) fn infinite_temporal_guard_finite(expr: &Expr) -> Option<&Expr> {
    use crate::impls::temporal_infinity::InfiniteAnswer;
    if let Expr::Case { operand: None, conditions, else_result: Some(guarded), .. } = expr
        && let [CaseWhen { condition: Expr::IsNull { .. }, result: Expr::Value(null) }] =
            conditions.as_slice()
        && null.value == Value::Null
    {
        return infinite_temporal_guard_finite(guarded);
    }
    let Expr::Case { operand: Some(_), conditions, else_result: Some(finite), .. } = expr else {
        return None;
    };
    [InfiniteAnswer::Same, InfiniteAnswer::Null, InfiniteAnswer::Signed]
        .into_iter()
        .any(|answer| infinite_temporal_arms(answer) == *conditions)
        .then_some(finite.as_ref())
}

// ── empty-set aggregates ─────────────────────────────────────────────────────

/// `NULLIF(<aggregate>, '[]')`: `json_group_array` answers `'[]'` over no
/// rows where PostgreSQL's `json_agg` and `array_agg` answer NULL, and a
/// non-empty aggregate always carries an element, so `'[]'` can only mean no
/// rows.
#[must_use]
pub(crate) fn nullif_empty_json_array(aggregate: Expr) -> Expr {
    simple_function_expr("NULLIF", vec![aggregate, string_literal("[]")], None)
}

/// `NULLIF(<aggregate>, '{}')`: the [`nullif_empty_json_array`] treatment for
/// `json_group_object`, whose empty answer is `'{}'`.
#[must_use]
pub(crate) fn nullif_empty_json_object(aggregate: Expr) -> Expr {
    simple_function_expr("NULLIF", vec![aggregate, string_literal("{}")], None)
}

// ── boolean aggregates ───────────────────────────────────────────────────────

/// `NOT (NOT x)`, the operand `bool_or` lowers onto under `max` and
/// `bool_and` and `every` under `min`.
///
/// The double negation reads `x` once and answers 1, 0 or NULL by SQLite's
/// truthiness, which is PostgreSQL's for every value a translated boolean
/// holds, a bare integer column holding 5 included. `max` and `min` then skip
/// a NULL and answer NULL over no rows, as the PostgreSQL aggregates do.
#[must_use]
pub(crate) fn boolean_truthiness(expr: Expr) -> Expr {
    not_predicate(not_predicate(expr))
}

/// The PostgreSQL aggregate and its arguments without the lowering when
/// `func` is `max` or `min` over the [`boolean_truthiness`] shape, or `None`
/// for anything else.
#[must_use]
pub(crate) fn boolean_aggregate_unlowered(
    func: &Function,
) -> Option<(&'static str, FunctionArguments)> {
    let [name] = func.name.0.as_slice() else {
        return None;
    };
    let aggregate = match name.as_ident()?.value.to_ascii_lowercase().as_str() {
        "max" => "bool_or",
        "min" => "bool_and",
        _ => return None,
    };
    if let FunctionArguments::List(list) = &func.args
        && let [
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: outer,
            })),
        ] = list.args.as_slice()
        && let Expr::Nested(outer) = outer.as_ref()
        && let Expr::UnaryOp { op: UnaryOperator::Not, expr: inner } = outer.as_ref()
        && let Expr::Nested(operand) = inner.as_ref()
    {
        return Some((
            aggregate,
            FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: list.duplicate_treatment,
                args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(operand.as_ref().clone()))],
                clauses: list.clauses.clone(),
            }),
        ));
    }
    None
}

/// Returns the inner `Function` if `func` matches
/// `NULLIF(json_group_array(...), '[]')`, the shape
/// [`nullif_empty_json_array`] builds for `json_agg` and `array_agg`.
#[must_use]
pub(crate) fn extract_json_group_array_nullif(func: &Function) -> Option<&Function> {
    extract_nullif_wrapped(func, "json_group_array", "[]")
}

/// Returns the inner `Function` if `func` matches
/// `NULLIF(json_group_object(...), '{}')`, the shape
/// [`nullif_empty_json_object`] builds for `json_object_agg`.
#[must_use]
pub(crate) fn extract_json_group_object_nullif(func: &Function) -> Option<&Function> {
    extract_nullif_wrapped(func, "json_group_object", "{}")
}

/// `NULLIF(<inner_name>(...), '<sentinel>')`, answering the inner call, the
/// first argument.
pub(crate) fn extract_nullif_wrapped<'e>(
    func: &'e Function,
    inner_name: &str,
    sentinel: &str,
) -> Option<&'e Function> {
    let (inner, compared) = nullif_wrapped_call(func, inner_name)?;
    (crate::impls::function_helpers::single_quoted_literal(compared) == Some(sentinel))
        .then_some(inner)
}

/// The call and comparison operand of `NULLIF(<inner_name>(...), ...)`.
pub(crate) fn nullif_wrapped_call<'e>(
    func: &'e Function,
    inner_name: &str,
) -> Option<(&'e Function, &'e Expr)> {
    let outer_name = func.name.0.last().and_then(|p| p.as_ident())?;
    if !outer_name.value.eq_ignore_ascii_case("nullif") {
        return None;
    }
    let FunctionArguments::List(list) = &func.args else { return None };
    let [first, second] = list.args.as_slice() else { return None };
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Function(inner))) = first else {
        return None;
    };
    let found = inner.name.0.last().and_then(|p| p.as_ident())?;
    if !found.value.eq_ignore_ascii_case(inner_name) {
        return None;
    }
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(compared)) = second else { return None };
    Some((inner, compared))
}
