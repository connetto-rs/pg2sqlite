//! Holds back a table's generated view while it reads a relation the batch
//! creates later, or the columns a later statement adds or rebuilds.
//!
//! The view standing for a table under row-level security, and the guards
//! around it, carry the policies and columns the table holds at the end of the
//! batch from the table's own position, or from a later reshape changing them.
//! A policy may read a table the source creates after that, and a column may
//! be added or change type after it, which PostgreSQL runs, since the policy
//! and the column only change once that statement runs. SQLite resolves a
//! view's names whenever a statement runs through it, and every `ALTER TABLE`
//! that renames or drops, as a rebuild does, resolves
//! every view and trigger of the schema, so a view naming a missing table or
//! column breaks the statements in between. The view and its guards wait for
//! the last relation and column change they need, and a statement in between
//! that names the table reads and writes it through a pass-through view, as
//! PostgreSQL's table owner does before a policy binds it. The pass-through
//! view holds the columns of the table as each column change leaves them.
//!
//! A change a rollback undoes while the view stays moves no view. The
//! pass-through view stands in from that change to the rollback, which brings
//! the view back.

use alloc::collections::{BTreeMap, BTreeSet};

use sql_traits::utils::walk::walk_expressions;
use sqlparser::ast::{
    AlterTableOperation, CreateTable, Expr, ObjectName, ObjectType, RenameTableNameKind, Statement,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    history::transactions::{Checkpoints, Outline},
    impls::{
        ast_builder, object_name::last_ident_value_or_display, scoped_relations::relation_names,
    },
};

