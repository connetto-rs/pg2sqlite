//! Generated objects accompanying tables and views across the batch.

use core::ops::ControlFlow;

use sql_traits::{
    structs::{IdentifierCase, ParserDB, View},
    traits::{DatabaseLike, ViewLike},
    utils::walk::walk_relations,
};
use sqlparser::ast::{
    ColumnOption, CreateTable, CreateTableOptions, CreateView, DropTrigger, Expr,
    ForeignKeyConstraint, Ident, ObjectName, ObjectType, SqlOption, Statement, TableConstraint,
    Value, ViewColumnDef,
};

use super::{
    drop_column_rebuild::{self, fold},
    view_table::{self, ViewForm, ViewTable},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        object_name::{resolve_declared_table, sqlite_unqualified_object_name},
    },
    options::TranslationContext,
    warnings::{TranslationWarning, WarningSink},
};

#[derive(Clone, Copy)]
pub(crate) enum ReplicaSide {
    Held,
    Target,
}

/// Translates a statement against a schema, answering what it emits and the
/// warnings it raises.
pub(crate) type Translate<'t> = dyn FnMut(
        &Statement,
        &ParserDB,
        ReplicaSide,
    ) -> Result<(Vec<Statement>, Vec<TranslationWarning>), Error>
    + 't;

/// One table whose translation differs between the two schemas.
struct Change<'s> {
    /// The table as the new schema declares it.
    table: &'s CreateTable,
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
    fn reached<'s>(&self, before: &'s ParserDB) -> Vec<&'s CreateTable> {
        before
            .tables()
            .filter(|table| {
                self.captured.contains(&fold(&table.name))
                    || (!table.temporary
                        && foreign_keys(table)
                            .any(|key| self.captured.contains(&fold(&key.foreign_table))))
            })
            .collect()
    }
}

/// The foreign keys `table` declares.
pub(super) fn foreign_keys(table: &CreateTable) -> impl Iterator<Item = &ForeignKeyConstraint> {
    let inline = table.columns.iter().flat_map(|column| &column.options).filter_map(|option| {
        match &option.option {
            ColumnOption::ForeignKey(key) => Some(key),
            _ => None,
        }
    });
    let declared = table.constraints.iter().filter_map(|constraint| {
        match constraint {
            TableConstraint::ForeignKey(key) => Some(key),
            _ => None,
        }
    });
    inline.chain(declared)
}

/// How `table` changes between the translation against `before`, with what
/// `boundary`, the statements the statement being translated emitted, drops
/// and creates, and the one against `after`, absent when it does not.
///
/// # Errors
///
/// Returns a refused translation.
fn change<'s>(
    table: &CreateTable,
    (before, after): (&ParserDB, &'s ParserDB),
    boundary: &[Statement],
    translate: &mut Translate<'_>,
    emit: WarningSink<'_>,
) -> Result<Option<Change<'s>>, Error> {
    let source = Statement::CreateTable(drop_column_rebuild::as_declared(table, before)?);
    let Some(declared) = resolve_declared_table(after, table)? else { return Ok(None) };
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
pub(crate) fn reshaped(
    (before, after): (&ParserDB, &ParserDB),
    touched: &Touched,
    boundary: &[Statement],
    options: &TranslationContext<'_>,
    translate: &mut Translate<'_>,
    emit: WarningSink<'_>,
) -> Result<(Vec<Statement>, Vec<ObjectName>), Error> {
    let (view_drops, view_creations) =
        reshaped_views((before, after), boundary, options, translate, &mut *emit)?;
    let mut changes = Vec::new();
    for reached in touched.reached(before) {
        changes.extend(change(reached, (before, after), boundary, translate, &mut *emit)?);
    }
    if changes.is_empty() {
        let mut statements = view_drops;
        statements.extend(view_creations);
        return Ok((statements, Vec::new()));
    }

    let mut statements = view_drops;
    for change in &changes {
        for created in &change.dropped {
            statements.push(drop_of(created)?);
        }
    }
    for change in &changes {
        statements.extend(change.created.iter().cloned());
    }
    statements.extend(view_creations);
    Ok((statements, changes.iter().map(|change| change.table.name.clone()).collect()))
}

