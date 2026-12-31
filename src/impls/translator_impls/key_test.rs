//! The `jsonb` operators `?`, `?|` and `?&`, which test a document for keys.
//!
//! PostgreSQL finds a text among the keys of an object, among the elements of
//! an array that are strings, or in a document that is that string. SQLite's
//! `json_each` answers a row for each of these, so a test looks for the row
//! holding the text.
//!
//! SQLite takes no subquery in a `CHECK`, so a check testing keys leaves its
//! table for [`check_triggers`](super::check_triggers). An index, a generated
//! column and the check of an added column or of a domain have no such form.

use alloc::borrow::Cow;
use core::ops::ControlFlow;

use sql_traits::{
    traits::{CheckConstraintLike, DatabaseLike, TableLike},
    utils::walk::walk_expressions,
};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CreateTable, Expr, FunctionArg, FunctionArgExpr, Ident, ObjectName,
    SetExpr, TableFactor, helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        bind_once::{bound, is_atomic},
        expr_helpers::{case_when, is_not_null},
        function_helpers::{
            integer_literal, simple_function_expr, single_quoted_literal, string_literal,
        },
        object_name::last_ident,
        query_builder::{from_relation, single_expr_query, table_function_factor},
        replay::{calls_replay, reject_duplicated_operand},
        reverse_translator_impls::json_each_rows::JSON_EACH_COLUMNS,
        translator_impls::{
            array::references_a_column,
            check_triggers::{CheckedTable, TriggerConstraint, check_slots, without},
            clock_check::judged_as_written,
            expr::fold_predicates,
            query::is_aggregate_call,
        },
    },
    options::TranslationContext,
    warnings::WarningSink,
};

/// The table function walking a document, which also names its rows.
const JSON_EACH: &str = "json_each";

/// `document <operator> keys` for a translated `document`, `NULL` where the
/// document is.
///
/// # Errors
///
/// Refuses a position SQLite takes no subquery in, and a document that answers
/// something else each time or that a subquery would compute over other rows.
pub(crate) fn key_test<DB: DatabaseLike>(
    operator: &BinaryOperator,
    document: Expr,
    keys: &[&str],
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    if !options.allows_subqueries() {
        return Err(Error::forward_refusal(format!(
            "{document} {operator} reads the elements of its document through a subquery, and \
             SQLite does not allow one in this position. Of the constraints only a CHECK declared \
             in CREATE TABLE has another form, as triggers. Move the test to a query or to such a \
             CHECK."
        )));
    }
    let all = *operator == BinaryOperator::QuestionAnd;
    let fold = if all { BinaryOperator::And } else { BinaryOperator::Or };
    let test = |document: &Expr| {
        let held = keys.iter().map(|key| holds_key(document, key)).collect();
        case_when(is_not_null(document.clone()), fold_predicates(held, &fold, all), None)
    };
    if is_atomic(&document) && !reads_as_element(&document) {
        return Ok(test(&document));
    }
    if !calls_replay(&document, options) {
        return Err(reject_duplicated_operand(&operator.to_string(), &document));
    }
    if computed_over_subquery(&document) {
        return Err(Error::forward_refusal(format!(
            "{document} {operator} reads its document through a subquery, which would compute the \
             aggregate or window function over the subquery's own row. Compute the document in a \
             derived table first and test it from there."
        )));
    }
    bound([document], |[document]| Ok(test(document)))
}

/// Whether `document`, written as an argument of `json_each`, would name a
/// column of `json_each` itself.
fn reads_as_element(document: &Expr) -> bool {
    matches!(document, Expr::Identifier(name)
        if JSON_EACH_COLUMNS.iter().any(|column| name.value.eq_ignore_ascii_case(column)))
}