/// Moves every generated view that reads a relation the script does not hold
/// at that point but creates later, that reads a column another relation
/// gains later, or that disagrees with its backing table on the columns until
/// a later statement adds, drops or renames one,
/// with its triggers and every other generated object of its unit reading the
/// view, such a relation or such a column, to the end of the unit creating the
/// last relation or changing the last column. A held trigger that a later
/// statement up to there drops or creates again is left out, since that
/// statement replaces it. A generated view is
/// one a table's creation or a later reshape emits, named after the table
/// whose backing table carries `backing_suffix`. When a statement in between
/// names the table, the view `pass_through` builds for the table from the
/// columns it holds after a given unit stands in for it there, built again
/// after each column change, and is dropped before the moved statements.
/// Statements an earlier table moved into a unit stay where they landed,
/// reading the stand-in.
///
/// # Errors
///
/// Propagates a lookup failure and the failure of `pass_through`.
pub(crate) fn hold_forward_views(
    (sources, outline): (&[Statement], &Outline),
    translated: &mut [Vec<Statement>],
    backing_suffix: &str,
    mut pass_through: impl FnMut(usize, &CreateTable) -> Result<Vec<Statement>, Error>,
) -> Result<(), Error> {
    let suffix = backing_suffix.to_ascii_lowercase();
    let creations = creations(translated);
    let altering = altering_units(translated);
    let declarations = declarations(sources);
    let own_lengths: Vec<usize> = translated.iter().map(Vec::len).collect();
    let mut live = Live::default();
    let mut checkpoints = Checkpoints::new(outline);
    let mut naming = None;
    // Holding a view writes into later units, so each unit is reached by index.
    for index in 0..sources.len() {
        if let Some(returned) = checkpoints.returned(index) {
            live = returned;
        }
        for statement in &translated[index] {
            live.follow(statement);
        }
        checkpoints.keep(index, || live.clone());
        let lasts = |unit: usize| outline.lasts(unit, index);
        let windows = generated_views(&translated[index][..own_lengths[index]], &live, &suffix);
        // Later windows first, so the positions of the earlier ones hold.
        for (view, start, end) in windows.into_iter().rev() {
            let view_key = key(&view);
            let backing_key = format!("{view_key}{suffix}");
            let created_later =
                |names: &[String]| created_after(names, &live, &creations, index, lasts);
            let window = &translated[index][start..end];
            let relations: Vec<Vec<String>> = window.iter().map(relation_names).collect();
            let created = live.columns.get(&backing_key).cloned().unwrap_or_default();
            let later = |name: &str, now: &_| {
                column_changes(translated, &altering, index, name, now, lasts)
            };
            let changes = later(&backing_key, &created);
            let foreign = foreign_changes(later, window, &relations, &live, &view_key, &suffix);
            let forward = relations.iter().filter_map(|names| created_later(names)).max();
            let Some(ready) =
                forward.into_iter().chain(changes.units.last().copied()).chain(foreign.last).max()
            else {
                continue;
            };
            // A view the source declares may stand before a table of rows
            // delivered for it. It reads what the source created before it.
            let Some(declared) = declaration(&declarations, index, &view_key) else { continue };
            let naming = naming.get_or_insert_with(|| NamingUnits::of(translated));
            let mut emitted = core::mem::take(&mut translated[index]);
            let tail = emitted.split_off(end);
            let window = emitted.split_off(start);
            let stale = superseded_triggers(&window, &tail, |trigger| {
                naming.names_trigger_between(trigger, index, ready, lasts)
            });
            let (mut held, mut kept) = (Vec::new(), Vec::new());
            let mut view_position = None;
            for ((statement, names), stale) in window.into_iter().zip(relations).zip(stale) {
                if creates(&statement)
                    && (created_later(&names).is_some()
                        || names.contains(&view_key)
                        || belongs_to_view(&statement, &view_key)
                        || reads(&statement, &changes.read)
                        || reads(&statement, &foreign.read))
                {
                    view_position.get_or_insert(kept.len());
                    held.extend((!stale).then_some(statement));
                } else {
                    kept.push(statement);
                }
            }
            let names_view = |statement: &Statement| relation_names(statement).contains(&view_key);
            let stand_in = kept.iter().chain(&tail).any(names_view)
                || naming.names_between(&view_key, index, ready);
            if stand_in {
                let at = view_position.unwrap_or(kept.len());
                kept.splice(at..at, pass_through(index, declared)?);
                // SQLite refuses to drop a column a view names, so the stand-in
                // leaves before each change and comes back as the change leaves
                // the table.
                for &unit in &changes.units {
                    let drop = ast_builder::drop_view(view.clone(), false);
                    naming.join(unit, core::slice::from_ref(&drop));
                    translated[unit].insert(0, drop);
                    if unit != ready {
                        let rebuilt = pass_through(unit, declared)?;
                        naming.join(unit, &rebuilt);
                        translated[unit].extend(rebuilt);
                    }
                }
                if changes.units.last() != Some(&ready) {
                    let drop = ast_builder::drop_view(view, false);
                    naming.join(ready, core::slice::from_ref(&drop));
                    translated[ready].push(drop);
                }
            }
            emitted.extend(kept);
            emitted.extend(tail);
            translated[index] = emitted;
            naming.join(ready, &held);
            translated[ready].extend(held);
        }
    }
    if outline.undone().next().is_some() {
        stand_in_undone_changes(translated, outline, &suffix, |unit, view| {
            declaration(&declarations, unit, view)
                .map(|declared| pass_through(unit, declared))
                .transpose()
        })?;
    }
    Ok(())
}

/// A generated view the script holds.
#[derive(Clone)]
struct Standing {
    name: ObjectName,
    /// The unit creating it.
    unit: usize,
    /// Whether it stands in for the view a rollback brings back.
    stand_in: bool,
}

