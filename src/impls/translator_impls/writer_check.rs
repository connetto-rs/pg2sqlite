//! A `CHECK` that a role other than the acting ones evaluates differently,
//! enforced by triggers.
//!
//! PostgreSQL evaluates a `CHECK` as the role writing the row, which is the
//! owner of the `SECURITY DEFINER` body or of the foreign key action writing
//! it. A `CHECK` SQLite holds in the table cannot read which body is running,
//! and a trigger can, so each such check leaves the table for
//! [`check_triggers`](super::check_triggers).

use alloc::borrow::Cow;

use sql_traits::traits::{CheckConstraintLike, RoleLike, TableLike};
use sqlparser::ast::{ColumnDef, ColumnOption, CreateTable, Expr};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        session_variable::served_roles,
        translator_impls::{
            check_roles::CheckRoles,
            check_triggers::{CheckedTable, TriggerConstraint, check_slots, without},
            clock_check::judged_as_written,
            definer::ActionOwner,
            domain_column::{refuse_writer_checks, stored_domain_checks},
            withheld::binding_readers,
        },
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// Whether `owner`, as whom a foreign key action writes `table`, evaluates a
/// check of `table` otherwise than an acting role does. A check that does not
/// translate stays for the table translation.
///
/// # Errors
///
/// Propagates a failed schema lookup.
pub(crate) fn owner_differs<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    owner: ActionOwner<'_, DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let scope = crate::options::table_column_scope(Some(table), schema);
    // The statement whose translation asks lends the check no name or role.
    let outside = options.helper_body();
    let scoped = scope.as_ref().map(|scope| outside.with_scope(scope));
    let options = scoped.as_ref().unwrap_or(&*outside);
    let evaluated = |expression: &Expr, role: ActionOwner<'_, DB>| {
        let read = sqlparser_expr_eval::minimal_parentheses(expression.clone())
            .translate_with_warnings(
                schema,
                &options.with_running_as(role).without_subqueries().with_catalog_expression(),
                &mut |_| {},
            );
        match read {
            Ok(read) => Some(Ok(read)),
            Err(error) => error.denial().map(|denied| Err(denied.to_string())),
        }
    };
    let roles = served_roles(schema, options)?;
    let judging = CheckRoles::of(table, schema, options)?;
    let mut domain_checks = Vec::new();
    for column in table.columns(schema)? {
        domain_checks.extend(stored_domain_checks(column, schema)?);
    }
    let enforced = table.check_constraints(schema)?.filter(|check| check.is_enforced());
    let expressions = enforced
        .map(|check| check.expression(schema))
        .chain(domain_checks.iter().map(|check| &check.condition));
    for expression in expressions {
        let Some(as_owner) = evaluated(expression, owner) else { continue };
        let mut as_acting: Vec<_> = roles
            .iter()
            .copied()
            .enumerate()
            .filter(|(position, role)| {
                role.name() != owner.name()
                    && judging.as_ref().is_none_or(|judging| judging.judges(*position))
            })
            .filter_map(|(_, role)| evaluated(expression, ActionOwner::Declared(role)))
            .collect();
        // The roles denied a check none of them writes under judge nothing
        // while another role answers it.
        if judging.as_ref().is_some_and(CheckRoles::is_read_only)
            && as_acting.iter().any(Result::is_ok)
        {
            as_acting.retain(Result::is_ok);
        }
        if as_acting.into_iter().any(|read| read != as_owner) {
            return Ok(true);
        }
    }
    Ok(false)
}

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
    refuse_writer_checks(core::slice::from_ref(column), checked)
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
