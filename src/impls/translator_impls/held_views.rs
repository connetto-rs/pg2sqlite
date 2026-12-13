//! Holds back a table's generated view while it reads a relation the batch
//! creates later, or the columns a later statement of the table's epoch adds,
//! drops or renames.
//!
//! The view standing for a table under row-level security, and the guards
//! around it, carry the policies and columns the table holds at the end of its
//! epoch from the table's own position, or from the start of a later epoch
//! whose reshape changes them. A policy may read a table the source creates
//! after that, and a column may be added, dropped or renamed after it,
//! which PostgreSQL runs, since the policy and the column only change once
//! that statement runs. SQLite resolves a view's names whenever a statement
//! runs through it, and every `ALTER TABLE` that renames or drops resolves
//! every view and trigger of the schema, so a view naming a missing table or
//! column breaks the statements in between. The view and its guards wait for
//! the last relation and column change they need, and a statement in between
//! that names the table reads and writes it through a pass-through view, as
//! PostgreSQL's table owner does before a policy binds it. The pass-through
//! view holds the columns of the table as each column change leaves them.

use alloc::collections::{BTreeMap, BTreeSet};

use sql_traits::{
    structs::ParserDB,
    traits::{DatabaseLike, TableLike, ViewLike},
    utils::walk::walk_expressions,
};
use sqlparser::ast::{
    AlterTableOperation, CreateTable, Expr, ObjectName, ObjectType, RenameTableNameKind, Statement,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder, object_name::last_ident_value_or_display, scoped_relations::relation_names,
    },
};

