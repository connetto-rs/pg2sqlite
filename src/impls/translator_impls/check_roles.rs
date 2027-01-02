//! The acting roles a table's checks judge.
//!
//! A role that may neither `INSERT` into a table nor `UPDATE` it has the rows
//! the server delivers as its only writes of its own, which the server judged
//! already. A `SECURITY DEFINER` body or a foreign key action it fires writes
//! as the owner, whom [`check_triggers`](super::check_triggers) judge.

use core::ops::ControlFlow;

use sql_traits::utils::walk::walk_expressions;
use sqlparser::ast::{CaseWhen, Expr, Value, helpers::attached_token::AttachedToken};
use sqlstate::pg;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::last_ident,
        privileges::RoleTable,
        role_arms::{in_force_among, raising_denials},
        role_set::{RoleSet, no_acting_role, role_case, role_choice},
        session_variable::served_roles,
        translator_impls::{
            create_trigger::TranslateAs, expr::raised_error, rls::delivery_condition_expr,
        },
    },
    options::TranslationContext,
    warnings::{TranslationWarning, WarningSink},
};

/// Where a check is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// In the table, which judges every row written to it.
    InTable,
    /// In a trigger, which leaves out the rows the server delivers.
    InTrigger,
}

/// The acting roles that may write rows of one table.
pub(crate) struct CheckRoles {
    writing: RoleSet,
}

impl CheckRoles {
    /// The roles that may `INSERT` into some column of `table` or `UPDATE`
    /// one. `None` where no runtime role function tells the roles apart.
    ///
    /// # Errors
    ///
    /// Refuses an acting role the deployment or the schema does not declare,
    /// and propagates a lookup failure.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        if options.get_runtime_role_function().is_none()
            || served_roles(schema, options)?.is_empty()
        {
            return Ok(None);
        }
        let grants = RoleTable::acting(table, schema, options)?;
        let inserting = grants.insert_refused().complement();
        Ok(Some(Self { writing: inserting.union(&grants.update_refused().complement()) }))
    }

    /// Whether the role at `position` may write a row, or no acting role may.
    pub(crate) fn judges(&self, position: usize) -> bool {
        self.writing.is_none() || self.writing.holds(position)
    }

    /// Whether no acting role may write a row.
    pub(crate) fn is_read_only(&self) -> bool {
        self.writing.is_none()
    }

    /// The check `translate` answers, judging the writes of the roles that
    /// may make one and holding for the others. A role denied what the check
    /// takes fails its own writes alone. `None` where every role that could
    /// judge a row is denied and none may write one.
    ///
    /// # Errors
    ///
    /// Fails as `translate` does for a role judging the check.
    pub(crate) fn judged<DB: sql_traits::traits::DatabaseLike>(
        &self,
        translate: &TranslateAs<'_, DB>,
        held: Held,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Option<Expr>, Error> {
        if options.is_settled() {
            return translate(options, emit).map(Some);
        }
        let judged_by = |roles: &RoleSet, emit: WarningSink<'_>| {
            let in_force = in_force_among(roles, options);
            let judging = in_force.firing_for(roles, false);
            match held {
                Held::InTable => translate(&judging, emit),
                Held::InTrigger => raising_denials(translate, &judging, emit),
            }
        };
        let asked =
            if self.writing.is_none() { self.writing.every() } else { self.writing.clone() };
        let mut warnings: Vec<TranslationWarning> = Vec::new();
        let judged = judged_by(&asked, &mut |warning| warnings.push(warning));
        let condition = match judged {
            Ok(condition) if !asks_role(&condition, options) => condition,
            judged => {
                match self.told_apart(translate, held, options, judged, &judged_by)? {
                    Some(condition) => condition,
                    None => return Ok(None),
                }
            }
        };
        for warning in warnings {
            emit(warning);
        }
        Ok(Some(condition))
    }

    /// [`Self::judged`] for a check whose answer `judged` depends on the role.
    fn told_apart<DB: sql_traits::traits::DatabaseLike>(
        &self,
        translate: &TranslateAs<'_, DB>,
        held: Held,
        options: &TranslationContext<'_, DB>,
        judged: Result<Expr, Error>,
        judged_by: &dyn Fn(&RoleSet, WarningSink<'_>) -> Result<Expr, Error>,
    ) -> Result<Option<Expr>, Error> {
        let mut answered = self.writing.none_of();
        let mut denied: Vec<(RoleSet, String)> = Vec::new();
        let mut refused = false;
        let roles = options.get_deployment().into_iter().flat_map(|served| served.acting_roles());
        for (position, role) in roles.enumerate().filter(|(position, _)| self.judges(*position)) {
            match translate(&options.settled_for(Some(role)), &mut |_| {}) {
                Ok(_) => answered.insert(position),
                Err(error) => {
                    let Some(message) = error.denial() else {
                        refused = true;
                        continue;
                    };
                    let at = denied.iter().position(|(_, listed)| listed == message);
                    let at = at.unwrap_or_else(|| {
                        denied.push((self.writing.none_of(), message.to_owned()));
                        denied.len() - 1
                    });
                    denied[at].0.insert(position);
                }
            }
        }
        let readers = self.writing.complement();
        let condition = if self.writing.is_none() {
            if answered.is_none() {
                return if denied.is_empty() { judged.map(Some) } else { Ok(None) };
            }
            judged_by(&answered, &mut |_| {})?
        } else {
            let delivery = delivery_condition_expr(None, options);
            let unanswered = answered.is_none() && !readers.is_none();
            if refused
                || held == Held::InTrigger
                || denied.is_empty()
                || (delivery.is_none() && !unanswered)
            {
                judged?
            } else {
                let otherwise = if answered.is_none() {
                    no_acting_role(options.get_runtime_role_function().unwrap_or_default())
                } else {
                    judged_by(&answered, &mut |_| {})?
                };
                denied.iter().fold(otherwise, |otherwise, (roles, message)| {
                    let raise = raised_error(pg::INSUFFICIENT_PRIVILEGE, message);
                    role_choice(roles, &undelivered(delivery.clone(), raise), otherwise, options)
                })
            }
        };
        Ok(Some(if asks_role(&condition, options) {
            role_case(&readers, true, condition, options)
        } else {
            condition
        }))
    }
}

/// `raise` where `delivery`, the test for a row the server does not deliver,
/// holds, and true otherwise.
fn undelivered(delivery: Option<Expr>, raise: Expr) -> Expr {
    let Some(condition) = delivery else { return raise };
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![CaseWhen { condition, result: raise }],
        else_result: Some(Box::new(Expr::Value(Value::Boolean(true).into()))),
    }
}

/// Whether the translated `condition` asks the connection for its role.
fn asks_role<DB: sql_traits::traits::DatabaseLike>(
    condition: &Expr,
    options: &TranslationContext<'_, DB>,
) -> bool {
    let Some(asked) = options.get_runtime_role_function() else { return false };
    walk_expressions(condition, |node| {
        match node {
            Expr::Function(call)
                if last_ident(&call.name).is_some_and(|name| name.value == asked) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// The check `translate` answers for the table `options` translate, as
/// [`CheckRoles::judged`] holds it in the table.
///
/// # Errors
///
/// Fails as [`CheckRoles::judged`] does.
pub(crate) fn in_table<DB: sql_traits::traits::DatabaseLike>(
    translate: &TranslateAs<'_, DB>,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Expr>, Error> {
    match options.check_roles() {
        Some(roles) => roles.judged(translate, Held::InTable, options, emit),
        None => translate(options, emit).map(Some),
    }
}
