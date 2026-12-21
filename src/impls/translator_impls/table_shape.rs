//! Generated objects accompanying tables across the batch.

use core::ops::ControlFlow;

use sql_traits::{
    traits::{ForeignKeyLike, TableLike},
    utils::walk::walk_relations,
};
use sqlparser::ast::{CreateTable, DropTrigger, ObjectName, ObjectType, Statement};

use super::drop_column_rebuild::{self, fold};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{ast_builder, object_name::sqlite_unqualified_object_name},
    warnings::{TranslationWarning, WarningSink},
};

#[derive(Clone, Copy)]
pub(crate) enum ReplicaSide {
    Held,
    Target,
}

/// Translates a statement against a schema, answering what it emits and the
/// warnings it raises.
pub(crate) type Translate<'t, DB> = dyn FnMut(&Statement, &DB, ReplicaSide) -> Result<(Vec<Statement>, Vec<TranslationWarning>), Error>
    + 't;

/// One table whose translation differs between the two schemas.
struct Change<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The table as the new schema declares it.
    table: &'s DB::Table,
    /// The generated objects the replica holds that the new translation
    /// does not.
    dropped: Vec<Statement>,
    /// The generated objects the new translation adds.
    created: Vec<Statement>,
}

/// Splits a table's translation into its storage and the objects generated
/// beside it.
pub(super) fn split(statements: Vec<Statement>) -> (Option<CreateTable>, Vec<Statement>) {
    let mut storage = None;
    let mut generated = Vec::with_capacity(statements.len());
    for statement in statements {
        match statement {
            Statement::CreateTable(create) if storage.is_none() => storage = Some(create),
            other => generated.push(other),
        }
    }
    (storage, generated)
}

/// The statement dropping the object `created` creates.
///
/// # Errors
///
/// Returns the refusal for a generated statement that creates no object a
/// later change can drop.
fn drop_of(created: &Statement) -> Result<Statement, Error> {
    let object = |object_type: ObjectType, name: &ObjectName| {
        ast_builder::drop_object(object_type, sqlite_unqualified_object_name(name), true)
    };
    match created {
        Statement::CreateView(view) => Ok(object(ObjectType::View, &view.name)),
        Statement::CreateIndex(index) => {
            index
                .name
                .as_ref()
                .map(|name| object(ObjectType::Index, name))
                .ok_or_else(|| irrevocable(created))
        }
        Statement::CreateTrigger(trigger) => {
            Ok(Statement::DropTrigger(DropTrigger {
                if_exists: true,
                trigger_name: trigger.name.clone(),
                table_name: None,
                option: None,
            }))
        }
        Statement::CreateTable(table)
            if super::hidden_referenced_rows::body_statement_keys::is_capture_table(
                &table.name,
            ) =>
        {
            Ok(object(ObjectType::Table, &table.name))
        }
        Statement::CreateVirtualTable { name, .. } => Ok(object(ObjectType::Table, name)),
        _ => Err(irrevocable(created)),
    }
}

/// The folded names of the objects `drop` drops.
fn dropped_names(drop: &Statement) -> impl Iterator<Item = String> + '_ {
    let (trigger, names) = match drop {
        Statement::DropTrigger(drop) => (Some(&drop.trigger_name), &[][..]),
        Statement::Drop { names, .. } => (None, names.as_slice()),
        _ => (None, &[][..]),
    };
    trigger.into_iter().chain(names).map(fold)
}

/// Whether `statement`, a trigger, reads one of `relations`, folded.
fn reads_any(statement: &Statement, relations: &[String]) -> bool {
    matches!(statement, Statement::CreateTrigger(_))
        && walk_relations(statement, |relation| {
            if relations.contains(&fold(relation)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
}

/// The refusal for `created`, which a reshaped table no longer emits and
/// the replica cannot take back.
fn irrevocable(created: &Statement) -> Error {
    Error::forward_refusal(format!(
        "a later grant, policy, row-security or column change alters the replica's form of a \
         table, which emitted `{created}`, a statement the replica cannot take back"
    ))
}

/// The tables whose body-statement captures changed.
#[derive(Default)]
pub(crate) struct Touched {
    captured: Vec<String>,
}

impl Touched {
    /// Follows the captures moving off or onto `tables`.
    pub(crate) fn captures_moved<'n>(&mut self, tables: impl IntoIterator<Item = &'n ObjectName>) {
        self.captured.extend(tables.into_iter().map(fold));
    }

    /// The captured tables and the tables referencing them.
    fn reached<'s, DB: sql_traits::traits::DatabaseLike>(
        &self,
        before: &'s DB,
    ) -> Result<Vec<&'s DB::Table>, Error> {
        let mut reached = Vec::new();
        for table in before.tables() {
            if self.captured.contains(&fold(&crate::impls::object_name::stored_table_name(table)))
                || (!table.is_temporary()
                    && table.foreign_keys(before)?.any(|key| {
                        self.captured.contains(&fold(
                            &crate::impls::object_name::target_object_name(
                                &key.referenced_table_name(),
                            ),
                        ))
                    }))
            {
                reached.push(table);
            }
        }
        Ok(reached)
    }
}

