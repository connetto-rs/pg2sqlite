//! Statements whose target is a table the acting role holds no privilege on
//! once the batch has run.
//!
//! The replica holds only what the acting role reads, so such a table is left
//! off it, and a statement writing or altering the table leaves with it: the
//! rows it writes have nowhere to go and the role could never read them.
//! Leaving a write off holds only while the
//! write stays inside the table. A trigger on the table may write a table the
//! role reads, and a foreign key acting on its referencing rows writes the
//! table holding them, so a write PostgreSQL would follow with either, or
//! with the triggers and keys the rows they write fire in turn, into a table
//! the role reads is refused rather than left off. A replica that leaves the
//! writes the server derives to the server leaves those triggers and keys
//! out, and the rows they write reach it from the server. So does a replica
//! leaving every foreign key to the server, for the keys.
//!
//! A foreign key into the table leaves with it too, since SQLite resolves the
//! referenced table on every write to the referencing one. The refusal above
//! reads the keys the source declares, so it still holds for a key the
//! emitted table no longer carries.

use sql_traits::{
    traits::{ColumnLike, DatabaseLike, ForeignKeyLike, IndexLike, RoleLike, TableLike},
    utils::identifier_resolution::identifiers_match,
};
use sqlparser::ast::{
    Assignment, AssignmentTarget, ObjectName, ObjectType, OnConflictAction, OnInsert,
    ReferentialAction, Statement, TableFactor, TableObject, TriggerEvent,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::trigger_writes,
        object_name::{
            last_ident, last_ident_value_or_display, resolve_key_parent, resolve_translation_table,
        },
        privileges::RoleTable,
        role_set::RoleSet,
        session_variable,
    },
    options::TranslationContext,
};

type Table<DB> = <DB as DatabaseLike>::Table;
type Role<DB> = <DB as DatabaseLike>::Role;

/// The table `statement` writes rows of and how, for an `INSERT`, `UPDATE` or
/// `DELETE`.
pub(crate) fn row_write(statement: &Statement) -> Option<(&ObjectName, Write<'_>)> {
    fn relation(factor: &TableFactor) -> Option<&ObjectName> {
        match factor {
            TableFactor::Table { name, .. } => Some(name),
            _ => None,
        }
    }
    match statement {
        Statement::Insert(insert) => {
            let TableObject::TableName(name) = &insert.table else { return None };
            let upsert = match &insert.on {
                Some(OnInsert::OnConflict(conflict)) => {
                    match &conflict.action {
                        OnConflictAction::DoUpdate(update) => Some(update.assignments.as_slice()),
                        OnConflictAction::DoNothing => None,
                    }
                }
                _ => None,
            };
            Some((name, Write::Insert { upsert }))
        }
        Statement::Update(update) => {
            Some((relation(&update.table.relation)?, Write::Update(&update.assignments)))
        }
        Statement::Delete(delete) => {
            let target = crate::impls::returning_scope::delete_target(&delete.from)?;
            Some((relation(target)?, Write::Delete))
        }
        _ => None,
    }
}

