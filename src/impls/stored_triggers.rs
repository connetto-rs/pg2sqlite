//! Which triggers of the schema a batch starts from the replica leaves to the
//! server.
//!
//! Reading one trigger reads the policies of every table its function reads,
//! and a statement asks about the triggers of the few tables it writes. Each
//! trigger is therefore read when something first asks about it.

use alloc::{collections::BTreeMap, rc::Rc};
use core::cell::RefCell;

use sql_traits::traits::{DatabaseLike, TriggerLike};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::HeldTrigger,
        derived_writes::left_to_server,
        role_set::{RoleSet, covers_every},
        translator_impls::unfired::never_firing,
    },
    options::TranslationContext,
};

/// The triggers of the schema a batch starts from.
pub(crate) struct StoredTriggers<'a, DB: DatabaseLike> {
    schema: &'a DB,
    /// The context the triggers are read in, which knows of no trigger the
    /// replica leaves off.
    context: TranslationContext<'a, DB>,
    /// The roles each trigger read so far is left to the server for, by name.
    left: RefCell<BTreeMap<String, Rc<[RoleSet]>>>,
}

impl<'a, DB: DatabaseLike> StoredTriggers<'a, DB> {
    /// The triggers of `schema`, read in `context`, one nothing of the batch
    /// is registered in.
    pub(crate) fn new(schema: &'a DB, mut context: TranslationContext<'a, DB>) -> Self {
        context.batch_cache().borrow_mut().keep_for([schema]);
        context.record_every_trigger(&[], Some(schema));
        Self { schema, context, left: RefCell::default() }
    }

    /// The roles the replica leaves each trigger named `name` to the server
    /// for, one it keeps for every role left out.
    pub(crate) fn left(&self, name: &str) -> Rc<[RoleSet]> {
        if let Some(kept) = self.left.borrow().get(name) {
            return Rc::clone(kept);
        }
        let left: Rc<[RoleSet]> = self
            .schema
            .triggers()
            .filter(|trigger| trigger.name() == name)
            .filter_map(|trigger| {
                left_roles(
                    trigger,
                    HeldTrigger::Stored(trigger),
                    || Ok(trigger.function(self.schema)),
                    self.schema,
                    &self.context,
                )
            })
            .collect();
        self.left.borrow_mut().insert(name.to_owned(), Rc::clone(&left));
        left
    }
}

/// The roles the replica leaves `trigger`, `held` as the batch holds it, to
/// the server for, every one where no other role fires it. `None` where the
/// replica keeps it, and where it cannot be read, which its translation
/// reports.
pub(crate) fn left_roles<'s, DB: DatabaseLike>(
    trigger: &impl TriggerLike,
    held: HeldTrigger<'s, DB>,
    function: impl FnOnce() -> Result<Option<&'s DB::Function>, Error>,
    schema: &'s DB,
    context: &TranslationContext<'_, DB>,
) -> Option<RoleSet> {
    let left = left_to_server(held, function, schema, context).ok()??.roles;
    let never = never_firing(trigger, schema, context).ok().flatten();
    Some(if covers_every(Some(&left), never.as_ref()) { left.every() } else { left })
}
