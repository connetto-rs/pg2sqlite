//! The triggers a schema holds once a translation unit has run, as the server
//! fires them.

use sql_traits::traits::TriggerLike;
use sqlparser::ast::{CreateTrigger, Statement, TriggerPeriod};

use super::Event;
use crate::impls::{
    object_name::last_ident,
    translator_impls::{
        plpgsql::fold,
        trigger_slots::{folded_trigger_name, folded_value},
    },
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// A trigger the schema holds once the translation unit has run, as the
/// server fires it.
#[derive(Clone, Debug)]
pub(crate) struct FiringTrigger {
    /// The trigger's name, folded.
    name: String,
    /// The table or view it fires on, its last name part folded.
    table: String,
    events: Vec<Event>,
    instead_of: bool,
}

impl FiringTrigger {
    pub(crate) fn of(trigger: &impl TriggerLike) -> Option<Self> {
        trigger.function_name()?;
        let table = trigger.target_relation_name();
        Some(Self {
            name: folded_trigger_name(trigger),
            table: folded_value(table.name(), table.name_is_quoted()),
            events: trigger.events().iter().map(Event::of).collect(),
            instead_of: matches!(trigger.timing(), Some(TriggerPeriod::InsteadOf)),
        })
    }

    /// Whether the trigger takes, in place of the view `relation`, folded,
    /// a write of one of `events` to it.
    pub(crate) fn takes(&self, relation: &str, events: &[Event]) -> bool {
        self.instead_of
            && self.table == relation
            && events.iter().any(|event| self.events.contains(event))
    }

    /// Whether `other` is the same trigger, by its name and the table it
    /// fires on.
    fn same(&self, other: &Self) -> bool {
        (self.name.as_str(), self.table.as_str()) == (other.name.as_str(), other.table.as_str())
    }
}

/// The triggers `statements` leave in place, each created one replacing an
/// earlier one of its name on its table.
pub(super) fn live_triggers(statements: &[Statement]) -> Vec<&CreateTrigger> {
    let mut triggers: Vec<(&CreateTrigger, FiringTrigger)> = Vec::new();
    for statement in statements {
        match statement {
            Statement::CreateTrigger(trigger) => {
                let Some(created) = FiringTrigger::of(trigger) else { continue };
                triggers.retain(|(_, kept)| !kept.same(&created));
                triggers.push((trigger, created));
            }
            Statement::DropTrigger(drop) => {
                let name = last_ident(&drop.trigger_name).map(fold);
                let table = drop.table_name.as_ref().and_then(last_ident).map(fold);
                triggers.retain(|(_, kept)| {
                    name.as_deref() != Some(kept.name.as_str())
                        || table.as_deref().is_some_and(|table| table != kept.table)
                });
            }
            _ => {}
        }
    }
    triggers.into_iter().map(|(trigger, _)| trigger).collect()
}
