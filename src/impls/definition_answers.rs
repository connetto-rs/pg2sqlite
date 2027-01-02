//! What the expressions defining columns answer, worked out once however many
//! references read each column.

use alloc::collections::BTreeMap;
use core::cell::RefCell;

use sql_traits::structs::{CatalogType, DerivedCollation};
use sqlparser_expr_eval::Evaluation;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::translator_impls::{json_value::Conversion, vector::UnstoredVector},
};

/// Answers of one kind, by the addresses of the schema they are read against
/// and of the defining expression.
pub(crate) struct Answers<T>(RefCell<BTreeMap<(usize, usize), T>>);

impl<T> Default for Answers<T> {
    fn default() -> Self {
        Self(RefCell::default())
    }
}

impl<T: Clone> Answers<T> {
    /// The answer held at `at`, or the one `read` gives, kept unless it is an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns the error `read` raises.
    pub(crate) fn kept(
        &self,
        at: (usize, usize),
        read: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        if let Some(answer) = self.0.borrow().get(&at) {
            return Ok(answer.clone());
        }
        // Reading it may keep the answers of the definitions below it.
        let answer = read()?;
        self.0.borrow_mut().insert(at, answer.clone());
        Ok(answer)
    }
}

/// The answers of the expressions defining the columns one scope reaches, by
/// what was asked of them. They are held no longer than the query and the
/// schemas those expressions sit in.
#[derive(Default)]
pub(crate) struct DefinitionAnswers {
    pub(crate) evaluations: Answers<Evaluation<CatalogType>>,
    pub(crate) type_names: Answers<Option<String>>,
    pub(crate) scales: Answers<Option<u32>>,
    pub(crate) collations: Answers<DerivedCollation>,
    /// By the address of the arguments of a call in `FROM`, whose collation
    /// its one column takes.
    pub(crate) call_collations: Answers<DerivedCollation>,
    pub(crate) conversions: Answers<Option<Conversion>>,
    pub(crate) unstored_vectors: Answers<Option<UnstoredVector>>,
}
