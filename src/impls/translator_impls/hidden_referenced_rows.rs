//! Foreign keys into a table whose rows a `SELECT` policy may hide from the
//! acting role.
//!
//! PostgreSQL checks a foreign key without row security, so a write may
//! reference a row its writer cannot read. The replica holds only the rows the
//! acting role reads, so a SQLite foreign key would refuse such a write
//! whenever the referenced row exists on the server and not on the replica.
//! The replica leaves that check to the server and keeps the other half of
//! the key, what deleting or rekeying a referenced row does to the referencing
//! rows, as triggers on the referenced table's backing table. The rows they
//! read and write are the ones the replica holds, and PostgreSQL's own checks
//! and actions bypass row security as these triggers do. A row the server
//! delivers fires none of them while the delivery function answers true, as
//! the server already checked the key and delivers the rows its actions wrote.
//!
//! The triggers fire once per row. `RESTRICT` refuses while a referencing row
//! remains, and `NO ACTION` while one remains and no row holds the key again,
//! as `foreign_key_violation`. `RESTRICT` refuses as the server's major does,
//! as `restrict_violation` from PostgreSQL 18 on and as
//! `foreign_key_violation` before it, and is refused unless
//! [`with_postgres_major`](crate::options::Pg2SqliteOptions::with_postgres_major)
//! names that major.
//! A `NO ACTION` key declared `DEFERRABLE INITIALLY DEFERRED` queues that
//! check for the commit, as a deferred constraint trigger does.
//!
//! SQLite fires a trigger once in a chain of triggers, so a key referencing
//! its own table cascades a delete through a recursive query following every
//! key of the table into itself that cascades a delete, and a key whose
//! actions lead back to its own trigger through other keys is refused.
//!
//! The triggers are named after the referencing table and PostgreSQL's name
//! for the key, which a column rename keeps, and a table rename moves them to
//! the new name.
//!
//! No part of the referencing check stays, even where a policy reads the key
//! columns alone, since such a policy may still read tables the replica holds
//! in part. A key into a table the acting role reads in full stays a SQLite
//! foreign key, as every key does when no acting role is named. Under
//! [`with_foreign_keys_omitted`](crate::options::Pg2SqliteOptions::with_foreign_keys_omitted)
//! neither half of any key stays, and neither half of a key referencing a
//! column the acting role cannot read, which the replica holds as NULL.
//!
//! A key whose actions write referencing rows the acting role may not write
//! itself, in a table under row-level security or one the role may not write
//! in full, keeps its referencing check as a SQLite foreign key and its
//! actions writing rows as the same triggers. PostgreSQL runs those actions as
//! the referencing table's owner without row security, so each runs under a
//! key action frame on the definer stack, which the referencing table's guards
//! let through. A row the server delivers fires them too, as it fires SQLite's
//! own actions.
//!
//! Under
//! [`with_server_derived_write_function`](crate::options::Pg2SqliteOptions::with_server_derived_write_function)
//! every key whose actions write referencing rows keeps them as the same
//! triggers, each write between calls of the named function as the server
//! derives it, and a row the server delivers fires none of them. The replica
//! then holds at commit the rows PostgreSQL holds after its actions, which its
//! deferred checks read.
//!
//! A key also runs its check or action as a trigger where SQLite's own key
//! would run it out of PostgreSQL's order with the referenced table's other
//! triggers, as [`firing_order`] decides.

use alloc::{borrow::Cow, collections::BTreeMap, rc::Rc};
use core::cell::OnceCell;

use sql_traits::{
    structs::ParserDB,
    traits::{ColumnLike, DatabaseLike, ForeignKeyLike, TableLike},
};
use sqlparser::{
    ast::{
        AlterTable, AlterTableOperation, ColumnDef, ColumnOption, CreateTable, DeferrableInitial,
        DropTrigger, ForeignKeyConstraint, Ident, ObjectName, ObjectNamePart, ReferentialAction,
        Statement, TableConstraint, TriggerEvent, TriggerPeriod,
    },
    dialect::SQLiteDialect,
    parser::{Parser, ParserError},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        batch_cache::address,
        derived_writes::marked,
        object_name::{
            COLUMN_LOOKUP_CASE, append_suffix, last_ident_value_or_display,
            normalize_schema_qualified_object_name_for_sqlite, quoted_ident, resolve_key_parent,
            resolve_translation_table, same_identifier, sqlite_table_name,
        },
        privileges::{
            RoleTable, has_backing_table, names_table_with_backing, references_table_with_backing,
        },
        session_variable,
        translator_impls::{
            column_option::parenthesize_default,
            deferred_constraint::{self, DeferredEvent, DeferredTrigger, QueuedEvent},
            definer,
            generated_update::update_of,
            off_replica::OffReplica,
            overlay,
            rls::{delivery_condition_expr, hiding_policies},
            trigger_slots::folded,
            withheld::Withheld,
        },
    },
    options::TranslationContext,
    sqlstate::message_prefix,
    traits::translator::TranslatorWithContext,
    warnings::{TranslationWarning, WarningSink},
};

pub(crate) mod body_statement_keys;
mod firing_order;

type ForeignKey = <ParserDB as DatabaseLike>::ForeignKey;

/// What every object keeping a referenced side carries in its name.
const MARKER: &str = "_pg2sqlite_key";

/// The policies on the table `key` references that may hide its rows from
/// the acting role, with the table, or `None` when no acting role is named,
/// the replica leaves every foreign key to the server, the key references no
/// table, the table is left off the replica, or the role reads every row of
/// it.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] and [`hiding_policies`] do.
pub(crate) fn hidden_rows<'s>(
    key: &ForeignKeyConstraint,
    schema: &'s ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<(&'s CreateTable, Vec<String>)>, Error> {
    if options.is_foreign_keys_omitted()
        || session_variable::acting_role(schema, options)?.is_none()
    {
        return Ok(None);
    }
    let Some(table) = resolve_key_parent(schema, key)? else { return Ok(None) };
    if OffReplica::of_table(table, schema, options)?.is_some() {
        return Ok(None);
    }
    Ok(hiding_policies(table, schema, options)?.map(|policies| (table, policies)))
}

/// Whether `key` emits no SQLite foreign key, since the table it references
/// is left off the replica or a policy may hide its rows from the acting
/// role.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn no_sqlite_key(
    key: &ForeignKeyConstraint,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    Ok(OffReplica::referenced_by(key, schema, options)?.is_some()
        || hidden_rows(key, schema, options)?.is_some())
}

/// Whether the replica guards the writes reaching `table`, as it does for a
/// table under row-level security and one the acting role may not write in
/// full, `false` for a table left off the replica.
fn guards_writes(
    table: &CreateTable,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    if OffReplica::of(&table.name, schema, options)?.is_some() {
        return Ok(false);
    }
    if has_backing_table(table, schema, options)? {
        return Ok(true);
    }
    Ok(match session_variable::acting_role(schema, options)? {
        Some(role) => !RoleTable::kept(table, role, schema, options)?.writes_everything(),
        None => false,
    })
}

/// Whether the actions of `key`, which `child` declares, write rows past the
/// guards of `child` as triggers, run under a key action frame. They do where
/// the replica guards the writes reaching `child`, and where they fire an
/// invoker trigger on `child` that has to run as an owner other than the
/// acting role, which SQLite's own action cannot tell from the role's write.
fn acts_past_guards(
    child: &CreateTable,
    key: &ForeignKeyConstraint,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    if !writes_referencing_rows(key)
        || !(guards_writes(child, schema, options)?
            || fires_owned_triggers(child, key, schema, options)?)
    {
        return Ok(false);
    }
    runs_as_triggers(&child.name, key, schema, options)
}

/// Whether an action of `key` writes referencing rows.
fn writes_referencing_rows(key: &ForeignKeyConstraint) -> bool {
    [key.on_delete, key.on_update].into_iter().flatten().any(writes_rows)
}

