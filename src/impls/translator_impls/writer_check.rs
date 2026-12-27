//! A `CHECK` that a role other than the acting ones evaluates differently,
//! enforced by triggers.
//!
//! PostgreSQL evaluates a `CHECK` as the role writing the row, which is the
//! owner of the `SECURITY DEFINER` body or of the foreign key action writing
//! it. A `CHECK` SQLite holds in the table cannot read which body is running,
//! and a trigger can, so each such check leaves the table for
//! [`check_triggers`](super::check_triggers).

use alloc::borrow::Cow;

use sql_traits::traits::{CheckConstraintLike, TableLike};
use sqlparser::ast::{ColumnDef, ColumnOption, CreateTable};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::translator_impls::{
        check_triggers::{CheckedTable, TriggerConstraint, check_slots, without},
        clock_check::judged_as_written,
        withheld::binding_readers,
    },
    warnings::WarningSink,
};

/// Refuses a check of `column`, added to an existing table, that the roles
/// writing the table evaluate differently.
///
/// # Errors
///
/// Names the check, and propagates a failed schema lookup.
pub(crate) fn refuse_added_checks<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    checked: &CheckedTable<'_, '_, DB>,
) -> Result<(), Error> {
    for option in &column.options {
        if let ColumnOption::Check(check) = &option.option
            && check.enforced != Some(false)
            && checked.has_other_writers()?
            && checked.differs_by_writer(&check.expr)
        {
            return Err(Error::forward_refusal(format!(
                "CHECK ({}) on the added column {} reads the role, and a SECURITY DEFINER body or \
                 a foreign key action writes {} as its owner. PostgreSQL evaluates the check as \
                 the role writing, which SQLite can only do in triggers created with the table. \
                 Declare the check in the table's CREATE TABLE.",
                check.expr, column.name, checked.name
            )));
        }
    }
    Ok(())
}

/// Takes the checks the roles writing the table evaluate differently out of
/// `create_table`, answering the definition the table is created from and
/// those checks.
///
/// # Errors
///
/// Propagates a failed schema lookup, and refuses a check the schema holds no
/// name for.
pub(crate) fn split_writer_checks<'t, DB: sql_traits::traits::DatabaseLike>(
    create_table: &'t CreateTable,
    (stored, checks): (Option<&DB::Table>, &mut [Option<&DB::CheckConstraint>]),
    checked: &CheckedTable<'_, '_, DB>,
    emit: WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
    let kept = Ok((Cow::Borrowed(create_table), Vec::new()));
    let Some(stored) = stored else { return kept };
    if checks.iter().all(Option::is_none) || !checked.has_other_writers()? {
        return kept;
    }
    let taken = check_slots(create_table, |check| checked.differs_by_writer(&check.expr));
    if taken.is_empty() {
        return kept;
    }
    let relation = stored.stored_table_name();
    let mut constraints = Vec::with_capacity(taken.len());
    for held in checks {
        let Some(check) = *held else { continue };
        let expression = check.expression(checked.written);
        if !check.is_enforced() || !checked.differs_by_writer(expression) {
            continue;
        }
        let condition =
            binding_readers(expression, checked.condition(expression, emit)?, checked.options);
        constraints.push(judged_as_written(check, condition, (&relation, checked), emit)?);
        *held = None;
    }
    Ok((Cow::Owned(without(create_table, taken)), constraints))
}
