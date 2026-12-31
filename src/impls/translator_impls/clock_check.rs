//! A `CHECK` that reads the clock, enforced by triggers.
//!
//! SQLite refuses a date function reading `'now'` inside a `CHECK`, and
//! refuses it when a row is written rather than when the table is created, so
//! a table carrying one stores no row at all. PostgreSQL evaluates a `CHECK`
//! when it writes the row, which is when a `BEFORE INSERT` or `BEFORE UPDATE`
//! trigger runs, and a trigger may read the clock. Each such check therefore
//! leaves the table for [`check_triggers`](super::check_triggers), enforced on
//! every insert and update, and aborts with PostgreSQL's message when the
//! condition is false. A condition that is NULL passes, as it does in a
//! `CHECK`. PostgreSQL judged a row the server wrote against the server's
//! clock when it wrote it, so the replica applying that row later does not
//! judge it again against its own.
//!
//! A check added after its table is refused. PostgreSQL checks every row the
//! table already holds when the check arrives, and a trigger judges only the
//! rows written after it.

use alloc::borrow::Cow;
use core::ops::ControlFlow;

use sql_traits::{
    traits::{CheckConstraintLike, TableLike},
    utils::walk::{walk_expressions, walk_expressions_mut},
};
use sqlparser::ast::{
    CreateTable, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        function_helpers::{is_function_named, single_quoted_literal},
        translator_impls::{
            check_triggers::{
                CheckedTable, Enforced, Judged, TriggerConstraint, check_slots, without,
            },
            column_option::warn_no_inherit_dropped,
            key_test::is_json_each,
            statement::negate,
        },
    },
    warnings::{TranslationWarning, WarningSink},
};

/// SQLite's date functions, each of which reads the clock when a time value
/// it is given is `'now'`.
const DATE_FUNCTIONS: [&str; 7] =
    ["date", "datetime", "julianday", "strftime", "time", "timediff", "unixepoch"];

/// Takes the checks that read the clock out of `create_table`, answering the
/// definition the table is created from and those checks.
///
/// A table absent from the catalog keeps its checks for the table translation.
///
/// # Errors
///
/// Propagates a failed schema lookup.
pub(crate) fn split_clock_checks<'t, DB: sql_traits::traits::DatabaseLike>(
    create_table: &'t CreateTable,
    (stored, checks): (Option<&DB::Table>, &mut [Option<&DB::CheckConstraint>]),
    checked: &CheckedTable<'_, '_, DB>,
    emit: WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
    let Some(stored) = stored else {
        return Ok((Cow::Borrowed(create_table), Vec::new()));
    };
    // A check whose translation fails stays for the table translation.
    let taken = check_slots(create_table, |check| {
        clock_expression(&check.expr, checked, &mut |_| {}).is_some()
    });
    if taken.is_empty() {
        return Ok((Cow::Borrowed(create_table), Vec::new()));
    }

    let relation = stored.stored_table_name();
    let mut constraints = Vec::new();
    for held in checks {
        let Some(check) = *held else { continue };
        if !check.is_enforced() {
            continue;
        }
        let expression = check.expression(checked.written);
        let Some(condition) = clock_expression(expression, checked, emit) else {
            continue;
        };
        constraints.push(judged_as_written(check, condition, (&relation, checked), emit)?);
        *held = None;
    }
    Ok((Cow::Owned(without(create_table, taken)), constraints))
}

/// The constraint judging `check` of `relation`, which reads as `condition`,
/// on each row a statement writes.
///
/// # Errors
///
/// Refuses a check the schema holds no name for.
pub(super) fn judged_as_written<DB: sql_traits::traits::DatabaseLike>(
    check: &DB::CheckConstraint,
    condition: Expr,
    (relation, checked): (&str, &CheckedTable<'_, '_, DB>),
    emit: WarningSink<'_>,
) -> Result<TriggerConstraint, Error> {
    let name = constraint_name(check, checked.written)?;
    warn_no_inherit_dropped("CHECK ... NO INHERIT", "CHECK", check.no_inherit(), emit);
    Ok(TriggerConstraint {
        message: crate::write_guard::check_violation(relation, &name),
        name,
        broken: negate(condition),
        reads: checked.reads(check.expression(checked.written)),
        insert: Enforced::Always,
        update: Enforced::Always,
        judged: Judged::Written,
        is_check: true,
    })
}