/// Whether the replica runs the actions of `key` writing rows, which `child`
/// declares, as triggers on the referenced table: those writing rows past the
/// guards of `child`, and every one under
/// [`with_server_derived_write_function`](crate::options::Pg2SqliteOptions::with_server_derived_write_function),
/// which marks their writes as the server's.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn runs_actions(
    child: &CreateTable,
    key: &ForeignKeyConstraint,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    if options.get_server_derived_write_function().is_none() {
        return acts_past_guards(child, key, schema, options);
    }
    Ok(writes_referencing_rows(key)
        && Withheld::referenced_by(key, schema, options)?.is_empty()
        && runs_as_triggers(&child.name, key, schema, options)?)
}

/// Whether the replica runs the actions of `key`, which the table `child`
/// names declares, as triggers once they write rows past the guards of
/// `child`.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
fn runs_as_triggers(
    child: &ObjectName,
    key: &ForeignKeyConstraint,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    if hidden_rows(key, schema, options)?.is_some() {
        return Ok(true);
    }
    Ok(!options.is_foreign_keys_omitted()
        && OffReplica::referenced_by(key, schema, options)?.is_none()
        && !overlay::names_overlaid_table(schema, child, options)?
        && !resolve_key_parent(schema, key)?
            .is_some_and(|parent| overlay::is_overlaid(parent, options)))
}

/// Whether the actions of `key` writing rows of `child` fire an invoker
/// trigger that runs as an owner of `child` other than the acting role.
fn fires_owned_triggers(
    child: &CreateTable,
    key: &ForeignKeyConstraint,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    let mut events = Vec::new();
    if key.on_delete == Some(ReferentialAction::Cascade) {
        events.push(TriggerEvent::Delete);
    }
    if key
        .on_delete
        .is_some_and(|action| action != ReferentialAction::Cascade && writes_rows(action))
        || key.on_update.is_some_and(writes_rows)
    {
        events.push(TriggerEvent::Update(key.columns.clone()));
    }
    if events.is_empty() || definer::action_owner(child, schema, options)?.is_none() {
        return Ok(false);
    }
    Ok(definer::invoker_triggers(child, schema, options)?
        .into_iter()
        .any(|trigger| definer::fires_on(&trigger.events, &events)))
}

/// Whether a foreign key action writes `table` past its guards.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn receives_key_actions(
    table: &CreateTable,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    for key in Key::of(table, schema, options)? {
        if acts_past_guards(table, key.constraint, schema, options)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `key`, which the table `table` names declares on its `columns`, with the
/// actions its SQLite foreign key runs, `None` when they are the declared
/// ones. The actions writing rows that [`runs_actions`] runs as triggers or
/// that run in PostgreSQL's order ([`firing_order`]) leave the key, and a
/// `RESTRICT` into `table` itself checked as each statement ends or checked in
/// that order is SQLite's `NO ACTION`. PostgreSQL checks a `RESTRICT` into its
/// own table once the statement has written every row, where SQLite's checks
/// each row as it goes and so
/// refuses a statement removing a row with every row referencing it.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn sqlite_actions(
    key: &ForeignKeyConstraint,
    columns: &[Ident],
    table: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<ForeignKeyConstraint>, Error> {
    let Some(child) = resolve_translation_table(schema, table)? else { return Ok(None) };
    let guarded = runs_actions(child, key, schema, options)?;
    let restricts_itself = [key.on_delete, key.on_update]
        .contains(&Some(ReferentialAction::Restrict))
        && key.characteristics.is_none_or(|characteristics| {
            characteristics.initially != Some(DeferrableInitial::Deferred)
        })
        && resolve_key_parent(schema, key)?.is_some_and(|parent| core::ptr::eq(parent, child));
    let ordered = match Key::declaring(child, key, columns, schema, options)? {
        Some(held) => held.ordered(schema, options)?,
        None => [false; 2],
    };
    if !guarded && !restricts_itself && !ordered.contains(&true) {
        return Ok(None);
    }
    let mut native = key.clone();
    for (action, ordered) in [&mut native.on_delete, &mut native.on_update].into_iter().zip(ordered)
    {
        match *action {
            Some(written) if (guarded || ordered) && writes_rows(written) => *action = None,
            Some(ReferentialAction::Restrict) if restricts_itself || ordered => {
                *action = Some(ReferentialAction::NoAction);
            }
            _ => {}
        }
    }
    Ok(Some(native))
}

/// `column`, of the table `table` names, with each `REFERENCES` holding the
/// actions its SQLite foreign key runs, as [`sqlite_actions`] gives them.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn native_actions<'c>(
    column: &'c ColumnDef,
    table: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Cow<'c, ColumnDef>, Error> {
    let mut changed: Option<ColumnDef> = None;
    for (index, option) in column.options.iter().enumerate() {
        let ColumnOption::ForeignKey(key) = &option.option else { continue };
        let columns = core::slice::from_ref(&column.name);
        if let Some(native) = sqlite_actions(key, columns, table, schema, options)? {
            changed.get_or_insert_with(|| column.clone()).options[index].option =
                ColumnOption::ForeignKey(native);
        }
    }
    Ok(changed.map_or(Cow::Borrowed(column), Cow::Owned))
}

/// Whether the trigger `name` keeps the referenced side of a key.
pub(crate) fn is_key_trigger(name: &ObjectName) -> bool {
    last_ident_value_or_display(name).to_ascii_lowercase().contains(MARKER)
}

/// The table PostgreSQL names that the key trigger `name` fires on, whether
/// it fires on update rather than delete, and the name PostgreSQL's trigger
/// for the key sorts under among that table's triggers, `None` when `schema`
/// holds no key the trigger keeps.
///
/// # Errors
///
/// Fails when a key's name does not resolve.
pub(crate) fn key_member(
    name: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<(ObjectName, bool, String)>, Error> {
    let index = KeyIndex::of(schema, options)?;
    let name = last_ident_value_or_display(name).to_ascii_lowercase();
    let Some(&(position, update)) = index.triggers.get(&name) else { return Ok(None) };
    Ok(Some((
        index.key(schema, position).constraint.foreign_table.clone(),
        update,
        firing_order::key_sort(position),
    )))
}

/// How many foreign keys `alter_table` adds.
pub(crate) fn keys_added_by(alter_table: &AlterTable) -> usize {
    alter_table
        .operations
        .iter()
        .map(|operation| {
            match operation {
                AlterTableOperation::AddConstraint {
                    constraint: TableConstraint::ForeignKey(_),
                    ..
                } => 1,
                AlterTableOperation::AddColumn { column_def, .. } => {
                    column_def
                        .options
                        .iter()
                        .filter(|option| matches!(option.option, ColumnOption::ForeignKey(_)))
                        .count()
                }
                _ => 0,
            }
        })
        .sum()
}

/// Whether `statement` declares a foreign key.
pub(crate) fn declares_keys(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(create) => {
            create
                .columns
                .iter()
                .flat_map(|column| &column.options)
                .any(|option| matches!(option.option, ColumnOption::ForeignKey(_)))
                || create
                    .constraints
                    .iter()
                    .any(|constraint| matches!(constraint, TableConstraint::ForeignKey(_)))
        }
        Statement::AlterTable(alter_table) => keys_added_by(alter_table) > 0,
        _ => false,
    }
}

