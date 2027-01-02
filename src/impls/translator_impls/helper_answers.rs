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
pub(crate) const CONDITIONS: [ArmCondition; 10] = [
    ArmCondition::Exclusion,
    ArmCondition::UnsetSetting,
    ArmCondition::SetSetting,
    ArmCondition::EdgeCondition,
    ArmCondition::ParentCondition,
    ArmCondition::CalledCondition,
    ArmCondition::Cap,
    ArmCondition::RequestCondition,
    ArmCondition::TableTest,
    ArmCondition::WalkedTable,
];

/// Answers the sets of helper calls against the schemas a translation holds
/// alive.
pub(crate) trait HelperSets<DB: sql_traits::traits::DatabaseLike> {
    /// The set `helper` returns `role` for `arguments` against `schema` under
    /// the translation's deployment, read with [`CONDITIONS`],
    /// or `None` where `schema` is not one held, it does not declare
    /// `helper`, or the deployment does not declare the acting role.
    fn answer<'s>(
        &'s self,
        helper: &<DB as DatabaseLike>::Function,
        arguments: &[Value],
        role: Option<&str>,
        schema: &DB,
    ) -> Option<Result<Arc<HelperSet<'s, DB>>, HelperSetError>>;
}

/// Answerers by the address of their schema and their acting role.
type ByRole<'d, DB> = BTreeMap<(usize, Option<&'d str>), HelperSetAnswerer<'d, DB>>;

/// One [`HelperSetAnswerer`] for each of the schemas of one batch and each
/// acting role asking, under one deployment.
pub(crate) struct Answerers<'d, DB: sql_traits::traits::DatabaseLike> {
    schemas: BTreeMap<usize, &'d DB>,
    deployment: &'d Deployment,
    by_role: RefCell<ByRole<'d, DB>>,
}

impl<'d, DB: sql_traits::traits::DatabaseLike> Answerers<'d, DB> {
    /// Answerers over `schemas` under the deployment of `options`, or `None`
    /// where `options` names no deployment.
    pub(crate) fn of(schemas: &'d [Rc<DB>], options: &'d Pg2SqliteOptions) -> Option<Self> {
        Some(Self {
            schemas: schemas.iter().map(|schema| (address(&**schema), &**schema)).collect(),
            deployment: options.get_deployment()?,
            by_role: RefCell::default(),
        })
    }
}

impl<DB: sql_traits::traits::DatabaseLike> HelperSets<DB> for Answerers<'_, DB> {
    fn answer<'s>(
        &'s self,
        helper: &<DB as DatabaseLike>::Function,
        arguments: &[Value],
        role: Option<&str>,
        schema: &DB,
    ) -> Option<Result<Arc<HelperSet<'s, DB>>, HelperSetError>> {
        let held = *self.schemas.get(&address(schema))?;
        let helper = held.functions().find(|function| core::ptr::eq(*function, helper))?;
        let role = match role {
            Some(role) => Some(self.deployment.acting_roles().find(|declared| *declared == role)?),
            None => None,
        };
        let mut by_role = self.by_role.borrow_mut();
        let answerer = match by_role.entry((address(held), role)) {
            alloc::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(HelperSetAnswerer::new(self.deployment, role, held, &CONDITIONS).ok()?)
            }
        };
        Some(answerer.answer(helper, arguments))
    }
}