/// Translates a stored condition when it reads the clock.
fn clock_expression<DB: sql_traits::traits::DatabaseLike>(
    expression: &Expr,
    checked: &CheckedTable<'_, '_, DB>,
    emit: WarningSink<'_>,
) -> Option<Expr> {
    let mut warnings: Vec<TranslationWarning> = Vec::new();
    let condition = checked
        .condition(expression, &mut |warning| warnings.push(warning))
        .ok()
        .filter(reads_clock)?;
    for warning in warnings {
        emit(warning);
    }
    Some(condition)
}

/// The catalog name of a check enforced by triggers.
pub(super) fn constraint_name<DB: sql_traits::traits::DatabaseLike>(
    check: &DB::CheckConstraint,
    schema: &DB,
) -> Result<String, Error> {
    check.constraint_name(schema)?.map(Cow::into_owned).ok_or_else(|| {
        Error::forward_refusal(format!(
            "CHECK ({}) has no catalog name for its enforcing triggers.",
            check.expression(schema)
        ))
    })
}

/// Refuses a translated check condition that reads the clock, which only a
/// check declared with its table can be enforced for.
///
/// # Errors
///
/// Refuses `condition` when it reads the clock.
pub(crate) fn refuse_clock_check(source: &Expr, condition: &Expr) -> Result<(), Error> {
    if !reads_clock(condition) {
        return Ok(());
    }
    Err(Error::forward_refusal(format!(
        "CHECK ({source}) reads the clock, which SQLite refuses in a CHECK constraint. A check \
         declared in CREATE TABLE becomes BEFORE INSERT and BEFORE UPDATE triggers created with \
         the table, but one added to an existing table or translated on its own cannot, since \
         PostgreSQL also checks every row the table already holds, and a trigger judges only \
         the rows written after it. Declare the check in the table's CREATE TABLE and translate \
         the statement as a whole."
    )))
}

/// Whether the translated `expr` reads SQLite's clock.
pub(super) fn reads_clock(expr: &Expr) -> bool {
    walk_expressions(expr, |node| {
        match node {
            Expr::Function(function) if is_clock_call(function) => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// Whether `function` is a date function given `'now'`, which SQLite matches
/// without case.
fn is_clock_call(function: &Function) -> bool {
    if !DATE_FUNCTIONS.iter().any(|name| is_function_named(function, name)) {
        return false;
    }
    let FunctionArguments::List(list) = &function.args else { return false };
    list.args.iter().any(|argument| {
        matches!(
            argument,
            FunctionArg::Unnamed(FunctionArgExpr::Expr(value))
                if single_quoted_literal(value).is_some_and(|text| text.eq_ignore_ascii_case("now"))
        )
    })
}

/// Rewrites every reference to one of `columns` in `condition` to read the
/// written row, `NEW.<column>`.
///
/// A check reads only its own table, since PostgreSQL refuses a subquery
/// there, so a reference is a column of the table whether it is bare or
/// qualified by the table, except for the elements of a document its
/// translation walks. SQLite resolves a column name without ASCII case.
pub(crate) fn read_through_new(condition: &mut Expr, columns: &[&Ident]) {
    let column = |ident: &Ident| {
        columns.iter().any(|column| column.value.eq_ignore_ascii_case(&ident.value))
    };
    let _: ControlFlow<()> = walk_expressions_mut(condition, |node| {
        let read = match node {
            Expr::Identifier(ident) if column(ident) => {
                Some(core::mem::replace(ident, Ident::new("")))
            }
            Expr::CompoundIdentifier(parts)
                if parts.last().is_some_and(column) && !parts.first().is_some_and(is_json_each) =>
            {
                parts.pop()
            }
            _ => None,
        };
        if let Some(ident) = read {
            *node = Expr::CompoundIdentifier(vec![Ident::new("NEW"), ident]);
        }
        ControlFlow::Continue(())
    });
}