/// The foreign keys `statement` declares.
fn declared_keys_mut(statement: &mut Statement) -> Vec<&mut ForeignKeyConstraint> {
    fn column_keys(column: &mut ColumnDef) -> impl Iterator<Item = &mut ForeignKeyConstraint> {
        column.options.iter_mut().filter_map(|option| {
            match &mut option.option {
                ColumnOption::ForeignKey(key) => Some(key),
                _ => None,
            }
        })
    }
    match statement {
        Statement::CreateTable(create) => {
            create
                .columns
                .iter_mut()
                .flat_map(column_keys)
                .chain(create.constraints.iter_mut().filter_map(|constraint| {
                    match constraint {
                        TableConstraint::ForeignKey(key) => Some(key),
                        _ => None,
                    }
                }))
                .collect()
        }
        Statement::AlterTable(alter_table) => {
            alter_table
                .operations
                .iter_mut()
                .flat_map(|operation| {
                    let (column, constraint) = match operation {
                        AlterTableOperation::AddColumn { column_def, .. } => {
                            (Some(column_def), None)
                        }
                        AlterTableOperation::AddConstraint {
                            constraint: TableConstraint::ForeignKey(key),
                            ..
                        } => (None, Some(key)),
                        _ => (None, None),
                    };
                    column.into_iter().flat_map(column_keys).chain(constraint)
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// `statement` with each unqualified foreign key target that reaches a
/// temporary table in `schema`, the catalog once the statement has run,
/// qualified with `pg_temp`, as PostgreSQL binds a key when it is declared
/// and [`resolve_key_parent`] reads an unqualified target as permanent.
/// `None` when no target reaches a temporary table.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(crate) fn bind_declared_keys(
    statement: &Statement,
    schema: &ParserDB,
) -> Result<Option<Statement>, Error> {
    let mut bound = statement.clone();
    let mut changed = false;
    for key in declared_keys_mut(&mut bound) {
        if let [ObjectNamePart::Identifier(name)] = key.foreign_table.0.as_slice()
            && schema
                .resolve_table_object_name_on_search_path(&key.foreign_table)?
                .is_some_and(|table| table.temporary)
        {
            key.foreign_table = ObjectName::from(vec![Ident::new("pg_temp"), name.clone()]);
            changed = true;
        }
    }
    Ok(changed.then_some(bound))
}

/// A table rename, from the name the schema holds to the one it takes.
#[derive(Clone, Copy)]
pub(crate) struct Rename<'r> {
    from: &'r ObjectName,
    to: &'r ObjectName,
}

impl<'r> Rename<'r> {
    pub(crate) const fn new(from: &'r ObjectName, to: &'r ObjectName) -> Self {
        Self { from, to }
    }

    /// `name`, renamed when it names the renamed table.
    fn apply(self, name: &ObjectName) -> ObjectName {
        let folded = |name: &ObjectName| last_ident_value_or_display(name).to_ascii_lowercase();
        if folded(name) != folded(self.from) {
            return name.clone();
        }
        let mut parts = name.0.clone();
        parts.pop();
        parts.extend(self.to.0.last().cloned());
        ObjectName(parts)
    }
}

fn renamed(name: &ObjectName, rename: Option<Rename<'_>>) -> ObjectName {
    rename.map_or_else(|| name.clone(), |rename| rename.apply(name))
}

/// A foreign key as a schema holds it.
struct Key<'s> {
    /// The table declaring the key.
    table: &'s CreateTable,
    /// The key as the schema holds it.
    held: &'s ForeignKey,
    /// The key as the table declares it.
    constraint: &'s ForeignKeyConstraint,
    kept: Rc<KeptKey>,
}

/// What a foreign key resolves to in the schema at `schema`, each part
/// worked out once it is first read.
pub(crate) struct KeptKey {
    /// The name PostgreSQL gives the key, which names every key it holds.
    name: String,
    schema: usize,
    /// The position of the referenced table among the schema's tables, or
    /// `None` when the key references no table.
    parent: OnceCell<Option<usize>>,
    /// The referenced columns, the primary key of the referenced table when
    /// the key names none.
    referenced: OnceCell<Rc<[String]>>,
}

impl<'s> Key<'s> {
    /// Every key `table` holds in `schema`, in the order they were declared,
    /// as `schema` resolves them anew.
    fn read(table: &'s CreateTable, schema: &'s ParserDB) -> Result<Vec<Self>, Error> {
        let mut keys = Vec::new();
        for held in table.foreign_keys(schema)? {
            let name = held.constraint_name(schema)?.map(Cow::into_owned).unwrap_or_default();
            let kept = Rc::new(KeptKey {
                name,
                schema: address(schema),
                parent: OnceCell::new(),
                referenced: OnceCell::new(),
            });
            keys.push(Self { table, held, constraint: held.attribute(), kept });
        }
        Ok(keys)
    }

    /// Every key `table` holds in `schema`, in the order they were declared,
    /// kept for the batch `options` translates when it holds `schema`.
    fn of(
        table: &'s CreateTable,
        schema: &'s ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<Vec<Self>, Error> {
        let at = (address(schema), address(table));
        let cache = options.batch_cache();
        let kept = cache.borrow().keys.of(at.0, at.1).cloned();
        let Some(kept) = kept else {
            let keys = Self::read(table, schema)?;
            let mut cache = cache.borrow_mut();
            if cache.holds(at.0) {
                cache.keys.keep(at.0, at.1, keys.iter().map(|key| Rc::clone(&key.kept)).collect());
            }
            return Ok(keys);
        };
        Ok(table
            .foreign_keys(schema)?
            .zip(kept.iter())
            .map(|(held, kept)| {
                Self { table, held, constraint: held.attribute(), kept: Rc::clone(kept) }
            })
            .collect())
    }

    /// Every key the table `name` names holds in `schema`, none when it holds
    /// no such table.
    fn of_named(
        name: &ObjectName,
        schema: &'s ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<Vec<Self>, Error> {
        let table = resolve_translation_table(schema, name)?;
        Ok(table.map(|table| Self::of(table, schema, options)).transpose()?.unwrap_or_default())
    }

    /// Every key `schema` holds.
    fn all(schema: &'s ParserDB, options: &TranslationContext<'_>) -> Result<Vec<Self>, Error> {
        let mut keys = Vec::new();
        for table in schema.tables() {
            keys.extend(Self::of(table, schema, options)?);
        }
        Ok(keys)
    }

    /// The name PostgreSQL gives the key.
    fn name(&self) -> &str {
        &self.kept.name
    }

    /// The table the key references, as `schema` holds it.
    fn parent(&self, schema: &'s ParserDB) -> Result<Option<&'s CreateTable>, Error> {
        let origin = address(schema) == self.kept.schema;
        if let Some(position) = self.kept.parent.get().filter(|_| origin) {
            return Ok(position.and_then(|position| schema.table_by_id(position)));
        }
        let parent = resolve_key_parent(schema, self.constraint)?;
        let position = match parent {
            Some(parent) => {
                schema.table_id(parent).filter(|position| {
                    schema.table_by_id(*position).is_some_and(|table| core::ptr::eq(table, parent))
                })
            }
            None => None,
        };
        if origin && (parent.is_none() || position.is_some()) {
            let _ = self.kept.parent.set(position);
        }
        Ok(parent)
    }

    /// The referenced columns, the primary key of the referenced table when
    /// the key names none.
    fn referenced_columns(&self, schema: &ParserDB) -> Result<Rc<[String]>, Error> {
        let origin = address(schema) == self.kept.schema;
        if let Some(referenced) = self.kept.referenced.get().filter(|_| origin) {
            return Ok(Rc::clone(referenced));
        }
        let referenced: Rc<[String]> = self
            .held
            .referenced_columns(schema)?
            .map(|column| column.column_name().to_owned())
            .collect();
        if origin {
            let _ = self.kept.referenced.set(Rc::clone(&referenced));
        }
        Ok(referenced)
    }

    /// Each event of the referenced table, with the action the key takes on
    /// it.
    fn actions(&self) -> [(Event, ReferentialAction); 2] {
        let action =
            |action: Option<ReferentialAction>| action.unwrap_or(ReferentialAction::NoAction);
        [
            (Event::Delete, action(self.constraint.on_delete)),
            (Event::Update, action(self.constraint.on_update)),
        ]
    }

    /// Whether the key checks `action` at commit, which only a `NO ACTION`
    /// key declared `INITIALLY DEFERRED` does.
    fn queues(&self, action: ReferentialAction) -> bool {
        action == ReferentialAction::NoAction
            && self.constraint.characteristics.is_some_and(|characteristics| {
                characteristics.initially == Some(DeferrableInitial::Deferred)
            })
    }

    /// The events whose checks the key queues for the commit.
    fn queued_events(&self) -> Vec<DeferredEvent> {
        self.actions()
            .into_iter()
            .filter(|(_, action)| self.queues(*action))
            .map(|(event, _)| event.deferred())
            .collect()
    }

    /// The names the key's triggers and refusal carry after `rename`.
    fn names(&self, rename: Option<Rename<'_>>) -> Names {
        let child = last_ident_value_or_display(&renamed(&self.table.name, rename));
        let parent = last_ident_value_or_display(&renamed(&self.constraint.foreign_table, rename));
        let base = format!("{child}_{}{MARKER}", self.name());
        Names { child, parent, base }
    }

    /// The statements dropping what keeps the key's referenced side.
    fn drops(&self) -> Vec<Statement> {
        let names = self.names(None);
        let mut drops = Vec::new();
        for (event, action) in self.actions() {
            if !self.queues(action) {
                drops.push(Statement::DropTrigger(DropTrigger {
                    if_exists: true,
                    trigger_name: plain_name(&names.trigger(event)),
                    table_name: None,
                    option: None,
                }));
            }
        }
        let events = self.queued_events();
        if !events.is_empty() {
            drops.extend(names.deferred_check(events).drop_statements(true));
        }
        drops
    }

    /// Whether the replica keeps no half of the key, since it references a
    /// column the acting role cannot read.
    fn references_withheld(
        &self,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<bool, Error> {
        Ok(!Withheld::referenced_by(self.constraint, schema, options)?.is_empty())
    }

    /// The key `child` declares as `key` on its referencing `columns`, which
    /// a column's `REFERENCES` leaves out of `key`.
    fn declaring(
        child: &'s CreateTable,
        key: &ForeignKeyConstraint,
        columns: &[Ident],
        schema: &'s ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<Option<Self>, Error> {
        for held in Self::of(child, schema, options)? {
            if held.constraint == key {
                return Ok(Some(held));
            }
            let same = super::trigger_slots::table_key(&held.constraint.foreign_table)
                == super::trigger_slots::table_key(&key.foreign_table)
                && held.constraint.on_delete == key.on_delete
                && held.constraint.on_update == key.on_update
                && held.constraint.characteristics == key.characteristics;
            let host: Vec<&str> =
                held.held.host_columns(schema)?.map(|column| column.column_name()).collect();
            if same
                && host.len() == columns.len()
                && host
                    .iter()
                    .zip(columns)
                    .all(|(host, column)| host.eq_ignore_ascii_case(&column.value))
            {
                return Ok(Some(held));
            }
        }
        Ok(None)
    }

    /// Whether the key's part on each event of its referenced table, delete
    /// then update, runs as a trigger in PostgreSQL's order.
    fn ordered(
        &self,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<[bool; 2], Error> {
        let mut ordered = [false; 2];
        for (slot, event) in ordered.iter_mut().zip([Event::Delete, Event::Update]) {
            *slot = firing_order::placement(self, event, schema, options)?
                == firing_order::Placement::Ordered;
        }
        Ok(ordered)
    }

    /// Whether the replica keeps the key's referenced side as triggers, as it
    /// does for a key into rows a policy may hide, one whose actions write
    /// rows past the referencing table's guards, and one whose check or
    /// action runs in PostgreSQL's order.
    fn keeps_triggers(
        &self,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<bool, Error> {
        if self.references_withheld(schema, options)? {
            return Ok(false);
        }
        if hidden_rows(self.constraint, schema, options)?.is_some() {
            return Ok(true);
        }
        let runs = match resolve_translation_table(schema, &self.table.name)? {
            Some(child) => runs_actions(child, self.constraint, schema, options)?,
            None => false,
        };
        Ok(runs || self.ordered(schema, options)?.contains(&true))
    }

    /// Whether the replica could keep the key's referenced side as triggers,
    /// whatever the referencing table's guards and triggers, which the
    /// batch's trigger catalog no longer holds once the batch drops the
    /// table.
    fn could_keep_triggers(
        &self,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<bool, Error> {
        Ok(hidden_rows(self.constraint, schema, options)?.is_some()
            || (writes_referencing_rows(self.constraint)
                && runs_as_triggers(&self.table.name, self.constraint, schema, options)?)
            || self.ordered(schema, options)?.contains(&true))
    }
}

/// Where each foreign key a schema holds sits among the keys [`Key::all`]
/// gives, worked out once for the schema.
pub(crate) struct KeyIndex {
    /// Each key, by the position of its table among the schema's tables and
    /// its position among the table's keys.
    keys: Vec<(usize, usize, Rc<KeptKey>)>,
    /// The first key by its table's folded name and its own name.
    named: BTreeMap<(String, String), usize>,
    /// The first key a trigger, by its lowercased name, keeps the referenced
    /// side of, and whether the trigger fires on update.
    triggers: BTreeMap<String, (usize, bool)>,
    /// The keys referencing each table, by the table's address, each with its
    /// referenced columns.
    referencing: OnceCell<Referencing>,
}

/// The keys referencing each table, by the table's address, each by its
/// position in a [`KeyIndex`] and with its referenced columns.
type Referencing = BTreeMap<usize, Vec<(usize, Rc<[String]>)>>;

impl KeyIndex {
    /// The index of the keys `schema` holds, kept for the batch `options`
    /// translates when it holds `schema`.
    ///
    /// # Errors
    ///
    /// Fails as [`Key::of`] does.
    fn of(schema: &ParserDB, options: &TranslationContext<'_>) -> Result<Rc<Self>, Error> {
        let at = address(schema);
        let cache = options.batch_cache();
        if let Some(kept) = cache.borrow().key_indexes.of(at) {
            return Ok(Rc::clone(kept));
        }
        let mut index = Self {
            keys: Vec::new(),
            named: BTreeMap::new(),
            triggers: BTreeMap::new(),
            referencing: OnceCell::new(),
        };
        for (table_position, table) in schema.tables().enumerate() {
            for (key_position, key) in Key::of(table, schema, options)?.into_iter().enumerate() {
                let position = index.keys.len();
                let names = key.names(None);
                for event in [Event::Delete, Event::Update] {
                    index
                        .triggers
                        .entry(names.trigger(event).to_ascii_lowercase())
                        .or_insert((position, event == Event::Update));
                }
                index.named.entry((folded(&table.name), key.name().to_owned())).or_insert(position);
                index.keys.push((table_position, key_position, key.kept));
            }
        }
        let index = Rc::new(index);
        let mut cache = cache.borrow_mut();
        if cache.holds(at) {
            cache.key_indexes.keep(at, Rc::clone(&index));
        }
        Ok(index)
    }

    /// The key at `position`, of `schema`, which the index was built from.
    fn key<'s>(&self, schema: &'s ParserDB, position: usize) -> Key<'s> {
        Self::held(schema, &self.keys[position])
    }

    /// The key `entry` places in `schema`, which the index was built from.
    fn held<'s>(schema: &'s ParserDB, (table, key, kept): &(usize, usize, Rc<KeptKey>)) -> Key<'s> {
        let table = schema.table_by_id(*table).expect("the index was built from this schema");
        let held = table
            .foreign_keys(schema)
            .ok()
            .and_then(|mut keys| keys.nth(*key))
            .expect("the index was built from the table's keys");
        Key { table, held, constraint: held.attribute(), kept: Rc::clone(kept) }
    }

    /// The position of the key `name` the table `table` names declares.
    fn named(&self, table: &ObjectName, name: &str) -> Option<usize> {
        self.named.get(&(folded(table), name.to_owned())).copied()
    }

    /// The keys of `schema`, which the index was built from, with the keys
    /// referencing each table.
    ///
    /// # Errors
    ///
    /// Fails when a key's referenced table or columns do not resolve.
    fn graph<'i, 's>(&'i self, schema: &'s ParserDB) -> Result<Graph<'i, 's>, Error> {
        let referencing = if let Some(referencing) = self.referencing.get() {
            referencing
        } else {
            let mut referencing = Referencing::new();
            for (position, entry) in self.keys.iter().enumerate() {
                let key = Self::held(schema, entry);
                if let Some(parent) = key.parent(schema)? {
                    let referenced = key.referenced_columns(schema)?;
                    referencing.entry(address(parent)).or_default().push((position, referenced));
                }
            }
            self.referencing.get_or_init(|| referencing)
        };
        Ok(Graph { index: self, schema, referencing })
    }
}

/// The keys of a schema with the keys referencing each table.
struct Graph<'i, 's> {
    index: &'i KeyIndex,
    schema: &'s ParserDB,
    referencing: &'i Referencing,
}

impl<'s> Graph<'_, 's> {
    /// The key at `position`.
    fn key(&self, position: usize) -> Key<'s> {
        self.index.key(self.schema, position)
    }

    /// The keys referencing `table`, in the order [`Key::all`] gives them,
    /// each by its position and with its referenced columns.
    fn referencing(&self, table: &CreateTable) -> &[(usize, Rc<[String]>)] {
        self.referencing.get(&address(table)).map_or(&[], Vec::as_slice)
    }
}

/// The names a key's triggers and refusal carry.
#[derive(PartialEq)]
struct Names {
    /// The referencing table, as PostgreSQL names it.
    child: String,
    /// The referenced table, as PostgreSQL names it.
    parent: String,
    /// What every trigger keeping the key is named after.
    base: String,
}

impl Names {
    fn trigger(&self, event: Event) -> String {
        format!("{}_{}", self.base, event.suffix())
    }

    /// The record of the check the key queues on `events`.
    fn deferred_check(&self, events: Vec<DeferredEvent>) -> DeferredTrigger {
        DeferredTrigger::of_queued(plain_name(&self.base), &self.parent, events)
    }
}

/// What a referenced-side trigger answers to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Delete,
    Update,
}