/// Replaces each generated view, from a unit changing the columns of its
/// backing table that a rollback undoes while the view stays, with the view
/// `pass_through` builds from the columns the table then holds.
///
/// # Errors
///
/// Propagates the failure of `pass_through`.
fn stand_in_undone_changes(
    translated: &mut [Vec<Statement>],
    outline: &Outline,
    suffix: &str,
    mut pass_through: impl FnMut(usize, &str) -> Result<Option<Vec<Statement>>, Error>,
) -> Result<(), Error> {
    let mut state = (Live::default(), BTreeMap::<String, Standing>::new());
    let mut checkpoints = Checkpoints::new(outline);
    for (unit, statements) in translated.iter_mut().enumerate() {
        if let Some(returned) = checkpoints.returned(unit) {
            state = returned;
        }
        let (live, standing) = &mut state;
        let alters =
            statements.iter().any(|statement| matches!(statement, Statement::AlterTable(_)));
        let before = (alters && outline.undone_by(unit).is_some()).then(|| live.columns.clone());
        for statement in &*statements {
            live.follow(statement);
            match statement {
                Statement::CreateView(view) => {
                    let name = key(&view.name);
                    if live.relations.contains(&format!("{name}{suffix}")) {
                        let created = Standing { name: view.name.clone(), unit, stand_in: false };
                        standing.insert(name, created);
                    }
                }
                Statement::Drop { object_type: ObjectType::View, names, .. } => {
                    for name in names {
                        standing.remove(&key(name));
                    }
                }
                _ => {}
            }
        }
        if let Some(before) = before {
            for (view_key, view) in standing.iter_mut() {
                let backing = format!("{view_key}{suffix}");
                if view.unit == unit
                    || (!view.stand_in && outline.lasts(unit, view.unit))
                    || before.get(&backing) == live.columns.get(&backing)
                {
                    continue;
                }
                let Some(rebuilt) = pass_through(unit, view_key)? else { continue };
                statements.insert(0, ast_builder::drop_view(view.name.clone(), false));
                statements.extend(rebuilt);
                (view.unit, view.stand_in) = (unit, true);
            }
        }
        checkpoints.keep(unit, || state.clone());
    }
    Ok(())
}

/// Whether a later statement drops or creates again the trigger each of
/// `window` creates, among the rest of `window`, `tail` and the later units
/// `named_later` says name a trigger, which then replaces it.
fn superseded_triggers(
    window: &[Statement],
    tail: &[Statement],
    named_later: impl Fn(&TriggerKey) -> bool,
) -> Vec<bool> {
    let mut named: BTreeSet<TriggerKey> = tail.iter().filter_map(trigger_name).collect();
    let mut superseded = vec![false; window.len()];
    for (position, statement) in window.iter().enumerate().rev() {
        let Some(name) = trigger_name(statement) else { continue };
        superseded[position] = matches!(statement, Statement::CreateTrigger(_))
            && (named.contains(&name) || named_later(&name));
        named.insert(name);
    }
    superseded
}

/// The name SQLite files the trigger `statement` creates or drops under.
fn trigger_name(statement: &Statement) -> Option<TriggerKey> {
    match statement {
        Statement::CreateTrigger(create) => Some(trigger_key(&create.name)),
        Statement::DropTrigger(drop) => Some(trigger_key(&drop.trigger_name)),
        _ => None,
    }
}

/// The units naming each relation, as [`relation_names`] reads the names of
/// their statements, and the units creating or dropping each trigger, kept in
/// step as statements join a unit. A unit whose statements move out stays
/// recorded under what they named, since a query only asks about the units
/// after the one moving them.
struct NamingUnits {
    relations: BTreeMap<String, BTreeSet<usize>>,
    triggers: BTreeMap<TriggerKey, BTreeSet<usize>>,
}

impl NamingUnits {
    /// The units of `translated` naming each relation and each trigger.
    fn of(translated: &[Vec<Statement>]) -> Self {
        let mut naming = Self { relations: BTreeMap::new(), triggers: BTreeMap::new() };
        for (unit, statements) in translated.iter().enumerate() {
            naming.join(unit, statements);
        }
        naming
    }

    /// Whether a unit after `after` and up to `through` names `relation`.
    fn names_between(&self, relation: &str, after: usize, through: usize) -> bool {
        self.relations
            .get(relation)
            .is_some_and(|units| units.range(after + 1..=through).next().is_some())
    }

    /// Whether a unit after `after` and up to `through` that `lasts` creates
    /// or drops the trigger SQLite files under `trigger`.
    fn names_trigger_between(
        &self,
        trigger: &TriggerKey,
        after: usize,
        through: usize,
        lasts: impl Fn(usize) -> bool,
    ) -> bool {
        self.triggers
            .get(trigger)
            .is_some_and(|units| units.range(after + 1..=through).any(|unit| lasts(*unit)))
    }

