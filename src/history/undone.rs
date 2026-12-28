//! The schema an undone block is translated with, the one the batch ends with
//! plus what the block declared.

use alloc::{borrow::Cow, collections::BTreeMap};
use core::cmp::Ordering;

use sqlparser::ast::{GrantObjects, ObjectName, Statement};

use super::transactions::Outline;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        object_name::last_ident,
        translator_impls::{
            trigger_follower::{alters_row_security, alters_row_security_alone},
            trigger_slots::folded_ident,
        },
    },
    pg2sqlite::SourceStatement,
};

/// One step of building the schema of an undone block.
pub(crate) enum Step<'s> {
    /// Applies a statement, skipped when the catalog refuses it.
    Run(Replayed<'s>),
    /// Keeps the search path in a slot.
    KeepPath(usize),
    /// Goes back to the search path a slot keeps.
    RestorePath(usize),
}

/// A statement of the batch, without the parts the replica never sees.
pub(crate) enum Replayed<'s> {
    Written(SourceStatement<'s>),
    Reduced(Box<Statement>),
}

impl Replayed<'_> {
    pub(crate) fn statement(&self) -> &Statement {
        match self {
            Self::Written(written) => written.statement(),
            Self::Reduced(statement) => statement,
        }
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Written(written) => Cow::Borrowed(written.text()),
            Self::Reduced(statement) => Cow::Owned(statement.to_string()),
        }
    }
}

/// The rollbacks whose undone statements need what an undone statement
/// declares, by the outermost rollback undoing them.
pub(crate) fn declaring_rollbacks(
    statements: &[SourceStatement<'_>],
    outline: &Outline,
) -> BTreeMap<usize, Vec<usize>> {
    let declares = |rollback: usize| {
        outline.undone().any(|(undone, by)| {
            by == rollback && declares_relations(statements[undone].statement())
        })
    };
    let mut declaring = BTreeMap::<usize, Vec<usize>>::new();
    for rollback in (0..statements.len()).filter(|index| outline.rolls_back(*index)) {
        let outermost = outline.enclosing(rollback).last().unwrap_or(rollback);
        if outline.enclosing(rollback).any(declares) {
            declaring.entry(outermost).or_default().push(rollback);
        }
    }
    declaring
}

/// The steps building, right after the outermost rollback around `rollback`,
/// the schema of the statements `rollback` undoes.
pub(crate) fn steps<'s>(
    statements: &[SourceStatement<'s>],
    outline: &Outline,
    rollback: usize,
) -> Vec<Step<'s>> {
    let enclosing: Vec<usize> = outline.enclosing(rollback).collect();
    let committed = enclosing.len();
    let outermost = enclosing.last().copied().unwrap_or(rollback);
    let mut steps = Vec::new();
    let mut depth = committed;
    for (index, written) in statements.iter().enumerate() {
        if outline.controls(index) || only_touches_rows(written.statement()) {
            continue;
        }
        let at = match outline.undone_by(index) {
            Some(by) => {
                let Some(at) = enclosing.iter().position(|enclosing| *enclosing == by) else {
                    continue;
                };
                at
            }
            None if index > outermost => committed,
            None => continue,
        };
        match at.cmp(&depth) {
            Ordering::Less => steps.extend((at + 1..=depth).map(Step::KeepPath)),
            Ordering::Equal => {}
            Ordering::Greater => {
                if depth == 0 {
                    steps.push(Step::KeepPath(0));
                }
                steps.push(Step::RestorePath(at));
            }
        }
        depth = at;
        if at == committed {
            steps.push(Step::Run(Replayed::Written(*written)));
            continue;
        }
        let own_tables: Vec<&ObjectName> = outline
            .undone()
            .filter(|(_, by)| *by == enclosing[at])
            .filter_map(|(undone, _)| {
                match statements[undone].statement() {
                    Statement::CreateTable(create) => Some(&create.name),
                    _ => None,
                }
            })
            .collect();
        let creates = |name: &ObjectName| own_tables.iter().any(|own| same_table(own, name));
        match reduced(written.statement(), creates) {
            Some(Cow::Borrowed(_)) => steps.push(Step::Run(Replayed::Written(*written))),
            Some(Cow::Owned(statement)) => {
                steps.push(Step::Run(Replayed::Reduced(Box::new(statement))));
            }
            None => {}
        }
    }
    if depth > 0 {
        steps.push(Step::RestorePath(0));
    }
    steps
}

/// `statement`, which a rollback undoes, without what it changes of the form
/// of tables its block does not create, `creates` telling those it does. The
/// replica never gives those tables that form.
fn reduced(
    statement: &Statement,
    creates: impl Fn(&ObjectName) -> bool,
) -> Option<Cow<'_, Statement>> {
    let kept = match statement {
        Statement::CreatePolicy(policy) => creates(&policy.table_name),
        Statement::AlterPolicy(policy) => creates(&policy.table_name),
        Statement::DropPolicy(policy) => creates(&policy.table_name),
        Statement::GrantRole(_) | Statement::RevokeRole(_) | Statement::AlterRole { .. } => false,
        Statement::Grant(_) | Statement::Revoke(_) => {
            let mut statement = Cow::Borrowed(statement);
            let objects = match &*statement {
                Statement::Grant(grant) => &grant.objects,
                Statement::Revoke(revoke) => &revoke.objects,
                _ => &None,
            };
            match objects {
                Some(GrantObjects::AllTablesInSchema { .. }) => return None,
                Some(GrantObjects::Tables(tables)) if !tables.iter().all(&creates) => {
                    if !tables.iter().any(&creates) {
                        return None;
                    }
                    if let Statement::Grant(sqlparser::ast::Grant { objects, .. })
                    | Statement::Revoke(sqlparser::ast::Revoke { objects, .. }) =
                        statement.to_mut()
                        && let Some(GrantObjects::Tables(tables)) = objects
                    {
                        tables.retain(&creates);
                    }
                }
                _ => {}
            }
            return Some(statement);
        }
        Statement::AlterTable(alter) if !creates(&alter.name) => {
            if alters_row_security_alone(alter) {
                return None;
            }
            let mut statement = Cow::Borrowed(statement);
            if alter.operations.iter().any(alters_row_security)
                && let Statement::AlterTable(alter) = statement.to_mut()
            {
                alter.operations.retain(|operation| !alters_row_security(operation));
            }
            return Some(statement);
        }
        _ => true,
    };
    kept.then_some(Cow::Borrowed(statement))
}

/// Whether two names, either of which may leave out its schema, can name one
/// table.
fn same_table(left: &ObjectName, right: &ObjectName) -> bool {
    let part = |name: &ObjectName, from_last: usize| {
        name.0.iter().rev().nth(from_last).and_then(|part| part.as_ident()).map(folded_ident)
    };
    last_ident(left).map(folded_ident) == last_ident(right).map(folded_ident)
        && part(left, 1).zip(part(right, 1)).is_none_or(|(left, right)| left == right)
}

/// Whether `statement` declares a relation, a column or a function later
/// statements can name.
fn declares_relations(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(_) | Statement::CreateView(_) | Statement::CreateFunction(_) => true,
        Statement::AlterTable(alter) => !alters_row_security_alone(alter),
        _ => false,
    }
}

/// Whether `statement` reads or writes rows and declares nothing.
fn only_touches_rows(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
            | Statement::Copy { .. }
            | Statement::Truncate(_)
    )
}
