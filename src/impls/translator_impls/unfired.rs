//! The triggers no acting role can ever fire, which the replica leaves off.
//!
//! A trigger fires on the replica for a write the acting role makes. That is
//! a write it holds the privilege for on the trigger's table, or one a
//! function it may execute, a trigger it fires, a foreign key action or a
//! write through a view makes for it. No such write reaches a trigger the
//! role never fires, so the replica leaves it off with what its function
//! writes. A write of the translated batch is one the role makes, so
//! PostgreSQL refuses one firing such a trigger. The trigger's `WHEN` is not
//! read.

use alloc::{collections::BTreeSet, rc::Rc};
use core::ops::ControlFlow;

use sql_traits::{
    traits::{DatabaseLike, ForeignKeyLike, FunctionLike, TableLike, ViewLike},
    utils::walk::walk_relations,
};
use sqlparser::ast::{CreateTrigger, TriggerEvent, TriggerPeriod};

use super::{
    definer::returns_trigger,
    off_replica::any_write_referential_action,
    trigger_slots::{TableKey, folded, table_key},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address, derived_writes::function_writes, privileges::RoleTable,
        session_variable, trigger_function::trigger_function,
    },
    options::{TableTrigger, TranslationContext},
};

type Role<DB> = <DB as DatabaseLike>::Role;

/// The triggers of one schema the acting role never fires, by their table
/// and their folded name.
#[derive(Default)]
pub(crate) struct Unfired(BTreeSet<(TableKey, String)>);

impl Unfired {
    /// Whether the trigger `name`, folded, on `table` is one of them.
    pub(crate) fn holds(&self, table: &TableKey, name: &str) -> bool {
        self.0.iter().any(|(on, unfired)| on == table && unfired == name)
    }

    /// Those of `self` that `other` does not hold, and those of `other` that
    /// `self` does not hold.
    pub(crate) fn flipped<'u>(
        &'u self,
        other: &'u Self,
    ) -> impl Iterator<Item = &'u (TableKey, String)> {
        self.0.symmetric_difference(&other.0)
    }
}

/// The triggers of `schema` no acting role the translation serves ever fires,
/// none when no acting role is named, kept in the batch cache.
///
/// # Errors
///
/// Refuses an acting role the deployment or the schema does not declare, and
/// propagates a lookup failure.
pub(crate) fn unfired<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Rc<Unfired>, Error> {
    let roles = session_variable::checked_roles(schema, options)?;
    let Some((first, others)) = roles.split_first() else { return Ok(Rc::default()) };
    let at = address(schema);
    if let Some(kept) = options.batch_cache().borrow().unfired_triggers.get(&at) {
        return Ok(Rc::clone(kept));
    }
    let mut unfired = read(schema, first, options)?;
    for role in others {
        let Unfired(also) = read(schema, role, options)?;
        unfired.0.retain(|trigger| also.contains(trigger));
    }
    let unfired = Rc::new(unfired);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(at) {
        cache.unfired_triggers.insert(at, Rc::clone(&unfired));
    }
    Ok(unfired)
}

/// Whether the acting role never fires `trigger` of `schema`.
///
/// # Errors
///
/// Fails as [`unfired`] does.
pub(crate) fn is_unfired<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    Ok(unfired(schema, options)?.holds(&table_key(&trigger.table_name), &folded(&trigger.name)))
}