/// The roles the replica makes `statement` for, a write of a trigger body,
/// where some of the roles running the body receive no row of its table and
/// the server alone makes the write for them. `None` where the replica makes
/// the write for all of them.
///
/// # Errors
///
/// Refuses a write as [`OffReplica::refuse_reaching_effects`] does, and fails
/// as [`OffReplica::of`] does.
pub(crate) fn writing_roles<DB: sql_traits::traits::DatabaseLike>(
    statement: &Statement,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<RoleSet>, Error> {
    if options.get_runtime_role_function().is_none() {
        return Ok(None);
    }
    let Some((name, write)) = row_write(statement) else { return Ok(None) };
    let Some(table) = resolve_translation_table(schema, name)? else { return Ok(None) };
    let roles = session_variable::served_roles(schema, options)?;
    let mut receiving = RoleSet::empty(roles.len());
    for (position, role) in roles.iter().enumerate() {
        if RoleTable::in_batch(table, Some(*role), schema, options)?.reads_any() {
            receiving.insert(position);
        }
    }
    let running = options.firing_roles().cloned().unwrap_or_else(|| receiving.every());
    let missing = running.without(&receiving);
    if missing.is_none() || receiving.is_none() {
        return Ok(None);
    }
    for position in missing.held() {
        OffReplica { table, role: roles[position] }
            .refuse_reaching_effects(&write, schema, options)?;
    }
    Ok(Some(receiving))
}

/// Whether the `DROP` of `name`, an object of `object_type`, leaves with a
/// table left off the replica, being that table or an index on it. `written`
/// is the schema the statement was written against, which still holds a
/// dropped index.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] does.
pub(crate) fn drop_leaves_with_table<DB: sql_traits::traits::DatabaseLike>(
    object_type: ObjectType,
    name: &ObjectName,
    schema: &DB,
    written: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let index_table;
    let table = match object_type {
        ObjectType::Table => name,
        ObjectType::Index => {
            let Some(written_name) = last_ident(name) else { return Ok(false) };
            let index = written.indexes().find(|index| {
                index.name().is_some_and(|stored| {
                    identifiers_match(
                        stored,
                        index.name_is_quoted(),
                        &written_name.value,
                        written_name.quote_style.is_some(),
                    )
                })
            });
            let Some(index) = index else { return Ok(false) };
            index_table = crate::impls::object_name::stored_table_name(
                sql_traits::traits::TableIndexLike::table(index, written),
            );
            &index_table
        }
        _ => return Ok(false),
    };
    Ok(OffReplica::of(table, schema, options)?.is_some())
}

/// A table no role the translation serves reads, with the first of them.
pub(crate) struct OffReplica<'s, DB: sql_traits::traits::DatabaseLike> {
    table: &'s Table<DB>,
    role: &'s Role<DB>,
}

impl<'s, DB: sql_traits::traits::DatabaseLike> OffReplica<'s, DB> {
    /// The table `name` resolves to when the acting role holds no privilege
    /// on it, or `None` when no acting role is named or `name` is no table.
    ///
    /// # Errors
    ///
    /// Refuses an acting role the deployment or the schema does not declare,
    /// a schema qualifier the schema does not declare, and propagates a lookup
    /// failure.
    pub(crate) fn of(
        name: &ObjectName,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        let Some(role) = session_variable::first_served(schema, options)? else { return Ok(None) };
        let Some(table) = resolve_translation_table(schema, name)? else { return Ok(None) };
        Self::unread(table, role, schema, options)
    }

    /// The table `target` names, as [`resolve_key_parent`] binds it, when
    /// the acting role holds no privilege on it.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::of`] does.
    pub(crate) fn referenced_by(
        target: &ObjectName,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        let Some(role) = session_variable::first_served(schema, options)? else { return Ok(None) };
        let Some(table) = resolve_key_parent(schema, target)? else { return Ok(None) };
        Self::unread(table, role, schema, options)
    }

    /// `table` when the acting role holds no privilege on it.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::of`] does.
    pub(crate) fn of_table(
        table: &'s Table<DB>,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        let Some(role) = session_variable::first_served(schema, options)? else { return Ok(None) };
        Self::unread(table, role, schema, options)
    }

    /// `table` when no role the translation serves reads it, `role` being the
    /// first of them.
    fn unread(
        table: &'s Table<DB>,
        role: &'s Role<DB>,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        let hidden = !RoleTable::acting(table, schema, options)?.reads_any();
        Ok(hidden.then_some(Self { table, role }))
    }

    /// Whether `name` is a table left off the replica that `write` leaves
    /// with, the statement emitting nothing.
    ///
    /// # Errors
    ///
    /// Refuses a write as [`Self::refuse_reaching_effects`] does, and fails
    /// as [`Self::of`] does.
    pub(crate) fn leaves_with(
        name: &ObjectName,
        write: &Write<'_>,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<bool, Error> {
        let Some(off_replica) = Self::of(name, schema, options)? else { return Ok(false) };
        off_replica.refuse_reaching_effects(write, schema, options)?;
        Ok(true)
    }

