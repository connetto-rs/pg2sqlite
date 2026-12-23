//! Holds the acting roles of a deployment to one translation, for a replica
//! whose role a function answers on each connection.

use sql_traits::{
    structs::{ActingRole, RowStatement},
    traits::{DatabaseLike, RoleLike, TableLike},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{privileges::RoleTable, row_answers::row_answer, session_variable::declared_roles},
    options::TranslationContext,
};

/// The statement shapes the translation of a table settles policies for.
const STATEMENTS: [RowStatement; 5] = [
    RowStatement::Select,
    RowStatement::SelectLocking,
    RowStatement::Insert { returning: false },
    RowStatement::Update { reads: true },
    RowStatement::Delete { reads: true },
];

/// Refuses a table of `schema` on which two acting roles hold different
/// grants or pass different policies.
///
/// # Errors
///
/// Refuses such a table and a role `schema` does not declare, and fails as
/// [`row_answer`] does.
pub(crate) fn check_tables<DB: DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let roles = declared_roles(schema, options)?;
    let Some((first, others)) = roles.split_first() else { return Ok(()) };
    for table in schema.tables() {
        let held = RoleTable::kept(table, *first, schema, options)?;
        for other in others {
            if RoleTable::kept(table, *other, schema, options)? != held {
                return Err(disagreement::<DB>(table, first, other, "hold different grants on"));
            }
        }
        if !held.reads_any() {
            continue;
        }
        for statement in STATEMENTS {
            let answer =
                |role| row_answer(table, schema, statement, ActingRole::Declared(role), options);
            let settled = answer(*first)?;
            for other in others {
                if answer(*other)? != settled {
                    return Err(disagreement::<DB>(
                        table,
                        first,
                        other,
                        "are bound by different policies on",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The refusal of `table`, on which `first` and `other` differ as `differs`
/// says.
fn disagreement<DB: DatabaseLike>(
    table: &DB::Table,
    first: &DB::Role,
    other: &DB::Role,
    differs: &str,
) -> Error {
    Error::forward_refusal(format!(
        "The acting roles '{}' and '{}' {differs} table '{}', and one translation serving every \
         acting role holds them to the same ones. Translate for each role with \
         translate_with_manifest_as(...).",
        first.name(),
        other.name(),
        table.table_name()
    ))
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
