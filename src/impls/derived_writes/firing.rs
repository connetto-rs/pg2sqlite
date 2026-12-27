//! The triggers a schema holds once a translation unit has run, as the server
//! fires them.

use sql_traits::traits::TriggerLike;
use sqlparser::ast::{CreateTrigger, Statement};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    history::transactions::{Checkpoints, Outline},
    impls::{
        object_name::last_ident,
        translator_impls::{
            plpgsql::fold,
            trigger_slots::{folded_trigger_name, folded_value},
        },
    },
};

/// A trigger the schema holds once the translation unit has run, as the
/// server fires it.
#[derive(Clone, Debug)]
struct FiringTrigger {
    /// The trigger's name, folded.
    name: String,
    /// The table or view it fires on, its last name part folded.
    table: String,
}

impl FiringTrigger {
    fn of(trigger: &impl TriggerLike) -> Option<Self> {
        trigger.function_name()?;
        let table = trigger.target_relation_name();
        Some(Self {
            name: folded_trigger_name(trigger),
            table: folded_value(table.name(), table.name_is_quoted()),
        })
    }

    /// Whether `other` is the same trigger, by its name and the table it
    /// fires on.
    fn same(&self, other: &Self) -> bool {
        (self.name.as_str(), self.table.as_str()) == (other.name.as_str(), other.table.as_str())
    }
}

/// The triggers `statements` leave in place once their rollbacks have run.
pub(super) fn live_triggers<'s>(
    statements: &'s [Statement],
    outline: &Outline,
) -> Vec<&'s CreateTrigger> {
    let mut triggers: Vec<(&CreateTrigger, FiringTrigger)> = Vec::new();
    let mut checkpoints = Checkpoints::new(outline);
    for (index, statement) in statements.iter().enumerate() {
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
        checkpoints.follow(index, &mut triggers);
    }
    checkpoints.finish(triggers).into_iter().map(|(trigger, _)| trigger).collect()
}