/// The triggers `role` never fires in `schema`, of those
/// [`every_trigger`](TranslationContext::every_trigger) holds, since a
/// translation schema holds none the batch creates. None when a body whose
/// writes cannot be read runs, since it may write any table. The writes of a
/// body are read as [`function_writes`] reads them for a write left off the
/// replica.
fn read<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    role: &Role<DB>,
    options: &TranslationContext<'_, DB>,
) -> Result<Unfired, Error> {
    // The relations, folded, a write the role makes reaches, so that every
    // trigger on one fires.
    let mut reached = BTreeSet::new();
    for function in schema.functions() {
        if returns_trigger(function, schema) || !function.can_execute(role, schema)? {
            continue;
        }
        let Ok(Some(written)) = function_writes(function, schema, options) else {
            return Ok(Unfired::default());
        };
        reached.extend(written);
    }
    for view in schema.views() {
        let held = view.privileges(role, schema)?;
        if held.insert.on_any_column() || held.update.on_any_column() || held.delete {
            reached.insert(view.stored_view_name().into_owned());
        }
    }
    // Each table, folded, a foreign key action of which writes rows of the
    // table holding the key, with that table.
    let mut actions = Vec::new();
    for referencing in schema.tables() {
        for key in referencing.foreign_keys(schema)? {
            if any_write_referential_action(key, schema).is_some() {
                actions.push((
                    folded(&crate::impls::object_name::stored_table_name(
                        key.referenced_table(schema)?,
                    )),
                    folded(&crate::impls::object_name::stored_table_name(referencing)),
                ));
            }
        }
    }
    for table in schema.tables() {
        let held = RoleTable::in_batch(table, Some(role), schema, options)?;
        if held.deletes() || held.updates_any() {
            let name = folded(&crate::impls::object_name::stored_table_name(table));
            reached.extend(
                actions
                    .iter()
                    .filter(|(parent, _)| *parent == name)
                    .map(|(_, child)| child.clone()),
            );
        }
    }
    let triggers = options.every_trigger();
    let mut fired = vec![false; triggers.len()];
    loop {
        let mut changed = false;
        for view in schema.views() {
            if !reached.contains(view.stored_view_name().as_ref()) {
                continue;
            }
            let _: ControlFlow<()> = walk_relations(view.definition(), |name| {
                changed |= reached.insert(folded(name));
                ControlFlow::Continue(())
            });
        }
        for (parent, child) in &actions {
            if reached.contains(parent) {
                changed |= reached.insert(child.clone());
            }
        }
        for (trigger, fired) in triggers.iter().zip(&mut fired) {
            if *fired || !fires(trigger, &reached, role, schema, options)? {
                continue;
            }
            *fired = true;
            changed = true;
            let Some(function) = &trigger.function else { continue };
            let Some(function) = trigger_function(schema, function)? else { continue };
            let Ok(Some(written)) = function_writes(function, schema, options) else {
                return Ok(Unfired::default());
            };
            reached.extend(written);
        }
        if !changed {
            break;
        }
    }
    // A trigger the batch creates again fires when one of its versions does.
    let key = |trigger: &TableTrigger| (trigger.table.clone(), trigger.folded_name.clone());
    let fired: BTreeSet<_> = triggers
        .iter()
        .zip(&fired)
        .filter(|(_, fired)| **fired)
        .map(|(trigger, _)| key(trigger))
        .collect();
    Ok(Unfired(triggers.iter().map(key).filter(|key| !fired.contains(key)).collect()))
}

/// Whether a write `role` makes fires `trigger`, its table being reached or
/// the role holding the privilege for one of its events there. An
/// `INSTEAD OF` trigger, on a view, fires.
fn fires<DB: sql_traits::traits::DatabaseLike>(
    trigger: &TableTrigger,
    reached: &BTreeSet<String>,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if matches!(trigger.period, Some(TriggerPeriod::InsteadOf))
        || reached.contains(&trigger.table.name)
    {
        return Ok(true);
    }
    let Some(table) = schema.tables().find(|table| TableKey::from(*table) == trigger.table) else {
        return Ok(true);
    };
    let held = RoleTable::in_batch(table, Some(role), schema, options)?;
    Ok(trigger.events.iter().any(|event| {
        match event {
            TriggerEvent::Insert => held.inserts_any(),
            TriggerEvent::Update(columns) if columns.is_empty() => held.updates_any(),
            TriggerEvent::Update(columns) => {
                columns.iter().any(|column| held.updates(&column.value))
            }
            TriggerEvent::Delete => held.deletes(),
            TriggerEvent::Truncate => held.truncates(),
        }
    }))
}