impl Event {
    fn suffix(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Update => "update",
        }
    }

    /// The event as `ON DELETE` and `ON UPDATE` spell it.
    fn keyword(self) -> &'static str {
        match self {
            Self::Delete => "DELETE",
            Self::Update => "UPDATE",
        }
    }

    fn deferred(self) -> DeferredEvent {
        match self {
            Self::Delete => DeferredEvent::Delete,
            Self::Update => DeferredEvent::Update,
        }
    }
}

/// Whether `action` writes referencing rows.
pub(crate) fn writes_rows(action: ReferentialAction) -> bool {
    matches!(
        action,
        ReferentialAction::Cascade | ReferentialAction::SetNull | ReferentialAction::SetDefault
    )
}

/// The statements keeping the referenced sides of the keys the table `table`
/// names holds as the statement declaring them is written, every key or the
/// last `added`, each reported as a
/// [`TranslationWarning::HiddenReferencedRows`] when a policy may hide its
/// referenced rows from the acting role.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does, refuses a key whose referenced table
/// declares no primary key for it to reference, a `SET DEFAULT` whose default
/// the translation refuses, and a key on a cycle of actions writing rows.
pub(crate) fn declared(
    table: &ObjectName,
    added: Option<usize>,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
    emit: WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let written = options.written_schema().unwrap_or(schema);
    let keys = Key::of_named(table, written, options)?;
    let skipped = added.map_or(0, |added| keys.len().saturating_sub(added));
    let mut statements = Vec::new();
    for key in &keys[skipped..] {
        statements.extend(referenced_side(key, written, schema, options, None, emit)?);
    }
    statements.extend(body_statement_keys::declared(table, added, schema, options)?);
    Ok(statements)
}