    /// Refuses `write` when the triggers and key actions PostgreSQL follows
    /// it with, and those the rows they write fire in turn, reach a table the
    /// acting role reads or run a trigger function whose writes cannot be
    /// read. A table a trigger or a key writes is followed for every event,
    /// since a function's writes are read without their kind.
    fn refuse_reaching_effects(
        &self,
        write: &Write<'_>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<(), Error> {
        let keys_left_to_server = options.get_server_derived_write_function().is_some()
            || options.is_foreign_keys_omitted();
        let mut reached: Vec<Reached<'_, DB>> =
            vec![Reached { table: self.table, any_write: false, from: None }];
        let mut next = 0;
        while let Some(&Reached { table, any_write, .. }) = reached.get(next) {
            let index = next;
            next += 1;
            let owner = super::trigger_slots::TableKey::from(table);
            for trigger in
                options.triggers_firing(owner, move |event| any_write || write.fires(event))
            {
                let written = trigger
                    .function
                    .as_ref()
                    .map(|function| trigger_writes(function, schema, options))
                    .transpose()?
                    .flatten();
                let fired = || {
                    format!("PostgreSQL fires trigger {} on {}", trigger.name, table.table_name())
                };
                let Some(written) = written else {
                    let mut steps = path(&reached, index);
                    steps.push(format!("{}, and what its function writes cannot be read", fired()));
                    return Err(self.refusal(write, &steps.join(", then ")));
                };
                for name in &written {
                    let mut targets = schema
                        .tables()
                        .filter(|target| target.stored_table_name() == *name)
                        .peekable();
                    if targets.peek().is_none() {
                        let mut steps = path(&reached, index);
                        steps.push(format!(
                            "{}, whose function writes {name}, which names no table of the schema",
                            fired()
                        ));
                        return Err(self.refusal(write, &steps.join(", then ")));
                    }
                    for target in targets {
                        let step = Step::Trigger(&trigger.name);
                        self.reach(write, &mut reached, target, (index, step), schema, options)?;
                    }
                }
            }
            if keys_left_to_server {
                continue;
            }
            for referencing in schema.tables() {
                for key in referencing.foreign_keys(schema)? {
                    if !core::ptr::eq(key.referenced_table(schema)?, table) {
                        continue;
                    }
                    let action = if any_write {
                        any_write_referential_action(key, schema)
                    } else {
                        write.referential_action(key, schema)?
                    };
                    if let Some((clause, action)) = action {
                        let step = Step::Key { clause, action };
                        self.reach(
                            write,
                            &mut reached,
                            referencing,
                            (index, step),
                            schema,
                            options,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Records that the entry of `reached` that `from` names writes `table`,
    /// to follow what that write fires.
    ///
    /// # Errors
    ///
    /// Refuses `write` when the acting role reads `table`, and propagates a
    /// lookup failure.
    fn reach<'a>(
        &self,
        write: &Write<'_>,
        reached: &mut Vec<Reached<'a, DB>>,
        table: &'a Table<DB>,
        from: (usize, Step<'a>),
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<(), Error> {
        if reached.iter().any(|entry| entry.any_write && core::ptr::eq(entry.table, table)) {
            return Ok(());
        }
        reached.push(Reached { table, any_write: true, from: Some(from) });
        if RoleTable::in_batch(table, Some(self.role), schema, options)?.reads_any() {
            let steps = path(reached, reached.len() - 1).join(", then ");
            return Err(self.refusal(
                write,
                &format!("{steps}, and {} reads {}", self.role.name(), table.table_name()),
            ));
        }
        Ok(())
    }

    /// The refusal of `write`, which PostgreSQL follows as `reach` says.
    fn refusal(&self, write: &Write<'_>, reach: &str) -> Error {
        let table = self.table.table_name();
        let role = self.role.name();
        Error::forward_refusal(format!(
            "{verb} on {table} would be left off the replica with {table}, which the acting role \
             {role} holds no privilege on, but {reach}. Grant {role} a privilege on {table}, or \
             leave the write out of the translated statements.",
            verb = write.verb(),
        ))
    }
}

/// A table a write left off the replica reaches.
struct Reached<'a, DB: sql_traits::traits::DatabaseLike> {
    table: &'a Table<DB>,
    /// Whether a trigger or a key writes it, so that every trigger and key
    /// action on it may fire, rather than the statement.
    any_write: bool,
    /// The entry whose table's write reaches this one, and how.
    from: Option<(usize, Step<'a>)>,
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for Reached<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for Reached<'_, DB> {}

/// How the write to one table writes another.
#[derive(Clone, Copy)]
enum Step<'a> {
    /// The named trigger fires on the write and its function writes the
    /// other table.
    Trigger(&'a str),
    /// A foreign key of the other table changes its referencing rows.
    Key { clause: &'static str, action: ReferentialAction },
}

/// The steps from the written table to the entry `index` of `reached`.
fn path<DB: sql_traits::traits::DatabaseLike>(
    reached: &[Reached<'_, DB>],
    mut index: usize,
) -> Vec<String> {
    let mut steps = Vec::new();
    while let Some((from, step)) = reached[index].from {
        let (source, target) =
            (reached[from].table.table_name(), reached[index].table.table_name());
        steps.push(match step {
            Step::Trigger(trigger) => {
                format!(
                    "PostgreSQL fires trigger {trigger} on {source}, whose function writes {target}"
                )
            }
            Step::Key { clause, action } => {
                format!(
                    "a foreign key of {target} references {source} {clause} {action}, so \
                     PostgreSQL changes the rows of {target}"
                )
            }
        });
        index = from;
    }
    steps.reverse();
    steps
}

/// The clause and action by which `key` changes its referencing rows when a
/// write of any kind deletes or updates the rows it references.
pub(crate) fn any_write_referential_action<DB: sql_traits::traits::DatabaseLike>(
    key: &<DB as DatabaseLike>::ForeignKey,
    schema: &DB,
) -> Option<(&'static str, ReferentialAction)> {
    [("ON DELETE", key.on_delete(schema)), ("ON UPDATE", key.on_update(schema))]
        .into_iter()
        .find(|&(_, action)| changes_rows(action))
}

const fn changes_rows(action: ReferentialAction) -> bool {
    !matches!(action, ReferentialAction::NoAction | ReferentialAction::Restrict)
}

/// What a statement does to the table it writes.
pub(crate) enum Write<'a> {
    /// Inserts rows, updating the conflicting ones with `upsert` when an
    /// `ON CONFLICT DO UPDATE` names it.
    Insert { upsert: Option<&'a [Assignment]> },
    /// Updates rows with the assignments.
    Update(&'a [Assignment]),
    /// Deletes rows.
    Delete,
    /// Empties the table.
    Truncate,
}

impl Write<'_> {
    /// The command, as a message names it.
    const fn verb(&self) -> &'static str {
        match self {
            Self::Insert { .. } => "INSERT",
            Self::Update(_) => "UPDATE",
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
        }
    }

    /// Whether PostgreSQL fires a trigger on `event` for the write. An
    /// `UPDATE OF` trigger fires when the write assigns one of its columns.
    fn fires(&self, event: &TriggerEvent) -> bool {
        match (self, event) {
            (Self::Insert { .. }, TriggerEvent::Insert)
            | (Self::Delete, TriggerEvent::Delete)
            | (Self::Truncate, TriggerEvent::Truncate) => true,
            (
                Self::Insert { upsert: Some(assignments) } | Self::Update(assignments),
                TriggerEvent::Update(columns),
            ) => {
                columns.is_empty()
                    || columns.iter().any(|column| assigns(assignments, &column.value))
            }
            _ => false,
        }
    }

    /// The clause and action by which `key` changes its referencing rows when
    /// the write deletes a referenced row or assigns a referenced column.
    fn referential_action<DB: sql_traits::traits::DatabaseLike>(
        &self,
        key: &<DB as DatabaseLike>::ForeignKey,
        schema: &DB,
    ) -> Result<Option<(&'static str, ReferentialAction)>, Error> {
        let (clause, action) = match self {
            Self::Delete => ("ON DELETE", key.on_delete(schema)),
            Self::Insert { upsert: Some(assignments) } | Self::Update(assignments) => {
                let assigned = key
                    .referenced_columns(schema)?
                    .any(|column| assigns(assignments, column.column_name()));
                if !assigned {
                    return Ok(None);
                }
                ("ON UPDATE", key.on_update(schema))
            }
            Self::Insert { upsert: None } | Self::Truncate => return Ok(None),
        };
        Ok(changes_rows(action).then_some((clause, action)))
    }
}

/// Whether `assignments` assign `column`.
fn assigns(assignments: &[Assignment], column: &str) -> bool {
    assignments.iter().any(|assignment| {
        let targets = match &assignment.target {
            AssignmentTarget::ColumnName(name) => core::slice::from_ref(name),
            AssignmentTarget::Tuple(names) => names.as_slice(),
        };
        targets.iter().any(|name| last_ident_value_or_display(name).eq_ignore_ascii_case(column))
    })
}