/// How `table` changes between the translation against `before`, with what
/// `boundary`, the statements the statement being translated emitted, drops
/// and creates, and the one against `after`, absent when it does not.
///
/// # Errors
///
/// Returns a refused translation.
fn change<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    (before, after): (&DB, &'s DB),
    boundary: &[Statement],
    translate: &mut Translate<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Change<'s, DB>>, Error> {
    let source = Statement::CreateTable(drop_column_rebuild::as_declared(table, before)?);
    let Some(declared) = crate::impls::object_name::resolve_stored_table(
        after,
        &crate::impls::object_name::stored_table_name(table),
    )?
    else {
        return Ok(None);
    };
    let (was, held_warnings) = translate(&source, before, ReplicaSide::Held)?;
    let (now, warnings) = translate(&source, after, ReplicaSide::Target)?;
    let ((_, held), (_, generated)) = (split(was), split(now));
    let gone: Vec<String> = boundary.iter().flat_map(dropped_names).collect();
    let held: Vec<Statement> = held
        .into_iter()
        .filter(|statement| {
            let removed = match statement {
                Statement::CreateTable(table) => gone.contains(&fold(&table.name)),
                other => {
                    drop_of(other)
                        .is_ok_and(|drop| dropped_names(&drop).any(|name| gone.contains(&name)))
                }
            };
            !removed
        })
        .chain(boundary.iter().filter(|statement| generated.contains(statement)).cloned())
        .collect();
    if held == generated {
        return Ok(None);
    }
    for warning in warnings.into_iter().filter(|warning| !held_warnings.contains(warning)) {
        emit(warning);
    }
    let mut dropped: Vec<Statement> =
        held.iter().filter(|statement| !generated.contains(statement)).cloned().collect();
    let dropped_views: Vec<String> = dropped
        .iter()
        .filter_map(|statement| {
            match statement {
                Statement::CreateView(view) => Some(fold(&view.name)),
                _ => None,
            }
        })
        .collect();
    // A trigger reading a dropped view would fail SQLite's schema check on
    // the next table alteration, so it goes with the view, changed or not.
    dropped.extend(
        held.iter()
            .filter(|statement| {
                generated.contains(statement) && reads_any(statement, &dropped_views)
            })
            .cloned(),
    );
    // Dropping a view takes its triggers, changed or not.
    let created = generated.iter().filter(|statement| {
        !held.contains(statement)
            || matches!(statement, Statement::CreateTrigger(trigger)
                if dropped_views.contains(&fold(&trigger.table_name)))
            || reads_any(statement, &dropped_views)
    });
    Ok(Some(Change { table: declared, dropped, created: created.cloned().collect() }))
}

/// Updates generated objects for the tables whose body-statement captures
/// changed.
///
/// # Errors
///
/// Returns a refused translation, and the refusal for a change the replica
/// cannot carry out.
pub(crate) fn reshaped<DB: sql_traits::traits::DatabaseLike>(
    (before, after): (&DB, &DB),
    touched: &Touched,
    boundary: &[Statement],
    translate: &mut Translate<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<(Vec<Statement>, Vec<ObjectName>), Error> {
    let mut changes = Vec::new();
    for reached in touched.reached(before)? {
        changes.extend(change(reached, (before, after), boundary, translate, &mut *emit)?);
    }
    let mut statements = Vec::new();
    for change in &changes {
        for created in &change.dropped {
            statements.push(drop_of(created)?);
        }
    }
    for change in &changes {
        statements.extend(change.created.iter().cloned());
    }
    Ok((
        statements,
        changes
            .iter()
            .map(|change| crate::impls::object_name::stored_table_name(change.table))
            .collect(),
    ))
}