    /// Records that `statements` join unit `unit`.
    fn join(&mut self, unit: usize, statements: &[Statement]) {
        for name in statements.iter().flat_map(relation_names) {
            self.relations.entry(name).or_default().insert(unit);
        }
        for name in statements.iter().filter_map(trigger_name) {
            self.triggers.entry(name).or_default().insert(unit);
        }
    }
}

/// Each generated view `emitted` creates, a view whose backing table, named
/// with `suffix`, `live` holds, with the positions in `emitted` of the view
/// and of the next generated view or the end, between which its triggers and
/// guards follow it.
fn generated_views(
    emitted: &[Statement],
    live: &Live,
    suffix: &str,
) -> Vec<(ObjectName, usize, usize)> {
    let views: Vec<(usize, &ObjectName)> = emitted
        .iter()
        .enumerate()
        .filter_map(|(position, statement)| {
            match statement {
                Statement::CreateView(view)
                    if live.relations.contains(&format!("{}{suffix}", key(&view.name))) =>
                {
                    Some((position, &view.name))
                }
                _ => None,
            }
        })
        .collect();
    let ends = views.iter().skip(1).map(|(position, _)| *position).chain([emitted.len()]);
    views.iter().zip(ends).map(|((start, view), end)| ((*view).clone(), *start, end)).collect()
}

/// Each `CREATE TABLE` of `sources`, by the name SQLite files the table
/// under, with its position, in source order.
fn declarations(sources: &[Statement]) -> BTreeMap<String, Vec<(usize, &CreateTable)>> {
    let mut declarations: BTreeMap<String, Vec<(usize, &CreateTable)>> = BTreeMap::new();
    for (position, source) in sources.iter().enumerate() {
        if let Statement::CreateTable(create) = source {
            declarations.entry(key(&create.name)).or_default().push((position, create));
        }
    }
    declarations
}

/// The declaration of the table SQLite files under `table`, the last of
/// `declarations` creating it at or before `index`.
fn declaration<'a>(
    declarations: &BTreeMap<String, Vec<(usize, &'a CreateTable)>>,
    index: usize,
    table: &str,
) -> Option<&'a CreateTable> {
    declarations
        .get(table)
        .and_then(|declared| {
            declared[..declared.partition_point(|(position, _)| *position <= index)].last()
        })
        .map(|(_, create)| *create)
}

/// The latest, over the `names` that `live` lacks, of the first unit after
/// `index` that `lasts` creating each, as `creations` records the units
/// creating each relation.
fn created_after(
    names: &[String],
    live: &Live,
    creations: &BTreeMap<String, Vec<usize>>,
    index: usize,
    lasts: impl Fn(usize) -> bool,
) -> Option<usize> {
    names
        .iter()
        .filter(|name| !live.relations.contains(*name))
        .filter_map(|name| {
            creations.get(name)?.iter().copied().find(|unit| *unit > index && lasts(*unit))
        })
        .max()
}

/// The units of `translated` holding a statement that drops a table or alters
/// one, by the name SQLite files the table under, in order.
fn altering_units(translated: &[Vec<Statement>]) -> BTreeMap<String, Vec<usize>> {
    let mut altering: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (unit, statements) in translated.iter().enumerate() {
        for statement in statements {
            let names: &[ObjectName] = match statement {
                Statement::Drop { object_type: ObjectType::Table, names, .. } => names,
                Statement::AlterTable(alter) => core::slice::from_ref(&alter.name),
                _ => continue,
            };
            for name in names {
                let units = altering.entry(key(name)).or_default();
                if units.last() != Some(&unit) {
                    units.push(unit);
                }
            }
        }
    }
    altering
}

/// Whether `statement` creates an object of the schema.
fn creates(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::CreateView(_)
            | Statement::CreateTrigger(_)
            | Statement::CreateIndex(_)
            | Statement::CreateTable(_)
            | Statement::CreateVirtualTable { .. }
    )
}

/// The statements after a table's creation that change its backing table's
/// columns, during which the generated view disagrees with it.
struct ColumnChanges {
    /// The units holding such a change, in order.
    units: Vec<usize>,
    /// The columns, keyed as SQLite folds names, the generated view holds and
    /// the creation of the backing table lacks.
    read: BTreeSet<String>,
}