/// The statements keeping the referenced side of `key`, its columns read from
/// `written` and its rows hidden or not as `schema` holds them, under the
/// names `rename` gives its tables, every action for a key into rows a policy
/// may hide, the actions writing rows [`runs_actions`] runs as triggers and
/// what runs in PostgreSQL's order for any other.
fn referenced_side(
    key: &Key<'_>,
    written: &ParserDB,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
    rename: Option<Rename<'_>>,
    emit: WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let hidden = hidden_rows(key.constraint, schema, options)?;
    let hides = hidden.is_some();
    let (runs, past_guards) = match resolve_translation_table(schema, &key.table.name)? {
        Some(child) => {
            (
                runs_actions(child, key.constraint, schema, options)?,
                acts_past_guards(child, key.constraint, schema, options)?,
            )
        }
        None => (false, false),
    };
    let ordered = if hides { [false; 2] } else { key.ordered(schema, options)? };
    if (!hides && !runs && !ordered.contains(&true)) || key.references_withheld(schema, options)? {
        return Ok(Vec::new());
    }
    let names = key.names(rename);
    if let Some((_, policies)) = hidden {
        emit(TranslationWarning::HiddenReferencedRows {
            name: key.name().to_owned(),
            table: names.child.clone(),
            referenced: names.parent.clone(),
            policies,
        });
    }
    refuse_cycle(key, hides, past_guards, schema, options)?;
    let parent_backed = hides || references_table_with_backing(schema, key.constraint, options)?;
    let parts = Parts::of(key, written, written, parent_backed, options, rename)?;
    let derived = options.get_server_derived_write_function();
    let mut statements = Vec::new();
    let mut queued = Vec::new();
    for ((event, action), ordered) in key.actions().into_iter().zip(ordered) {
        if !(hides || ordered || (runs && writes_rows(action))) {
            continue;
        }
        let (body, refused) = match action {
            ReferentialAction::NoAction | ReferentialAction::Restrict => {
                (
                    raise(&refusal_message(key, &names, event, action, options)?),
                    Some(parts.refused(action == ReferentialAction::NoAction)),
                )
            }
            ReferentialAction::Cascade => (parts.cascade(event), None),
            ReferentialAction::SetNull => {
                (parts.assign(&vec!["NULL".to_string(); parts.columns.len()]), None)
            }
            ReferentialAction::SetDefault => {
                let defaults = parts.defaults(key.table, written, options, emit)?;
                (parts.assign(&defaults), None)
            }
        };
        // A queued check tests its condition when the commit drains it.
        let (body, when) = match refused {
            Some(condition) if key.queues(action) => (format!("{body} WHERE {condition}"), None),
            refused => (body, refused),
        };
        let mut firing = parts.event(event, &body, when, hides || derived.is_some(), options)?;
        if writes_rows(action) {
            if let Some(function) = derived {
                firing.body = marked(firing.body, function, options);
            }
            if past_guards {
                firing.body = definer::as_key_action(firing.body);
            }
        }
        if key.queues(action) {
            queued.push(firing);
        } else {
            let QueuedEvent { table, event: fired, condition, body, .. } = firing;
            statements.push(ast_builder::trigger(
                plain_name(&names.trigger(event)),
                table,
                TriggerPeriod::After,
                fired,
                true,
                condition,
                body,
            ));
        }
    }
    if !queued.is_empty() {
        statements.extend(deferred_constraint::queued(&plain_name(&names.base), queued)?);
    }
    Ok(statements)
}

/// The message refusing `event` under the `NO ACTION` or `RESTRICT` `action`
/// of `key`, as the server's major words it.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] for a `RESTRICT` key when `options`
/// names no server major, since PostgreSQL 18 and earlier majors refuse it
/// with different SQLSTATEs.
fn refusal_message(
    key: &Key<'_>,
    names: &Names,
    event: Event,
    action: ReferentialAction,
    options: &TranslationContext<'_>,
) -> Result<String, Error> {
    let refusal = |sqlstate, setting| {
        format!(
            "{}update or delete on table \"{}\" violates {setting}foreign key constraint \"{}\" on \
             table \"{}\"",
            message_prefix(sqlstate),
            names.parent,
            key.name(),
            names.child,
        )
    };
    match (action, options.get_postgres_major()) {
        (ReferentialAction::Restrict, Some(major)) if major >= 18 => {
            Ok(refusal(sqlstate::pg::RESTRICT_VIOLATION, "RESTRICT setting of "))
        }
        (ReferentialAction::Restrict, None) => {
            Err(Error::forward_refusal(format!(
                "the foreign key {} of {} is ON {} RESTRICT and runs as a trigger on the replica, \
                 which refuses its writes as the server does, and PostgreSQL 18 refuses them as \
                 restrict_violation (23001) where earlier majors refuse them as \
                 foreign_key_violation (23503). Name the server's major with with_postgres_major.",
                key.name(),
                names.child,
                event.keyword(),
            )))
        }
        _ => Ok(refusal(sqlstate::pg::FOREIGN_KEY_VIOLATION, "")),
    }
}

