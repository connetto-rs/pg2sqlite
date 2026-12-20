//! The top-level writes a replica receiving its rows from the server leaves
//! out under
//! [`with_seed_rows_omitted`](crate::options::Pg2SqliteOptions::with_seed_rows_omitted).

use sql_traits::traits::{TableLike, ViewLike};
use sqlparser::ast::{CopySource, ObjectName, Query, SetExpr, Statement, TableFactor, TableObject};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{last_ident_value_or_display, resolve_translation_table},
        returning_scope::delete_target,
    },
    options::TranslationContext,
    warnings::TranslationWarning,
};

/// The warnings naming each table the top-level `statement` writes rows of,
/// when the replica leaves it out, or `None` when the script runs it.
/// `written` is the schema the statement was written against.
///
/// # Errors
///
/// Refuses a schema qualifier `written` does not declare, and propagates a
/// lookup failure.
pub(crate) fn left_to_server<DB: sql_traits::traits::DatabaseLike>(
    statement: &Statement,
    written: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Vec<TranslationWarning>>, Error> {
    if !options.is_seed_rows_omitted() {
        return Ok(None);
    }
    let mut writes = Vec::new();
    add_writes(statement, &mut writes);
    if writes.is_empty() {
        return Ok(None);
    }
    let mut temporary = true;
    for (_, target) in &writes {
        temporary = match target {
            Some(target) => is_temporary(target, written)?,
            None => false,
        };
        if !temporary {
            break;
        }
    }
    if temporary {
        return Ok(None);
    }
    let name = statement.to_string();
    Ok(Some(
        writes
            .into_iter()
            .filter_map(|(construct, target)| {
                Some(TranslationWarning::LeftToServer {
                    construct: construct.to_owned(),
                    name: name.clone(),
                    table: last_ident_value_or_display(target?),
                    reason: "the replica receives its rows from the server, which ran this write \
                             itself"
                        .to_owned(),
                })
            })
            .collect(),
    ))
}

/// Whether `name` resolves in `written` to a `TEMP` table or view.
fn is_temporary<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    written: &DB,
) -> Result<bool, Error> {
    match resolve_translation_table(written, name)? {
        Some(table) => Ok(table.is_temporary()),
        None => {
            Ok(super::view_writes::resolve_view(name, written)?.is_some_and(ViewLike::is_temporary))
        }
    }
}

/// Adds the kind and target of each write `statement` makes to `writes`, the
/// target `None` where it names no table.
#[cfg_attr(feature = "std", recursive::recursive)]
fn add_writes<'s>(
    statement: &'s Statement,
    writes: &mut Vec<(&'static str, Option<&'s ObjectName>)>,
) {
    fn relation(factor: &TableFactor) -> Option<&ObjectName> {
        match factor {
            TableFactor::Table { name, .. } => Some(name),
            _ => None,
        }
    }
    match statement {
        Statement::Insert(insert) => {
            let target = match &insert.table {
                TableObject::TableName(name) => Some(name),
                TableObject::TableFunction(_) | TableObject::TableQuery(_) => None,
            };
            writes.push(("INSERT", target));
        }
        Statement::Update(update) => writes.push(("UPDATE", relation(&update.table.relation))),
        Statement::Delete(delete) => {
            writes.push(("DELETE", delete_target(&delete.from).and_then(relation)));
        }
        Statement::Merge(merge) => writes.push(("MERGE", relation(&merge.table))),
        Statement::Truncate(truncate) => {
            writes
                .extend(truncate.table_names.iter().map(|target| ("TRUNCATE", Some(&target.name))));
        }
        Statement::Copy { source: CopySource::Table { table_name, .. }, to: false, .. } => {
            writes.push(("COPY", Some(table_name)));
        }
        Statement::Query(query) => add_query_writes(query, writes),
        _ => {}
    }
}

/// Adds the writes of `query`'s common table expressions, then of its body,
/// to `writes`.
#[cfg_attr(feature = "std", recursive::recursive)]
fn add_query_writes<'s>(
    query: &'s Query,
    writes: &mut Vec<(&'static str, Option<&'s ObjectName>)>,
) {
    for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
        add_query_writes(&cte.query, writes);
    }
    match query.body.as_ref() {
        SetExpr::Insert(statement)
        | SetExpr::Update(statement)
        | SetExpr::Delete(statement)
        | SetExpr::Merge(statement) => add_writes(statement, writes),
        _ => {}
    }
}
