//! Leaves out of the script each trigger it drops before a statement could
//! fire it.
//!
//! A trigger is emitted again, after a drop, at every statement changing its
//! translation. Between two statements that may fire it, only the last
//! version is ever seen. The view and triggers running an oversized trigger's
//! steps ([`super::trigger_steps`]) belong to its version.

use alloc::collections::{BTreeMap, BTreeSet};

use sqlparser::ast::{
    AlterTableOperation, ColumnDef, ColumnOption, ForeignKeyConstraint, ObjectName, ObjectType,
    Statement, TableConstraint,
};

use super::{
    held_views::{TriggerKey, key, trigger_key},
    hidden_referenced_rows::writes_rows,
    overlay::is_steps_copy,
    plpgsql::written_relations,
    trigger_steps::is_steps_view,
};
use crate::history::placement::is_transaction_control;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Removes from `translated`, the statements each of `sources` emits, every
/// `CREATE TRIGGER` a later `DROP TRIGGER` takes back before a statement that
/// may fire the trigger, with that drop, and the same for the views its steps
/// fire on.
///
/// A transaction boundary keeps the triggers created before it, since undoing
/// the transaction undoes the drop.
pub(crate) fn leave_out(sources: &[Statement], translated: &mut [Vec<Statement>]) {
    let mut versions = Versions::default();
    let mut left_out = BTreeSet::new();
    for (unit, (source, statements)) in sources.iter().zip(&*translated).enumerate() {
        if is_transaction_control(source) {
            versions.fire_all();
        }
        for (position, statement) in statements.iter().enumerate() {
            left_out.extend(versions.apply(statement, (unit, position)));
        }
    }
    for (unit, statements) in translated.iter_mut().enumerate() {
        if left_out.range((unit, 0)..(unit + 1, 0)).next().is_none() {
            continue;
        }
        let mut position = 0;
        statements.retain(|_| {
            position += 1;
            !left_out.contains(&(unit, position - 1))
        });
    }
}

/// The unit a statement belongs to and its position there.
type At = (usize, usize);

/// A trigger in force.
struct Version {
    /// Where it is created, `None` once a statement may have fired it.
    unfired: Option<At>,
    /// The tables and views its body writes.
    writes: Vec<String>,
}

/// The triggers in force and what leads a write to them, every name folded as
/// SQLite compares it.
#[derive(Default)]
struct Versions {
    /// The triggers on each table or view, by name.
    on: BTreeMap<String, BTreeMap<TriggerKey, Version>>,
    /// The table or view each trigger is on.
    owners: BTreeMap<TriggerKey, String>,
    /// The tables whose rows a foreign key action writes when a row of the
    /// table they reference changes.
    referencing: BTreeMap<String, Vec<String>>,
    /// Where each view steps fire on is created, `None` for one the script has
    /// dropped. A view in neither state may exist.
    steps: BTreeMap<String, Option<At>>,
    /// The tables a write reached since the last trigger or foreign key was
    /// added, whose triggers may all have fired.
    reached: BTreeSet<String>,
}