/// One node of the walk over the actions writing rows: an event on a table,
/// and for an update the columns it writes.
#[derive(Clone, PartialEq, Eq)]
struct Firing<'s> {
    table: &'s CreateTable,
    event: Event,
    columns: Vec<String>,
}

/// Refuses `key` when the rows its actions write lead, through the actions of
/// the keys `schema` holds, back to the event that fires its own trigger,
/// which SQLite does not fire twice in one chain. `hides` tells a key into
/// rows a policy may hide, and `past_guards` one whose actions write past its
/// referencing table's guards, from one running in PostgreSQL's order.
///
/// A key referencing its own table is exempt on each event its `CASCADE`
/// action takes, whose trigger carries it through every descendant itself,
/// on a delete through every key of the table into itself that cascades one.
fn refuse_cycle(
    key: &Key<'_>,
    hides: bool,
    past_guards: bool,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<(), Error> {
    let Some(parent) = key.parent(schema)? else { return Ok(()) };
    let index = KeyIndex::of(schema, options)?;
    let graph = index.graph(schema)?;
    let references_itself = core::ptr::eq(parent, key.table);
    let referenced = key.referenced_columns(schema)?;
    for (event, action) in key.actions() {
        if !writes_rows(action) {
            continue;
        }
        let start = Firing { table: parent, event, columns: referenced.to_vec() };
        let first = written_by(key, event, action);
        let cascades_itself = references_itself && action == ReferentialAction::Cascade;
        let carried = |from: &Firing<'_>, held: &Key<'_>| {
            cascades_itself
                && from.event == event
                && match event {
                    Event::Delete => {
                        core::ptr::eq(from.table, key.table)
                            && core::ptr::eq(held.table, key.table)
                            && held.constraint.on_delete == Some(ReferentialAction::Cascade)
                    }
                    Event::Update => core::ptr::eq(held.constraint, key.constraint),
                }
        };
        let mut path = vec![
            last_ident_value_or_display(&parent.name),
            last_ident_value_or_display(&first.table.name),
        ];
        let mut seen = Vec::new();
        let returns = !cascades_itself && first.fires(&start);
        let walk = Walk { graph: &graph, carried: &carried, options };
        if returns || walk.reaches(&first, &start, &mut seen, &mut path)? {
            let child = last_ident_value_or_display(&key.table.name);
            let (reason, remedy) = if options.get_server_derived_write_function().is_some() {
                ("writes rows the server derives, which the replica marks as it writes them", None)
            } else if hides {
                (
                    "references rows a policy may hide from the acting role",
                    Some(format!(
                        "read every row of {}",
                        last_ident_value_or_display(&parent.name)
                    )),
                )
            } else if past_guards {
                ("writes rows the acting role may not write itself", Some(format!("write {child}")))
            } else {
                ("runs in PostgreSQL's order with its referenced table's triggers", None)
            };
            let remedy =
                remedy.map_or_else(String::new, |remedy| format!(", or let the role {remedy}"));
            return Err(Error::forward_refusal(format!(
                "the foreign key {} of {child} {reason}, so the replica keeps its actions as \
                 triggers, and its ON {} action leads back to its own trigger through {}. SQLite \
                 fires a trigger once in a chain, so the replica cannot carry the actions through \
                 as PostgreSQL does. Break the cycle of actions writing rows{remedy}.",
                key.name(),
                event.keyword(),
                path.join(" -> "),
            )));
        }
    }
    Ok(())
}

/// The event `action` of `key`, taken on `event` of its referenced table,
/// fires on its referencing table.
fn written_by<'s>(key: &Key<'s>, event: Event, action: ReferentialAction) -> Firing<'s> {
    if event == Event::Delete && action == ReferentialAction::Cascade {
        return Firing { table: key.table, event: Event::Delete, columns: Vec::new() };
    }
    let columns = key.constraint.columns.iter().map(|column| column.value.clone()).collect();
    Firing { table: key.table, event: Event::Update, columns }
}

impl Firing<'_> {
    /// Whether these written rows fire the trigger `target` stands for.
    fn fires(&self, target: &Firing<'_>) -> bool {
        self.event == target.event && self.acts_on(target.table, &target.columns)
    }

    /// Whether these written rows are an event a key into the `referenced`
    /// columns of `parent` acts on.
    fn acts_on(&self, parent: &CreateTable, referenced: &[String]) -> bool {
        core::ptr::eq(self.table, parent)
            && (self.event == Event::Delete
                || referenced.iter().any(|column| {
                    self.columns.iter().any(|written| written.eq_ignore_ascii_case(column))
                }))
    }
}

/// A walk over the actions writing rows of the keys of `graph` whose
/// referenced table the replica holds. A key is skipped where `carried`
/// answers true for it on the rows written, since the trigger the walk starts
/// from carries it through every descendant at once.
struct Walk<'w, 's, 'o> {
    graph: &'w Graph<'w, 's>,
    carried: &'w dyn Fn(&Firing<'_>, &Key<'_>) -> bool,
    options: &'w TranslationContext<'o>,
}

impl<'s> Walk<'_, 's, '_> {
    /// Whether the rows the actions write from `from` lead back to `target`,
    /// recording the tables passed in `path`.
    ///
    /// # Errors
    ///
    /// Fails as [`OffReplica::of`] does.
    fn reaches(
        &self,
        from: &Firing<'s>,
        target: &Firing<'s>,
        seen: &mut Vec<Firing<'s>>,
        path: &mut Vec<String>,
    ) -> Result<bool, Error> {
        if seen.contains(from) {
            return Ok(false);
        }
        seen.push(from.clone());
        for (position, referenced) in self.graph.referencing(from.table) {
            if !from.acts_on(from.table, referenced) {
                continue;
            }
            let held = self.graph.key(*position);
            if (self.carried)(from, &held)
                || OffReplica::referenced_by(held.constraint, self.graph.schema, self.options)?
                    .is_some()
            {
                continue;
            }
            let action = match from.event {
                Event::Delete => held.constraint.on_delete,
                Event::Update => held.constraint.on_update,
            }
            .unwrap_or(ReferentialAction::NoAction);
            if !writes_rows(action) {
                continue;
            }
            let next = written_by(&held, from.event, action);
            path.push(last_ident_value_or_display(&next.table.name));
            if next.fires(target) || self.reaches(&next, target, seen, path)? {
                return Ok(true);
            }
            path.pop();
        }
        Ok(false)
    }
}

/// The deferred checks the keys of `table`, as `schema` holds it, queue for
/// the commit drain.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn deferred_checks(
    table: &CreateTable,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Vec<DeferredTrigger>, Error> {
    let mut checks = Vec::new();
    for key in Key::of(table, schema, options)? {
        let events = key.queued_events();
        if events.is_empty()
            || hidden_rows(key.constraint, schema, options)?.is_none()
            || key.references_withheld(schema, options)?
        {
            continue;
        }
        checks.push(key.names(None).deferred_check(events));
    }
    Ok(checks)
}

/// The statements dropping what keeps the referenced side of the keys of
/// `table`, as `written` holds it, every key's or, given `columns`, those of
/// the keys reading one of them, which PostgreSQL drops with the column.
/// Without `columns` the batch drops the table, whose triggers the batch's
/// trigger catalog no longer holds.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn dropped(
    table: &ObjectName,
    columns: Option<&[Ident]>,
    written: &ParserDB,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Vec<Statement>, Error> {
    let mut drops = Vec::new();
    for key in Key::of_named(table, written, options)? {
        let reads_dropped = |dropped: &[Ident]| {
            key.constraint
                .columns
                .iter()
                .any(|column| dropped.iter().any(|gone| same_identifier(column, gone)))
        };
        if !columns.is_none_or(reads_dropped) {
            continue;
        }
        let triggers = match columns {
            Some(_) => key.keeps_triggers(schema, options)?,
            None => key.could_keep_triggers(schema, options)?,
        };
        if triggers {
            drops.extend(key.drops());
        }
    }
    drops.extend(body_statement_keys::dropped(table, columns, written, options)?);
    Ok(drops)
}

