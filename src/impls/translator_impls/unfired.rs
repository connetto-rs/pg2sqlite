//! The triggers an acting role can never fire. The replica leaves off one no
//! role fires, and translates the body of any other for the roles that fire
//! it.
//!
//! A trigger fires on the replica for a write the acting role makes. That is
//! a write it holds the privilege for on the trigger's table, or one a
//! function it may execute, a trigger it fires, a foreign key action or a
//! write through a view makes for it. No such write reaches a trigger the
//! role never fires, so the replica leaves it off with what its function
//! writes. A write of the translated batch is one the role makes, so
//! PostgreSQL refuses one firing such a trigger. The trigger's `WHEN` is not
//! read.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use core::ops::ControlFlow;

use sql_traits::{
    traits::{DatabaseLike, ForeignKeyLike, FunctionLike, TableLike, TriggerLike, ViewLike},
    utils::walk::walk_relations,
};
use sqlparser::ast::{TriggerEvent, TriggerPeriod};

use super::{
    definer::returns_trigger,
    off_replica::any_write_referential_action,
    trigger_slots::{TableKey, folded, trigger_key},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address, derived_writes::function_writes, privileges::RoleTable,
        role_set::RoleSet, session_variable, trigger_function::trigger_function,
    },
    options::{TableTrigger, TranslationContext},
};

type Role<DB> = <DB as DatabaseLike>::Role;

/// The triggers of one schema some acting role never fires, by their table
/// and their folded name, each with the roles that never do.
#[derive(Default)]
pub(crate) struct Unfired(BTreeMap<(TableKey, String), RoleSet>);

impl Unfired {
    /// The roles that never fire the trigger `name`, folded, on `table`,
    /// `None` where every role fires it.
    pub(crate) fn roles(&self, table: &TableKey, name: &str) -> Option<&RoleSet> {
        self.0
            .iter()
            .find(|((on, unfired), _)| on == table && unfired == name)
            .map(|(_, roles)| roles)
    }

    /// Whether no role fires the trigger `name`, folded, on `table`.
    pub(crate) fn holds(&self, table: &TableKey, name: &str) -> bool {
        self.roles(table, name).is_some_and(RoleSet::is_every)
    }

    /// The triggers other roles never fire in `self` than in `other`.
    pub(crate) fn flipped<'u>(
        &'u self,
        other: &'u Self,
    ) -> impl Iterator<Item = &'u (TableKey, String)> {
        self.0
            .iter()
            .filter(|(trigger, roles)| other.0.get(*trigger) != Some(*roles))
            .map(|(trigger, _)| trigger)
            .chain(other.0.keys().filter(|trigger| !self.0.contains_key(*trigger)))
    }
}

/// The triggers of `schema` an acting role the translation serves never fires,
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
    let roles = session_variable::served_roles(schema, options)?;
    if roles.is_empty() {
        return Ok(Rc::default());
    }
    let at = address(schema);
    if let Some(kept) = options.batch_cache().borrow().unfired_triggers.get(&at) {
        return Ok(Rc::clone(kept));
    }
    let mut unfired = Unfired::default();
    for (position, role) in roles.iter().enumerate() {
        for trigger in read(schema, role, options)? {
            unfired
                .0
                .entry(trigger)
                .or_insert_with(|| RoleSet::empty(roles.len()))
                .insert(position);
        }
    }
    let unfired = Rc::new(unfired);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(at) {
        cache.unfired_triggers.insert(at, Rc::clone(&unfired));
    }
    Ok(unfired)
}

/// The roles that never fire `trigger` of `schema`, `None` where every role
/// fires it.
///
/// # Errors
///
/// Fails as [`unfired`] does.
pub(crate) fn never_firing<DB: sql_traits::traits::DatabaseLike>(
    trigger: &impl TriggerLike,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<RoleSet>, Error> {
    let (table, name) = trigger_key(trigger);
    Ok(unfired(schema, options)?.roles(&table, &name).cloned())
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
) -> Result<BTreeSet<(TableKey, String)>, Error> {
    // The relations, folded, a write the role makes reaches, so that every
    // trigger on one fires.
    let mut reached = BTreeSet::new();
    for function in schema.functions() {
        if returns_trigger(function, schema) || !function.can_execute(role, schema)? {
            continue;
        }
        let Ok(Some(written)) = function_writes(function, schema, options) else {
            return Ok(BTreeSet::new());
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
                return Ok(BTreeSet::new());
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
    Ok(triggers.iter().map(key).filter(|key| !fired.contains(key)).collect())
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