/// Moves every generated view that reads a relation the script does not hold
/// at that point but creates later, that reads a column another relation
/// gains later in the epoch, or that disagrees with its backing table on the
/// columns until a later statement of the epoch adds, drops or renames one,
/// with its triggers and every other generated object of its unit reading the
/// view, such a relation or such a column, to the end of the unit creating the
/// last relation or changing the last column. A held trigger that a later
/// statement up to there drops or creates again is left out, since that
/// statement replaces it. A generated view is
/// one a table's creation or a later reshape emits, named after the table
/// whose backing table carries `backing_suffix`. When a statement in between
/// names the table, the view `pass_through` builds for the table from the
/// columns it holds after a given statement of the epoch a given unit starts
/// stands in for it there, built again after each column change, and is
/// dropped before the moved statements. Statements an earlier table moved
/// into a unit stay where they landed, reading the stand-in. `epoch_end`
/// gives the end of the epoch holding a statement, and `shape_start` the
/// first statement of the epoch whose shape a unit leaves the replica in.
/// A trigger that a later unit drops before the moved statements land is
/// not moved, since that unit drops it and emits what stands in its place.
///
/// Answers, for each unit, whether this moved statements out of it or into it.
///
/// # Errors
///
/// Propagates a lookup failure and the failure of `pass_through`.
pub(crate) fn hold_forward_views(
    sources: &[Statement],
    translated: &mut [Vec<Statement>],
    initial_schema: Option<&ParserDB>,
    backing_suffix: &str,
    epoch_end: impl Fn(usize) -> usize,
    shape_start: impl Fn(usize) -> usize,
    mut pass_through: impl FnMut(usize, usize, &CreateTable) -> Result<Vec<Statement>, Error>,
) -> Result<Vec<bool>, Error> {
    let suffix = backing_suffix.to_ascii_lowercase();
    let creations = creations(translated);
    let altering = altering_units(translated);
    let trigger_drops = trigger_drops(translated);
    let declarations = declarations(sources);
    let own_lengths: Vec<usize> = translated.iter().map(Vec::len).collect();
    let mut live = Live::seeded(initial_schema, &suffix)?;
    let mut moved = vec![false; translated.len()];
    let mut naming = None;
    // Holding a view writes into later units, so each unit is reached by index.
    for index in 0..sources.len() {
        for statement in &translated[index] {
            live.follow(statement);
        }
        let shape = shape_start(index);
        if shape >= translated.len() {
            continue;
        }
        let windows = generated_views(&translated[index][..own_lengths[index]], &live, &suffix);
        // Later windows first, so the positions of the earlier ones hold.
        for (view, start, end) in windows.into_iter().rev() {
            let view_key = key(&view);
            let backing_key = format!("{view_key}{suffix}");
            let created_later = |names: &[String]| created_after(names, &live, &creations, index);
            let window = &translated[index][start..end];
            let relations: Vec<Vec<String>> = window.iter().map(relation_names).collect();
            let epoch = &translated[..epoch_end(shape)];
            let created = live.columns.get(&backing_key).cloned().unwrap_or_default();
            let later = |name: &str, now: &_| column_changes(epoch, &altering, index, name, now);
            let changes = later(&backing_key, &created);
            let foreign = foreign_changes(later, window, &relations, &live, &view_key, &suffix);
            let forward = relations.iter().filter_map(|names| created_later(names)).max();
            let Some(ready) =
                forward.into_iter().chain(changes.units.last().copied()).chain(foreign.last).max()
            else {
                continue;
            };
            let declared = declaration(&declarations, index, initial_schema, &view_key)
                .expect("a generated view stands for a declared table");
            let naming = naming.get_or_insert_with(|| NamingUnits::of(translated));
            let mut emitted = core::mem::take(&mut translated[index]);
            let tail = emitted.split_off(end);
            let window = emitted.split_off(start);
            let stale = superseded_triggers(&window, &tail, |trigger| {
                naming.names_trigger_between(trigger, index, ready)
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
            held.retain(|statement| !superseded(statement, &trigger_drops, index, ready));
            let names_view = |statement: &Statement| relation_names(statement).contains(&view_key);
            let stand_in = kept.iter().chain(&tail).any(names_view)
                || naming.names_between(&view_key, index, ready);
            if stand_in {
                let at = view_position.unwrap_or(kept.len());
                kept.splice(at..at, pass_through(shape, shape, declared)?);
                // SQLite refuses to drop a column a view names, so the stand-in
                // leaves before each change and comes back as the change leaves
                // the table.
                for &unit in &changes.units {
                    let drop = ast_builder::drop_view(view.clone(), false);
                    naming.join(unit, core::slice::from_ref(&drop));
                    translated[unit].insert(0, drop);
                    if unit != ready {
                        let rebuilt = pass_through(shape, unit, declared)?;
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
            moved[index] = true;
            moved[ready] = true;
            for &unit in &changes.units {
                moved[unit] |= stand_in;
            }
        }
    }
    Ok(moved)
}

/// Whether a later statement drops or creates again the trigger each of
/// `window` creates, among the rest of `window`, `tail` and the later units
/// `named_later` says name a trigger, which then replaces it.
fn superseded_triggers(
    window: &[Statement],
    tail: &[Statement],
    named_later: impl Fn(&str) -> bool,
) -> Vec<bool> {
    let mut named: BTreeSet<String> = tail.iter().filter_map(trigger_name).collect();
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
fn trigger_name(statement: &Statement) -> Option<String> {
    match statement {
        Statement::CreateTrigger(create) => Some(key(&create.name)),
        Statement::DropTrigger(drop) => Some(key(&drop.trigger_name)),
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
    triggers: BTreeMap<String, BTreeSet<usize>>,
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
        Self::between(&self.relations, relation, after, through)
    }

    /// Whether a unit after `after` and up to `through` creates or drops the
    /// trigger SQLite files under `trigger`.
    fn names_trigger_between(&self, trigger: &str, after: usize, through: usize) -> bool {
        Self::between(&self.triggers, trigger, after, through)
    }

    /// Whether `units` records a unit after `after` and up to `through` under
    /// `name`.
    fn between(
        units: &BTreeMap<String, BTreeSet<usize>>,
        name: &str,
        after: usize,
        through: usize,
    ) -> bool {
        units.get(name).is_some_and(|units| units.range(after + 1..=through).next().is_some())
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
/// `declarations` creating it at or before `index` or else the one
/// `initial_schema` holds.
fn declaration<'a>(
    declarations: &BTreeMap<String, Vec<(usize, &'a CreateTable)>>,
    index: usize,
    initial_schema: Option<&'a ParserDB>,
    table: &str,
) -> Option<&'a CreateTable> {
    declarations
        .get(table)
        .and_then(|declared| {
            declared[..declared.partition_point(|(position, _)| *position <= index)].last()
        })
        .map(|(_, create)| *create)
        .or_else(|| initial_schema?.tables().find(|create| key(&create.name) == table))
}

/// The latest, over the `names` that `live` lacks, of the first unit after
/// `index` creating each, as `creations` records the units creating each
/// relation.
fn created_after(
    names: &[String],
    live: &Live,
    creations: &BTreeMap<String, Vec<usize>>,
    index: usize,
) -> Option<usize> {
    names
        .iter()
        .filter(|name| !live.relations.contains(*name))
        .filter_map(|name| creations.get(name)?.iter().copied().find(|unit| *unit > index))
        .max()
}

/// The units of `translated` holding a statement that drops a trigger, by the
/// name SQLite files the trigger under, in order.
fn trigger_drops(translated: &[Vec<Statement>]) -> BTreeMap<String, Vec<usize>> {
    let mut drops: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (unit, statements) in translated.iter().enumerate() {
        for statement in statements {
            if let Statement::DropTrigger(drop) = statement {
                let units = drops.entry(key(&drop.trigger_name)).or_default();
                if units.last() != Some(&unit) {
                    units.push(unit);
                }
            }
        }
    }
    drops
}

/// Whether `statement` creates a trigger that a unit after `index` and up to
/// `ready` drops, as `drops` records the units dropping each trigger.
fn superseded(
    statement: &Statement,
    drops: &BTreeMap<String, Vec<usize>>,
    index: usize,
    ready: usize,
) -> bool {
    let Statement::CreateTrigger(trigger) = statement else { return false };
    let units = drops.get(&key(&trigger.name)).map_or(&[][..], Vec::as_slice);
    units.get(units.partition_point(|unit| *unit <= index)).is_some_and(|unit| *unit <= ready)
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

/// The relations of `initial_schema`, keyed as SQLite folds names.
fn initial_relations(initial_schema: Option<&ParserDB>) -> BTreeSet<String> {
    let Some(schema) = initial_schema else { return BTreeSet::new() };
    let tables = schema.tables().map(|table| table.stored_table_name());
    let views = schema.views().map(|view| view.stored_view_name());
    tables.chain(views).map(|name| name.to_ascii_lowercase()).collect()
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
/// run, up to the end of `translated` or the unit dropping the backing table,
/// where the columns end as the generated view holds them. A unit changing
/// them leaves the backing table or finds it with columns other than those,
/// so the view disagrees with it there. `altering` names the units that can
/// change a table, as [`altering_units`] finds them.
fn column_changes(
    translated: &[Vec<Statement>],
    altering: &BTreeMap<String, Vec<usize>>,
    index: usize,
    backing_key: &str,
    created: &BTreeSet<String>,
) -> ColumnChanges {
    let mut columns = created.clone();
    let mut units = Vec::new();
    let candidates = altering.get(backing_key).map_or(&[][..], Vec::as_slice);
    let first = candidates.partition_point(|unit| *unit <= index);
    'units: for &unit in candidates[first..].iter().take_while(|unit| **unit < translated.len()) {
        let before = columns.clone();
        for statement in &translated[unit] {
            match statement {
                Statement::Drop { object_type: ObjectType::Table, names, .. }
                    if names.iter().any(|name| key(name) == backing_key) =>
                {
                    break 'units;
                }
                Statement::AlterTable(alter) if key(&alter.name) == backing_key => {
                    alter.operations.iter().for_each(|operation| change(&mut columns, operation));
                }
                _ => {}
            }
        }
        if columns != before {
            units.push(unit);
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
struct Live {
    relations: BTreeSet<String>,
    columns: BTreeMap<String, BTreeSet<String>>,
}

impl Live {
    /// What `initial_schema` holds, each table under row-level security with
    /// its backing table, named with `suffix`.
    fn seeded(initial_schema: Option<&ParserDB>, suffix: &str) -> Result<Self, Error> {
        let mut live =
            Self { relations: initial_relations(initial_schema), columns: BTreeMap::new() };
        let Some(schema) = initial_schema else { return Ok(live) };
        for table in schema.tables() {
            let columns: BTreeSet<String> =
                table.columns.iter().map(|column| column.name.value.to_ascii_lowercase()).collect();
            let name = table.stored_table_name().to_ascii_lowercase();
            if table.has_row_level_security(schema)? {
                let backing = format!("{name}{}", suffix.to_ascii_lowercase());
                live.relations.insert(backing.clone());
                live.columns.insert(backing, columns.clone());
            }
            live.columns.insert(name, columns);
        }
        Ok(live)
    }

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
fn key(name: &ObjectName) -> String {
    last_ident_value_or_display(name).to_ascii_lowercase()
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use std::time::{Duration, Instant};

    use sqlparser::{ast::Statement, dialect::SQLiteDialect, parser::Parser};

    use super::hold_forward_views;

    fn parsed(sql: &str) -> Vec<Statement> {
        Parser::parse_sql(&SQLiteDialect {}, sql).expect("the statements parse")
    }

    /// The time `hold_forward_views` takes on `tables` tables under row-level
    /// security, each holding its generated view until a column the batch
    /// adds to its backing table after every table is created.
    fn holding_time(tables: usize) -> Duration {
        let mut sources = Vec::new();
        let mut translated = Vec::new();
        for index in 0..tables {
            sources.extend(parsed(&format!("CREATE TABLE t_{index} (id INTEGER, owner TEXT)")));
            translated.push(parsed(&format!(
                "CREATE TABLE t_{index}_rls (id INTEGER, owner TEXT); \
                 CREATE VIEW t_{index} AS SELECT id, owner FROM t_{index}_rls"
            )));
        }
        for index in 0..tables {
            sources.extend(parsed(&format!("ALTER TABLE t_{index} ADD COLUMN note TEXT")));
            translated.push(parsed(&format!("ALTER TABLE t_{index}_rls ADD COLUMN note TEXT")));
        }
        let units = translated.len();
        let start = Instant::now();
        let moved = hold_forward_views(
            &sources,
            &mut translated,
            None,
            "_rls",
            |_| units,
            |index| index,
            |_, _, _| Ok(Vec::new()),
        )
        .expect("the views are held");
        let elapsed = start.elapsed();
        assert!(moved[..tables].iter().all(|moved| *moved), "every view waits for its column");
        elapsed
    }

    #[test]
    fn holding_views_takes_time_about_linear_in_the_tables() {
        let small = (0..5).map(|_| holding_time(500)).min().unwrap();
        let large = (0..5).map(|_| holding_time(2000)).min().unwrap();
        let ratio = large.as_secs_f64() / small.as_secs_f64();
        eprintln!("500 tables {small:?}, 2000 tables {large:?}, ratio {ratio:.1}");
        assert!(ratio < 10.0, "four times the tables took {ratio:.1} times as long");
    }
}