/// The statements moving the referenced sides of the keys the table `rename`
/// names declares, as the drops to run before the rename and the triggers to
/// create after it.
///
/// A key into the table needs no move. A policy hiding its rows puts the table
/// under row security, whose rename is refused, and the triggers of any other
/// key sit on the table, which SQLite renames with them, and name only the
/// table writing the action.
///
/// # Errors
///
/// Fails as [`declared`] does.
pub(crate) fn moved(
    rename: Rename<'_>,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<(Vec<Statement>, Vec<Statement>), Error> {
    let written = options.written_schema().unwrap_or(schema);
    let (mut drops, mut creates) = (Vec::new(), Vec::new());
    for key in Key::of_named(rename.from, written, options)? {
        if !key.keeps_triggers(schema, options)? {
            continue;
        }
        drops.extend(key.drops());
        creates.extend(referenced_side(&key, written, schema, options, Some(rename), &mut |_| {})?);
    }
    let (capture_drops, capture_creates) = body_statement_keys::moved(rename, schema, options)?;
    drops.extend(capture_drops);
    creates.extend(capture_creates);
    Ok((drops, creates))
}

/// The triggers keeping referenced sides that `schema` holds, those on the
/// SQLite table `owner` names when given.
///
/// # Errors
///
/// Fails as [`declared`] does.
pub(crate) fn triggers_on(
    owner: Option<&str>,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Vec<Statement>, Error> {
    let mut triggers = Vec::new();
    for key in Key::all(schema, options)? {
        for statement in referenced_side(&key, schema, schema, options, None, &mut |_| {})? {
            let Statement::CreateTrigger(trigger) = &statement else { continue };
            let table = last_ident_value_or_display(&trigger.table_name).to_ascii_lowercase();
            if owner.is_none_or(|owner| owner == table) {
                triggers.push(statement);
            }
        }
    }
    triggers.extend(body_statement_keys::triggers_on(owner, schema, options)?);
    Ok(triggers)
}

/// The tables and columns a referenced-side trigger reads, quoted for SQLite.
#[derive(PartialEq)]
struct Parts {
    /// The table holding the referencing rows.
    referencing: String,
    /// The backing table holding the referenced rows, qualified with `main`
    /// when a temporary table shadows it.
    referenced: ObjectName,
    /// Whether the key references its own table.
    itself: bool,
    /// The referencing and referenced columns of each key of the referencing
    /// table into itself whose `ON DELETE CASCADE` deletes rows, empty when
    /// the key references another table.
    deleting_keys: Vec<(Vec<String>, Vec<Ident>)>,
    /// The referencing columns, as declared.
    names: Vec<String>,
    /// The referencing columns.
    columns: Vec<String>,
    /// The referenced columns, in the order of `columns`.
    referenced_columns: Vec<Ident>,
    /// The columns an update of the referenced table names to fire the key's
    /// triggers when they are not `referenced_columns`, empty when every
    /// update fires them.
    fired: Option<Vec<Ident>>,
}

impl Parts {
    /// The parts of `key`, its columns read from `written`, its referenced
    /// rows held in a backing table when `parent_backed`.
    fn of(
        key: &Key<'_>,
        written: &ParserDB,
        replica: &ParserDB,
        parent_backed: bool,
        options: &TranslationContext<'_>,
        rename: Option<Rename<'_>>,
    ) -> Result<Self, Error> {
        let table = &key.table.name;
        let mut referencing =
            renamed(&normalize_schema_qualified_object_name_for_sqlite(written, table)?, rename);
        if names_table_with_backing(replica, table, options)? {
            referencing = append_suffix(&referencing, options.get_rls_table_suffix());
        }
        let parent = key.held.referenced_table(written)?;
        let mut referenced_name = renamed(&sqlite_table_name(replica, parent)?, rename);
        if parent_backed {
            referenced_name = append_suffix(&referenced_name, options.get_rls_table_suffix());
        }
        let names: Vec<String> =
            key.constraint.columns.iter().map(|column| column.value.clone()).collect();
        let referenced_columns: Vec<Ident> =
            key.referenced_columns(written)?.iter().map(|column| quoted_ident(column)).collect();
        let fired = update_of(&referenced_columns, parent, written, options)?;
        let itself = core::ptr::eq(parent, key.table);
        let mut deleting_keys = Vec::new();
        if itself {
            for held in Key::of(key.table, written, options)? {
                if held.constraint.on_delete == Some(ReferentialAction::Cascade)
                    && held.parent(written)?.is_some_and(|parent| core::ptr::eq(parent, key.table))
                {
                    let columns = held
                        .constraint
                        .columns
                        .iter()
                        .map(|column| quoted_ident(&column.value).to_string())
                        .collect();
                    let referenced = held
                        .referenced_columns(written)?
                        .iter()
                        .map(|column| quoted_ident(column))
                        .collect();
                    deleting_keys.push((columns, referenced));
                }
            }
        }
        Ok(Self {
            referencing: quoted_name(&referencing),
            referenced: ObjectName::from(
                referenced_name
                    .0
                    .iter()
                    .filter_map(ObjectNamePart::as_ident)
                    .map(|part| quoted_ident(&part.value))
                    .collect::<Vec<_>>(),
            ),
            itself,
            deleting_keys,
            columns: names.iter().map(|name| quoted_ident(name).to_string()).collect(),
            names,
            referenced_columns,
            fired,
        })
    }

    /// Whether the referencing rows sit in the referenced table.
    const fn references_itself(&self) -> bool {
        self.itself
    }

    /// The referencing rows of the referenced row as it stood, `OLD`.
    fn referencing_old(&self) -> String {
        self.columns
            .iter()
            .zip(&self.referenced_columns)
            .map(|(column, referenced)| format!("{column} = OLD.{referenced}"))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// Whether a referencing row remains, and, `again`, no referenced row
    /// holds the key once more.
    fn refused(&self, again: bool) -> String {
        let remaining =
            format!("EXISTS (SELECT 1 FROM {} WHERE {})", self.referencing, self.referencing_old());
        if again {
            let held = self
                .referenced_columns
                .iter()
                .map(|column| format!("{column} = OLD.{column}"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!("{remaining} AND NOT EXISTS (SELECT 1 FROM {} WHERE {held})", self.referenced)
        } else {
            remaining
        }
    }

    /// Deletes the referencing rows, every descendant when they sit in the
    /// referenced table, or moves them to the new key, with every descendant
    /// whose own key moves along.
    fn cascade(&self, event: Event) -> String {
        match event {
            Event::Delete if self.references_itself() => self.delete_descendants(),
            Event::Delete => {
                format!("DELETE FROM {} WHERE {};", self.referencing, self.referencing_old())
            }
            Event::Update if self.references_itself() && self.rekeys_descendants() => {
                self.update_descendants()
            }
            Event::Update => {
                let values: Vec<String> =
                    self.referenced_columns.iter().map(|column| format!("NEW.{column}")).collect();
                self.assign(&values)
            }
        }
    }

    /// The position among the referencing columns of the referenced column
    /// at `position`, when the key writes it.
    fn written_position(&self, position: usize) -> Option<usize> {
        let referenced = &self.referenced_columns[position].value;
        self.names.iter().position(|name| name.eq_ignore_ascii_case(referenced))
    }

    /// Whether moving a referencing row to a new key moves its own key.
    fn rekeys_descendants(&self) -> bool {
        (0..self.referenced_columns.len()).any(|position| self.written_position(position).is_some())
    }

    /// Moves the referencing rows of `OLD` to `NEW` and, row by row, those of
    /// each referencing row whose own key moves with it.
    fn update_descendants(&self) -> String {
        let count = self.referenced_columns.len();
        let old: Vec<String> =
            (1..=count).map(|position| format!("pg2sqlite_old_{position}")).collect();
        let new: Vec<String> =
            (1..=count).map(|position| format!("pg2sqlite_new_{position}")).collect();
        let keys = |row: &str| {
            self.referenced_columns
                .iter()
                .map(|column| format!("{row}.{column}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let moved_keys: Vec<String> = self
            .referenced_columns
            .iter()
            .enumerate()
            .map(|(position, column)| {
                match self.written_position(position) {
                    Some(written) => format!("moved.{}", new[written]),
                    None => format!("child.{column}"),
                }
            })
            .collect();
        let referencing = |row: &str| {
            self.columns
                .iter()
                .zip(&old)
                .map(|(column, output)| format!("{row}.{column} = moved.{output}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let moves = self
            .referenced_columns
            .iter()
            .enumerate()
            .filter_map(|(position, column)| {
                let written = self.written_position(position)?;
                Some(format!("child.{column} IS NOT moved.{}", new[written]))
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let assignments = self
            .columns
            .iter()
            .zip(&new)
            .map(|(column, output)| format!("{column} = moved.{output}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "UPDATE {table} SET {assignments} FROM (WITH RECURSIVE moved({outputs}) AS (SELECT \
             {old_keys}, {new_keys} UNION SELECT {child_keys}, {moved_keys} FROM {table} AS child \
             JOIN moved ON {joined} WHERE {moves}) SELECT {outputs} FROM moved) AS moved WHERE \
             {updated};",
            table = self.referencing,
            outputs = old.iter().chain(&new).map(String::as_str).collect::<Vec<_>>().join(", "),
            old_keys = keys("OLD"),
            new_keys = keys("NEW"),
            child_keys = keys("child"),
            moved_keys = moved_keys.join(", "),
            joined = referencing("child"),
            updated = referencing(&self.referencing),
        )
    }

    /// Deletes the referencing rows of `OLD` and, row by row, the rows
    /// referencing theirs through any of the deleting keys.
    ///
    /// A row is matched by the referencing columns of the key it reaches a
    /// deleted row through, since its own referenced columns may be `NULL`.
    fn delete_descendants(&self) -> String {
        let mut carried: Vec<&Ident> = Vec::new();
        for column in self.deleting_keys.iter().flat_map(|(_, referenced)| referenced) {
            if !carried.iter().any(|held| held.value.eq_ignore_ascii_case(&column.value)) {
                carried.push(column);
            }
        }
        let outputs: Vec<String> =
            (1..=carried.len()).map(|position| format!("pg2sqlite_key_{position}")).collect();
        let output = |column: &Ident| {
            carried
                .iter()
                .zip(&outputs)
                .find(|(held, _)| held.value.eq_ignore_ascii_case(&column.value))
                .map(|(_, output)| output.as_str())
                .expect("every referenced column is carried")
        };
        let row = |row: &str| {
            carried.iter().map(|column| format!("{row}{column}")).collect::<Vec<_>>().join(", ")
        };
        let joined = self
            .deleting_keys
            .iter()
            .map(|(columns, referenced)| {
                let matched = columns
                    .iter()
                    .zip(referenced)
                    .map(|(column, referenced)| {
                        format!("child.{column} = doomed.{}", output(referenced))
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                format!("({matched})")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let tuple = |items: &[String]| {
            if items.len() == 1 { items.concat() } else { format!("({})", items.join(", ")) }
        };
        let reached = self
            .deleting_keys
            .iter()
            .map(|(columns, referenced)| {
                format!(
                    "{} IN (WITH RECURSIVE doomed({outputs}) AS (SELECT {keys} FROM {table} \
                     WHERE {old} UNION SELECT {child_keys} FROM {table} AS child JOIN doomed ON \
                     {joined}) SELECT {} FROM doomed)",
                    tuple(columns),
                    referenced.iter().map(output).collect::<Vec<_>>().join(", "),
                    outputs = outputs.join(", "),
                    keys = row(""),
                    table = self.referencing,
                    old = self.referencing_old(),
                    child_keys = row("child."),
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        format!(
            "DELETE FROM {table} WHERE {old} OR {reached};",
            table = self.referencing,
            old = self.referencing_old(),
        )
    }

    /// Sets the referencing columns of the referencing rows to `values`.
    fn assign(&self, values: &[String]) -> String {
        let assignments: Vec<String> = self
            .columns
            .iter()
            .zip(values)
            .map(|(column, value)| format!("{column} = {value}"))
            .collect();
        format!(
            "UPDATE {} SET {} WHERE {};",
            self.referencing,
            assignments.join(", "),
            self.referencing_old()
        )
    }

    /// The translated defaults of the referencing columns of `table`, `NULL`
    /// for a column declaring none.
    fn defaults(
        &self,
        table: &CreateTable,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
        emit: WarningSink<'_>,
    ) -> Result<Vec<String>, Error> {
        let scope = crate::options::table_column_scope(Some(table), schema);
        let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
        let options = scoped.as_ref().unwrap_or(options).without_subqueries();
        let mut defaults = Vec::with_capacity(self.columns.len());
        for name in &self.names {
            let default = match table
                .column(name, schema, COLUMN_LOOKUP_CASE)?
                .and_then(|column| column.default_expression())
            {
                Some(expr) => {
                    parenthesize_default(expr.translate_with_warnings(schema, &options, emit)?)
                        .to_string()
                }
                None => "NULL".to_string(),
            };
            defaults.push(default);
        }
        Ok(defaults)
    }

    /// The firing of `event` on the referenced table running `body` when
    /// `when` holds, for an update only when it moves the key, and,
    /// `delivered_skips`, only for a write the delivery function does not mark
    /// as the server's.
    fn event(
        &self,
        event: Event,
        body: &str,
        when: Option<String>,
        delivered_skips: bool,
        options: &TranslationContext<'_>,
    ) -> Result<QueuedEvent, Error> {
        let mut conditions: Vec<String> = delivery_condition_expr(None, options)
            .filter(|_| delivered_skips)
            .map(|guard| guard.to_string())
            .into_iter()
            .collect();
        let fired = match event {
            Event::Delete => TriggerEvent::Delete,
            Event::Update => {
                conditions.push(format!(
                    "({})",
                    self.referenced_columns
                        .iter()
                        .map(|column| format!("OLD.{column} IS NOT NEW.{column}"))
                        .collect::<Vec<_>>()
                        .join(" OR ")
                ));
                TriggerEvent::Update(
                    self.fired.as_ref().unwrap_or(&self.referenced_columns).clone(),
                )
            }
        };
        conditions.extend(when);
        let condition = if conditions.is_empty() {
            None
        } else {
            Some(sqlite(&conditions.join(" AND "), |parser| parser.parse_expr())?)
        };
        Ok(QueuedEvent {
            table: self.referenced.clone(),
            kind: event.deferred(),
            event: fired,
            condition,
            body: sqlite(body, |parser| parser.parse_statements())?,
        })
    }
}

/// `text`, which this module writes, parsed by `parse` as SQLite.
fn sqlite<T>(
    text: &str,
    parse: impl FnOnce(&mut Parser<'_>) -> Result<T, ParserError>,
) -> Result<T, Error> {
    Parser::new(&SQLiteDialect {})
        .try_with_sql(text)
        .and_then(|mut parser| parse(&mut parser))
        .map_err(|error| {
            Error::forward_refusal(format!(
                "the trigger keeping a foreign key reads `{text}`, which fails to parse: {error}"
            ))
        })
}

/// `name` as one quoted identifier, named as SQLite names it unqualified.
fn quoted_name(name: &ObjectName) -> String {
    quoted_ident(&last_ident_value_or_display(name)).to_string()
}

fn plain_name(name: &str) -> ObjectName {
    ObjectName::from(vec![quoted_ident(name)])
}

/// The statement `RAISE`ing `message`.
fn raise(message: &str) -> String {
    format!("SELECT RAISE(ABORT, {})", string_literal(message))
}

/// `text` as a SQL string literal.
fn string_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