impl Versions {
    /// Applies `statement`, emitted at `at`, and answers the statements to
    /// leave out, itself and those creating what it drops when nothing could
    /// fire it.
    fn apply(&mut self, statement: &Statement, at: At) -> Vec<At> {
        match statement {
            Statement::CreateTrigger(create) => {
                let (name, owner) = (trigger_key(&create.name), key(&create.table_name));
                let version = Version { unfired: Some(at), writes: written(statement) };
                self.on.entry(owner.clone()).or_default().insert(name.clone(), version);
                self.owners.insert(name, owner);
                self.reached.clear();
            }
            Statement::DropTrigger(drop) => {
                let name = trigger_key(&drop.trigger_name);
                let created = self
                    .owners
                    .remove(&name)
                    .and_then(|owner| self.on.get_mut(&owner)?.remove(&name)?.unfired);
                return created.map_or_else(Vec::new, |created| vec![created, at]);
            }
            Statement::CreateView(view)
                if is_steps_view(&view.name) || is_steps_copy(&view.name) =>
            {
                self.steps.insert(key(&view.name), Some(at));
            }
            Statement::Drop { object_type: ObjectType::View, names, .. }
                if let [view] = names.as_slice()
                    && (is_steps_view(view) || is_steps_copy(view)) =>
            {
                return self.drop_steps(key(view), at);
            }
            Statement::CreateTable(create) => {
                self.reference(&create.name, &create.columns, &create.constraints);
            }
            Statement::AlterTable(alter) => {
                for operation in &alter.operations {
                    if let AlterTableOperation::AddColumn { column_def, .. } = operation {
                        self.reference(&alter.name, core::slice::from_ref(column_def), &[]);
                    }
                }
            }
            Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Query(_) => self.write(written(statement)),
            // Its rows are deleted, which runs the actions of the keys into it.
            Statement::Drop { object_type: ObjectType::Table, names, .. } => {
                self.write(names.iter().map(key).collect());
            }
            Statement::CreateView(_)
            | Statement::CreateIndex(_)
            | Statement::CreateVirtualTable { .. }
            | Statement::Drop { object_type: ObjectType::View | ObjectType::Index, .. } => {}
            _ => self.fire_all(),
        }
        Vec::new()
    }

    /// Applies the drop, emitted at `at`, of the view `view` steps fire on,
    /// and answers the statements to leave out as [`Self::apply`] does.
    fn drop_steps(&mut self, view: String, at: At) -> Vec<At> {
        let steps = self.on.remove(&view).unwrap_or_default();
        for step in steps.keys() {
            self.owners.remove(step);
        }
        match self.steps.insert(view, None) {
            Some(Some(created)) => {
                steps
                    .values()
                    .map(|step| step.unfired)
                    .chain([Some(created), Some(at)])
                    .collect::<Option<_>>()
                    .unwrap_or_default()
            }
            Some(None) => vec![at],
            None => Vec::new(),
        }
    }

    /// Records the foreign keys of `table` among `columns` and `constraints`
    /// whose action writes its rows.
    fn reference(
        &mut self,
        table: &ObjectName,
        columns: &[ColumnDef],
        constraints: &[TableConstraint],
    ) {
        let of_columns = columns.iter().flat_map(|column| &column.options).filter_map(|option| {
            match &option.option {
                ColumnOption::ForeignKey(foreign_key) => Some(foreign_key),
                _ => None,
            }
        });
        let of_table = constraints.iter().filter_map(|constraint| {
            match constraint {
                TableConstraint::ForeignKey(foreign_key) => Some(foreign_key),
                _ => None,
            }
        });
        for ForeignKeyConstraint { foreign_table, on_delete, on_update, .. } in
            of_columns.chain(of_table)
        {
            if [on_delete, on_update].into_iter().flatten().any(|action| writes_rows(*action)) {
                self.referencing.entry(key(foreign_table)).or_default().push(key(table));
                self.reached.clear();
            }
        }
    }

    /// Records that every trigger a write to `tables` leads to may have fired.
    fn write(&mut self, mut tables: Vec<String>) {
        while let Some(table) = tables.pop() {
            if self.reached.contains(&table) {
                continue;
            }
            tables.extend(self.referencing.get(&table).into_iter().flatten().cloned());
            for version in self.on.get_mut(&table).into_iter().flat_map(BTreeMap::values_mut) {
                version.unfired = None;
                tables.extend(version.writes.iter().cloned());
            }
            self.reached.insert(table);
        }
    }

    /// Records that every trigger in force may have fired.
    fn fire_all(&mut self) {
        for version in self.on.values_mut().flat_map(BTreeMap::values_mut) {
            version.unfired = None;
        }
        // Undoing a transaction brings back a view dropped in it.
        self.steps.retain(|_, created| created.is_some());
    }
}

/// The tables and views `statement` writes, a trigger those its body writes.
fn written(statement: &Statement) -> Vec<String> {
    let mut tables = written_relations(statement);
    for table in &mut tables {
        table.make_ascii_lowercase();
    }
    tables
}
