//! Leaves out of the script each trigger it drops before a statement could
//! fire it.
//!
//! A trigger is emitted again, after a drop, at every statement changing its
//! translation. Between two statements writing rows nothing fires it, so only
//! the last version there is ever seen.

use alloc::collections::{BTreeMap, BTreeSet};

use sqlparser::ast::{ObjectType, Statement};

use super::held_views::key;
use crate::history::placement::is_transaction_control;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Removes from `translated`, the statements each of `sources` emits, every
/// `CREATE TRIGGER` a later `DROP TRIGGER` takes back before a statement that
/// may fire the trigger, with that drop.
///
/// A transaction boundary keeps the triggers created before it, since undoing
/// the transaction undoes the drop.
pub(crate) fn leave_out(sources: &[Statement], translated: &mut [Vec<Statement>]) {
    let mut unfired = BTreeMap::new();
    let mut left_out = BTreeSet::new();
    for (unit, (source, statements)) in sources.iter().zip(&*translated).enumerate() {
        if is_transaction_control(source) {
            unfired.clear();
        }
        for (position, statement) in statements.iter().enumerate() {
            match statement {
                Statement::CreateTrigger(create) => {
                    unfired.insert(key(&create.name), (unit, position));
                }
                Statement::DropTrigger(drop) => {
                    if let Some(created) = unfired.remove(&key(&drop.trigger_name)) {
                        left_out.extend([created, (unit, position)]);
                    }
                }
                statement if fires_nothing(statement) => {}
                _ => unfired.clear(),
            }
        }
    }
    for (unit, statements) in translated.iter_mut().enumerate() {
        if left_out.range((unit, 0)..(unit + 1, 0)).next().is_none() {
            continue;
        }
        let mut position = 0;
        statements.retain(|_| {
            position += 1;
            !left_out.contains(&(unit, position - 1))
        });
    }
}

/// Whether `statement` changes the schema alone, writing no row a trigger
/// could fire on. Dropping a table deletes its rows, which runs the actions
/// of the foreign keys into it.
fn fires_nothing(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(create) => create.query.is_none(),
        Statement::CreateView(_)
        | Statement::CreateIndex(_)
        | Statement::CreateVirtualTable { .. }
        | Statement::AlterTable(_)
        | Statement::Drop { object_type: ObjectType::View | ObjectType::Index, .. } => true,
        _ => false,
    }
}