/// The units of `translated` after `index` changing the columns of the
/// backing table `backing_key`, which holds `created` once unit `index` has
/// run, up to the end of `translated` or the unit dropping the backing table
/// without building it again. A unit building it again, as a rebuild does,
/// leaves it with the columns of the new table. A unit changing them leaves
/// the backing table or finds it with columns other than those the view
/// holds, so the view disagrees with it there. `altering` names the units
/// that can change a table, as [`altering_units`] finds them, of which those
/// that `lasts` count.
fn column_changes(
    translated: &[Vec<Statement>],
    altering: &BTreeMap<String, Vec<usize>>,
    index: usize,
    backing_key: &str,
    created: &BTreeSet<String>,
    lasts: impl Fn(usize) -> bool,
) -> ColumnChanges {
    let mut columns = created.clone();
    let mut units = Vec::new();
    let candidates = altering.get(backing_key).map_or(&[][..], Vec::as_slice);
    let first = candidates.partition_point(|unit| *unit <= index);
    for &unit in candidates[first..].iter().filter(|unit| lasts(**unit)) {
        let mut table = Live {
            relations: BTreeSet::new(),
            columns: BTreeMap::from([(backing_key.to_owned(), columns.clone())]),
        };
        for statement in &translated[unit] {
            table.follow(statement);
        }
        let Some(after) = table.columns.remove(backing_key) else { break };
        if after != columns {
            units.push(unit);
            columns = after;
        }
    }
    ColumnChanges { units, read: columns.difference(created).cloned().collect() }
}

/// The columns other relations gain after a view's position that the view's
/// generated objects read.
struct ForeignChanges {
    /// The last unit changing the columns of such a relation.
    last: Option<usize>,
    /// The gained columns the objects read, keyed as SQLite folds names.
    read: BTreeSet<String>,
}

/// The columns that the relations `window` reads, other than `table` and its
/// backing table, gain later, in the relation or in its backing table named
/// with `suffix`, counting only the relations whose gained columns `window`
/// reads. `later` finds the later changes to a stored relation from the
/// columns it holds now, `relations` holds the relations each statement of
/// `window` names, and `live` what the script holds now.
fn foreign_changes(
    later: impl Fn(&str, &BTreeSet<String>) -> ColumnChanges,
    window: &[Statement],
    relations: &[Vec<String>],
    live: &Live,
    table: &str,
    suffix: &str,
) -> ForeignChanges {
    let backing = format!("{table}{suffix}");
    let others: BTreeSet<&str> = relations
        .iter()
        .flatten()
        .map(String::as_str)
        .filter(|name| *name != table && *name != backing)
        .collect();
    let mut foreign = ForeignChanges { last: None, read: BTreeSet::new() };
    for stored in others.into_iter().flat_map(|name| [name.to_owned(), format!("{name}{suffix}")]) {
        let current = live.columns.get(&stored).cloned().unwrap_or_default();
        let changes = later(&stored, &current);
        if !changes.read.is_empty()
            && window.iter().any(|statement| reads(statement, &changes.read))
        {
            foreign.last = foreign.last.max(changes.units.last().copied());
            foreign.read.extend(changes.read);
        }
    }
    foreign
}

/// Applies `operation` to `columns`, keyed as SQLite folds names.
fn change(columns: &mut BTreeSet<String>, operation: &AlterTableOperation) {
    match operation {
        AlterTableOperation::AddColumn { column_def, .. } => {
            columns.insert(column_def.name.value.to_ascii_lowercase());
        }
        AlterTableOperation::DropColumn { column_names, .. } => {
            for column in column_names {
                columns.remove(&column.value.to_ascii_lowercase());
            }
        }
        AlterTableOperation::RenameColumn { old_column_name, new_column_name } => {
            columns.remove(&old_column_name.value.to_ascii_lowercase());
            columns.insert(new_column_name.value.to_ascii_lowercase());
        }
        _ => {}
    }
}

