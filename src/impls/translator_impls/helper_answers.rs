//! The sets helper calls return, each helper answered once for its arguments
//! against a schema the translation of one batch holds alive.

use alloc::{collections::BTreeMap, rc::Rc, sync::Arc};
use core::cell::RefCell;

use sql_traits::{
    errors::HelperSetError,
    structs::{ArmCondition, Deployment, HelperSet, HelperSetAnswerer, ParserDB},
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
pub(crate) trait HelperSets {
    /// The set `helper` returns for `arguments` against `schema` acting as
    /// `role`, read with [`CONDITIONS`], or `None` where `role` is not the
    /// one the answers are for, `schema` is not one held, or it does not
    /// declare `helper`.
    fn answer<'s>(
        &'s self,
        helper: &<ParserDB as DatabaseLike>::Function,
        arguments: &[Value],
        schema: &ParserDB,
        role: Option<&str>,
    ) -> Option<Result<Arc<HelperSet<'s, ParserDB>>, HelperSetError>>;
}

/// One [`HelperSetAnswerer`] for each of the schemas of one batch, under one
/// deployment and acting role.
pub(crate) struct Answerers<'d> {
    schemas: BTreeMap<usize, &'d ParserDB>,
    deployment: &'d Deployment,
    role: Option<&'d str>,
    by_schema: RefCell<BTreeMap<usize, HelperSetAnswerer<'d, ParserDB>>>,
}

impl<'d> Answerers<'d> {
    /// Answerers over `schemas` under the deployment and acting role of
    /// `options`, or `None` where `options` names no deployment.
    pub(crate) fn of(schemas: &'d [Rc<ParserDB>], options: &'d Pg2SqliteOptions) -> Option<Self> {
        Some(Self {
            schemas: schemas.iter().map(|schema| (address(&**schema), &**schema)).collect(),
            deployment: options.get_deployment()?,
            role: options.get_acting_role(),
            by_schema: RefCell::default(),
        })
    }
}

impl HelperSets for Answerers<'_> {
    fn answer<'s>(
        &'s self,
        helper: &<ParserDB as DatabaseLike>::Function,
        arguments: &[Value],
        schema: &ParserDB,
        role: Option<&str>,
    ) -> Option<Result<Arc<HelperSet<'s, ParserDB>>, HelperSetError>> {
        if role != self.role {
            return None;
        }
        let held = *self.schemas.get(&address(schema))?;
        let helper = held.functions().find(|function| core::ptr::eq(*function, helper))?;
        let mut by_schema = self.by_schema.borrow_mut();
        let answerer = match by_schema.entry(address(held)) {
            alloc::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                match HelperSetAnswerer::new(self.deployment, self.role, held, &CONDITIONS) {
                    Ok(answerer) => entry.insert(answerer),
                    Err(error) => return Some(Err(error.into())),
                }
            }
        };
        Some(answerer.answer(helper, arguments))
    }
}
