//! The sets helper calls return, each helper answered once for its arguments
//! against a schema the translation of one batch holds alive.

use alloc::{collections::BTreeMap, rc::Rc, sync::Arc};
use core::cell::RefCell;

use sql_traits::{
    errors::HelperSetError,
    structs::{ArmCondition, Deployment, HelperSet, HelperSetAnswerer},
    traits::DatabaseLike,
};
use sqlparser::ast::Value;

use crate::{impls::batch_cache::address, options::Pg2SqliteOptions};

/// The conditions an arm of a helper's set is read with.
pub(crate) const CONDITIONS: [ArmCondition; 9] = [
    ArmCondition::Exclusion,
    ArmCondition::UnsetSetting,
    ArmCondition::SetSetting,
    ArmCondition::EdgeCondition,
    ArmCondition::ParentCondition,
    ArmCondition::CalledCondition,
    ArmCondition::Cap,
    ArmCondition::RequestCondition,
    ArmCondition::TableTest,
];

/// Answers the sets of helper calls against the schemas a translation holds
/// alive.
pub(crate) trait HelperSets<DB: sql_traits::traits::DatabaseLike> {
    /// The set `helper` returns for `arguments` against `schema` under the
    /// translation's deployment and acting role, read with [`CONDITIONS`],
    /// or `None` where `schema` is not one held, it does not declare
    /// `helper`, or the deployment does not declare the acting role.
    fn answer<'s>(
        &'s self,
        helper: &<DB as DatabaseLike>::Function,
        arguments: &[Value],
        schema: &DB,
    ) -> Option<Result<Arc<HelperSet<'s, DB>>, HelperSetError>>;
}

/// One [`HelperSetAnswerer`] for each of the schemas of one batch, under one
/// deployment and acting role.
pub(crate) struct Answerers<'d, DB: sql_traits::traits::DatabaseLike> {
    schemas: BTreeMap<usize, &'d DB>,
    deployment: &'d Deployment,
    role: Option<&'d str>,
    by_schema: RefCell<BTreeMap<usize, HelperSetAnswerer<'d, DB>>>,
}

impl<'d, DB: sql_traits::traits::DatabaseLike> Answerers<'d, DB> {
    /// Answerers over `schemas` under the deployment and acting role of
    /// `options`, or `None` where `options` names no deployment.
    pub(crate) fn of(schemas: &'d [Rc<DB>], options: &'d Pg2SqliteOptions) -> Option<Self> {
        Some(Self {
            schemas: schemas.iter().map(|schema| (address(&**schema), &**schema)).collect(),
            deployment: options.get_deployment()?,
            role: options.get_acting_role(),
            by_schema: RefCell::default(),
        })
    }
}

impl<DB: sql_traits::traits::DatabaseLike> HelperSets<DB> for Answerers<'_, DB> {
    fn answer<'s>(
        &'s self,
        helper: &<DB as DatabaseLike>::Function,
        arguments: &[Value],
        schema: &DB,
    ) -> Option<Result<Arc<HelperSet<'s, DB>>, HelperSetError>> {
        let held = *self.schemas.get(&address(schema))?;
        let helper = held.functions().find(|function| core::ptr::eq(*function, helper))?;
        let mut by_schema = self.by_schema.borrow_mut();
        let answerer = match by_schema.entry(address(held)) {
            alloc::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(
                    HelperSetAnswerer::new(self.deployment, self.role, held, &CONDITIONS).ok()?,
                )
            }
        };
        Some(answerer.answer(helper, arguments))
    }
}