/// The statements moving each view `before` holds to the form `after` holds
/// it in, the drops of the forms the replica no longer holds and the
/// creations of the new ones. A view's table whose shape stays keeps its
/// rows, and only its guards move. `boundary` is what the statement being
/// translated emitted, whose drops the replica already holds.
///
/// # Errors
///
/// Returns a refused translation.
fn reshaped_views(
    (before, after): (&ParserDB, &ParserDB),
    boundary: &[Statement],
    options: &TranslationContext<'_>,
    translate: &mut Translate<'_>,
    emit: WarningSink<'_>,
) -> Result<(Vec<Statement>, Vec<Statement>), Error> {
    let gone: Vec<String> = boundary.iter().flat_map(dropped_names).collect();
    let mut drops = Vec::new();
    let mut creations = Vec::new();
    for view in before.views() {
        let held_name = view_table::sqlite_name(view, before)?;
        let held = ViewForm::of(view, before, options)?;
        let kept = after.view_by_target(view.target_name(), IdentifierCase::AsWritten)?;
        let target = match kept {
            Some(kept) => ViewForm::of(kept, after, options)?,
            None => ViewForm::Off,
        };
        let dropped = gone.contains(&fold(&held_name));
        match (held, target, kept) {
            (ViewForm::Table, ViewForm::Table, Some(kept)) => {
                let target_name = view_table::sqlite_name(kept, after)?;
                let was = ViewTable::of(view, before)?.statements(
                    view,
                    &held_name,
                    before,
                    options,
                    &mut |_| {},
                )?;
                let now = ViewTable::of(kept, after)?.statements(
                    kept,
                    &target_name,
                    after,
                    options,
                    emit,
                )?;
                if was.first() == now.first() {
                    for held in was.iter().filter(|held| !now.contains(held)) {
                        drops.push(drop_of(held)?);
                    }
                    creations.extend(now.into_iter().filter(|created| !was.contains(created)));
                } else {
                    if !dropped {
                        drops.push(ast_builder::drop_table(held_name, true));
                    }
                    creations.extend(now);
                }
            }
            (ViewForm::View, ViewForm::View, _) | (ViewForm::Off, ViewForm::Off, _) => {}
            (held, target, kept) => {
                match held {
                    ViewForm::Table if !dropped => {
                        drops.push(ast_builder::drop_table(held_name, true));
                    }
                    ViewForm::View if !dropped && kept.is_some() => {
                        drops.push(ast_builder::drop_view(held_name, true));
                    }
                    ViewForm::Table | ViewForm::View | ViewForm::Off => {}
                }
                let Some(kept) = kept else { continue };
                match target {
                    ViewForm::Table => {
                        let target_name = view_table::sqlite_name(kept, after)?;
                        creations.extend(ViewTable::of(kept, after)?.statements(
                            kept,
                            &target_name,
                            after,
                            options,
                            emit,
                        )?);
                    }
                    ViewForm::View => {
                        let (created, warnings) =
                            translate(&creation(kept), after, ReplicaSide::Target)?;
                        for warning in warnings {
                            emit(warning);
                        }
                        creations.extend(created);
                    }
                    ViewForm::Off => {}
                }
            }
        }
    }
    Ok((drops, creations))
}

/// The `CREATE VIEW` declaring `view` as its schema holds it.
pub(crate) fn creation(view: &View) -> Statement {
    let spelled = |name: &str, quoted: bool| {
        if quoted { Ident::with_quote('"', name) } else { Ident::new(name) }
    };
    let mut name = Vec::with_capacity(2);
    if let Some(qualifier) = view.view_schema() {
        name.push(spelled(qualifier, view.view_schema_is_quoted()));
    }
    name.push(spelled(view.view_name(), view.view_name_is_quoted()));
    let options = if view.is_security_invoker() {
        CreateTableOptions::With(vec![SqlOption::KeyValue {
            key: ObjectName::from(vec![Ident::new("security_invoker")]),
            value: Expr::Value(Value::Boolean(true).with_empty_span()),
        }])
    } else {
        CreateTableOptions::None
    };
    Statement::CreateView(CreateView {
        or_alter: false,
        or_replace: false,
        materialized: false,
        secure: false,
        name: ObjectName::from(name),
        name_before_not_exists: false,
        columns: view
            .declared_column_names()
            .iter()
            .map(|(column, quoted)| {
                ViewColumnDef { name: spelled(column, *quoted), data_type: None, options: None }
            })
            .collect(),
        query: Box::new(view.definition().clone()),
        options,
        cluster_by: Vec::new(),
        comment: None,
        with_no_schema_binding: false,
        if_not_exists: false,
        temporary: view.is_temporary(),
        to: None,
        params: None,
        copy_grants: false,
        check_option: None,
    })
}
