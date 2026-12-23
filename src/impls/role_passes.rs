//! Holds the acting roles of a deployment to one translation, for a replica
//! whose role a function answers on each connection.

use sql_traits::traits::{DatabaseLike, RoleLike, TableLike};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{privileges::RoleTable, session_variable::declared_roles},
    options::TranslationContext,
};

/// Refuses a table of `schema` of which two acting roles may read different
/// columns.
///
/// # Errors
///
/// Refuses such a table and a role `schema` does not declare, and fails as
/// [`RoleTable::kept`] does.
pub(crate) fn check_tables<DB: DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let roles = declared_roles(schema, options)?;
    let Some((first, others)) = roles.split_first() else { return Ok(()) };
    for table in schema.tables() {
        let held = RoleTable::kept(table, *first, schema, options)?;
        for other in others {
            if !RoleTable::kept(table, *other, schema, options)?.readable().eq(held.readable()) {
                return Err(Error::forward_refusal(format!(
                    "The acting roles '{}' and '{}' hold different grants on table '{}', reading \
                     different columns of it, and one translation serving every acting role holds \
                     them to the same ones. Translate for each role with \
                     translate_with_manifest_as(...).",
                    first.name(),
                    other.name(),
                    table.table_name()
                )));
            }
        }
    }
    Ok(())
}

/// The one answer `answers` holds for every role, `lines` naming what an
/// answer holds in order.
///
/// # Errors
///
/// Returns the first error `answers` holds, and refuses two roles whose
/// answers differ, naming the first line they differ on.
///
/// # Panics
///
/// Panics when `answers` is empty, since a deployment always declares an
/// acting role.
pub(crate) fn agreeing<T: PartialEq>(
    answers: &mut dyn Iterator<Item = (&str, Result<T, Error>)>,
    lines: impl Fn(&T) -> Vec<String>,
) -> Result<T, Error> {
    let (first, answer) = answers.next().expect("a deployment declares an acting role");
    let answer = answer?;
    for (role, other) in answers {
        let other = other?;
        if other != answer {
            let end = || core::iter::once(String::new());
            let (left, right) = lines(&answer)
                .into_iter()
                .chain(end())
                .zip(lines(&other).into_iter().chain(end()))
                .find(|(left, right)| left != right)
                .unwrap_or_default();
            return Err(Error::forward_refusal(format!(
                "The acting roles '{first}' and '{role}' translate differently, `{left}` against \
                 `{right}`, and one translation serving every acting role holds them to the \
                 same. Translate for each role with translate_with_manifest_as(...)."
            )));
        }
    }
    Ok(answer)
}