/// Whether `statement` names one of `columns`, keyed as SQLite folds names,
/// alone or as the last part of a qualified name.
fn reads(statement: &Statement, columns: &BTreeSet<String>) -> bool {
    walk_expressions(statement, |expression| {
        let column = match expression {
            Expr::Identifier(ident) => Some(ident),
            Expr::CompoundIdentifier(parts) => parts.last(),
            _ => None,
        };
        if column.is_some_and(|column| columns.contains(&column.value.to_ascii_lowercase())) {
            core::ops::ControlFlow::Break(())
        } else {
            core::ops::ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The units creating each relation, in order, keyed as SQLite folds names.
fn creations(translated: &[Vec<Statement>]) -> BTreeMap<String, Vec<usize>> {
    let mut creations: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (unit, statements) in translated.iter().enumerate() {
        for name in statements.iter().flat_map(created_names) {
            let units = creations.entry(key(name)).or_default();
            if units.last() != Some(&unit) {
                units.push(unit);
            }
        }
    }
    creations
}

/// The relations the script holds at a point, with the columns of each
/// table, keyed as SQLite folds names.
#[derive(Clone, Default)]
struct Live {
    relations: BTreeSet<String>,
    columns: BTreeMap<String, BTreeSet<String>>,
}

impl Live {
    /// Moves to what the script holds after `statement`.
    fn follow(&mut self, statement: &Statement) {
        match statement {
            Statement::Drop {
                object_type: ObjectType::Table | ObjectType::View, names, ..
            } => {
                for name in names {
                    self.relations.remove(&key(name));
                    self.columns.remove(&key(name));
                }
            }
            Statement::AlterTable(alter) => {
                let mut table = key(&alter.name);
                for operation in &alter.operations {
                    if let AlterTableOperation::RenameTable {
                        table_name: RenameTableNameKind::As(to) | RenameTableNameKind::To(to),
                    } = operation
                    {
                        let to = key(to);
                        self.relations.remove(&table);
                        if let Some(columns) = self.columns.remove(&table) {
                            self.columns.insert(to.clone(), columns);
                        }
                        table = to;
                    } else if let Some(columns) = self.columns.get_mut(&table) {
                        change(columns, operation);
                    }
                }
            }
            Statement::CreateTable(create) => {
                let columns =
                    create.columns.iter().map(|column| column.name.value.to_ascii_lowercase());
                self.columns.insert(key(&create.name), columns.collect());
            }
            _ => {}
        }
        self.relations.extend(created_names(statement).map(key));
    }
}

/// The relations `statement` brings into existence under a new name.
fn created_names(statement: &Statement) -> impl Iterator<Item = &ObjectName> {
    let created = match statement {
        Statement::CreateTable(create) => Some(&create.name),
        Statement::CreateView(view) => Some(&view.name),
        Statement::CreateVirtualTable { name, .. } => Some(name),
        _ => None,
    };
    let operations = match statement {
        Statement::AlterTable(alter) => alter.operations.as_slice(),
        _ => &[],
    };
    created.into_iter().chain(operations.iter().filter_map(|operation| {
        match operation {
            AlterTableOperation::RenameTable {
                table_name: RenameTableNameKind::As(to) | RenameTableNameKind::To(to),
            } => Some(to),
            _ => None,
        }
    }))
}

/// Whether `statement` creates the view SQLite files under `view` or a trigger
/// on it, which the pass-through view's own triggers stand in for.
fn belongs_to_view(statement: &Statement, view: &str) -> bool {
    match statement {
        Statement::CreateView(created) => key(&created.name) == view,
        Statement::CreateTrigger(trigger) => key(&trigger.table_name) == view,
        _ => false,
    }
}

/// The name SQLite files `name` under.
pub(super) fn key(name: &ObjectName) -> String {
    last_ident_value_or_display(name).to_ascii_lowercase()
}

/// Whether a trigger is named in `temp`, and the name SQLite files it under
/// there.
pub(super) type TriggerKey = (bool, String);

/// The key of the trigger an emitted statement calls `name`.
pub(super) fn trigger_key(name: &ObjectName) -> TriggerKey {
    let temporary = name.0.len() > 1
        && name.0[0].as_ident().is_some_and(|schema| schema.value.eq_ignore_ascii_case("temp"));
    (temporary, key(name))
}