/// Whether `document` calls a function that a subquery would compute over its
/// own rows. An aggregate reading a column of the enclosing query stays the
/// enclosing query's.
fn computed_over_subquery(document: &Expr) -> bool {
    walk_expressions(document, |node| {
        match node {
            Expr::Function(call)
                if call.over.is_some()
                    || (is_aggregate_call(call) && !references_a_column(node)) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// Whether `document`, which is set, holds `key` as [`key_lookup`] reads it
/// back.
fn holds_key(document: &Expr, key: &str) -> Expr {
    let column =
        |name: &str| Expr::CompoundIdentifier(vec![Ident::new(JSON_EACH), Ident::new(name)]);
    let is_text = |value: Expr| equals(value, string_literal("text"));
    // An object's row has its key, an array's its position, and a lone
    // value's none.
    let text = Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![
            CaseWhen {
                condition: is_text(simple_function_expr("typeof", vec![column("key")], None)),
                result: column("key"),
            },
            CaseWhen { condition: is_text(column("type")), result: column("atom") },
        ],
        else_result: None,
    };
    let elements = table_function_factor(JSON_EACH, vec![document.clone()], None, false);
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            integer_literal(1),
            from_relation(elements),
            Some(equals(text, string_literal(key))),
        )),
        negated: false,
    }
}

fn equals(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::Eq, right: Box::new(right) }
}

/// The document and the key of a lookup [`key_test`] wrote.
pub(crate) fn key_lookup(expr: &Expr) -> Option<(&Expr, &str)> {
    let Expr::Exists { subquery, negated: false } = expr else { return None };
    let SetExpr::Select(select) = subquery.body.as_ref() else { return None };
    let [source] = select.from.as_slice() else { return None };
    let TableFactor::Table { name, args: Some(arguments), .. } = &source.relation else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(document))] = arguments.args.as_slice() else {
        return None;
    };
    let Some(Expr::BinaryOp { op: BinaryOperator::Eq, right, .. }) = &select.selection else {
        return None;
    };
    let key = single_quoted_literal(right)?;
    (names_json_each(name) && holds_key(document, key) == *expr).then_some((document, key))
}

fn names_json_each(name: &ObjectName) -> bool {
    last_ident(name).is_some_and(is_json_each)
}

/// Whether `name` qualifies a column of a walk over a document.
pub(crate) fn is_json_each(name: &Ident) -> bool {
    name.value.eq_ignore_ascii_case(JSON_EACH)
}

/// Whether the PostgreSQL `expression` tests a document for keys.
pub(crate) fn tests_keys(expression: &Expr) -> bool {
    walk_expressions(expression, |node| {
        match node {
            Expr::BinaryOp {
                op:
                    BinaryOperator::Question
                    | BinaryOperator::QuestionPipe
                    | BinaryOperator::QuestionAnd,
                ..
            } => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// Takes the checks testing keys out of `create_table`, answering the
/// definition the table is created from and those checks.
///
/// A table absent from the catalog keeps its checks for the table translation,
/// as does a check that does not translate.
///
/// # Errors
///
/// Refuses a check the schema holds no name for.
pub(crate) fn split_key_checks<'t, DB: DatabaseLike>(
    create_table: &'t CreateTable,
    (stored, checks): (Option<&DB::Table>, &mut [Option<&DB::CheckConstraint>]),
    checked: &CheckedTable<'_, '_, DB>,
    emit: WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
    let kept = Ok((Cow::Borrowed(create_table), Vec::new()));
    let Some(stored) = stored else { return kept };
    let moves = |expression: &Expr| {
        tests_keys(expression) && checked.condition(expression, &mut |_| {}).is_ok()
    };
    let taken = check_slots(create_table, |check| moves(&check.expr));
    if taken.is_empty() {
        return kept;
    }
    let relation = stored.stored_table_name();
    let mut constraints = Vec::new();
    for held in checks {
        let Some(check) = *held else { continue };
        let expression = check.expression(checked.written);
        if !check.is_enforced() || !moves(expression) {
            continue;
        }
        let condition = checked.condition(expression, emit)?;
        constraints.push(judged_as_written(check, condition, (&relation, checked), emit)?);
        *held = None;
    }
    Ok((Cow::Owned(without(create_table, taken)), constraints))
}
