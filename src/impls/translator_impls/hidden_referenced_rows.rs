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
//! Under
//! [`with_runtime_role_function`](crate::options::Pg2SqliteOptions::with_runtime_role_function)
//! one replica layout serves roles that hold every referenced row and roles
//! that do not. A key between two tables then keeps its referencing check as
//! triggers on the referencing table, which skip the roles named as not
//! holding every row and column it references. A key into its own table leaves
//! that check to the server for every role, since a row trigger would refuse a
//! statement writing a row ahead of the one it references.
//!
//! A key also runs its check or action as a trigger where SQLite's own key
//! would run it out of PostgreSQL's order with the referenced table's other
//! triggers, as [`firing_order`] decides.

use alloc::{borrow::Cow, collections::BTreeMap, rc::Rc};
use core::cell::OnceCell;

use sql_traits::{
    structs::ConstraintDeferral,
    traits::{ColumnLike, DatabaseLike, ForeignKeyLike, TableLike},
};
use sqlparser::{
    ast::{
        AlterTable, AlterTableOperation, ColumnDef, ColumnOption, DeferrableInitial, Expr,
        ForeignKeyConstraint, Ident, ObjectName, ObjectNamePart, ReferentialAction, Statement,
        TableConstraint, TriggerEvent, TriggerPeriod,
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
            COLUMN_LOOKUP_CASE, append_suffix, declared_column_ident, last_ident_value_or_display,
            normalize_schema_qualified_object_name_for_sqlite, quoted_ident, resolve_key_parent,
            resolve_translation_table, sqlite_table_name, stored_table_name, target_object_name,
        },
        privileges::{
            RoleTable, has_backing_table, names_table_with_backing, references_table_with_backing,
        },
        role_set::{RoleSet, role_case},
        session_variable,
        translator_impls::{
            column_option::parenthesize_default,
            create_trigger::merge_conditions,
            deferred_constraint::{self, DeferredEvent, DeferredTrigger, QueuedEvent},
            definer,
            generated_update::update_of,
            off_replica::OffReplica,
            overlay,
            rls::{delivery_condition_expr, hiding_policies, roles_missing_rows},
            withheld::Withheld,
            writer_check::owner_differs,
        },
    },
    options::TranslationContext,
    sqlstate::message_prefix,
    traits::translator::TranslatorWithContext,
    warnings::{TranslationWarning, WarningSink},
};

pub(crate) mod body_statement_keys;
mod firing_order;

type ForeignKey<DB> = <DB as DatabaseLike>::ForeignKey;

/// What every object keeping a referenced side carries in its name.
const MARKER: &str = "_pg2sqlite_key";

/// A table with the names of the policies that may hide its rows.
type HiddenRows<'s, DB> = (&'s <DB as sql_traits::traits::DatabaseLike>::Table, Rc<[String]>);

/// The policies on the table `target` names that may hide its rows from
/// the acting role, with the table, or `None` when no acting role is named,
/// the replica leaves every foreign key to the server, `target` names no
/// table, the table is left off the replica, or the role reads every row of
/// it.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] and [`hiding_policies`] do.
pub(crate) fn hidden_rows<'s, DB: sql_traits::traits::DatabaseLike>(
    target: &ObjectName,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<HiddenRows<'s, DB>>, Error> {
    if options.is_foreign_keys_omitted()
        || session_variable::first_served(schema, options)?.is_none()
    {
        return Ok(None);
    }
    let Some(table) = resolve_key_parent(schema, target)? else { return Ok(None) };
    if OffReplica::of_table(table, schema, options)?.is_some() {
        return Ok(None);
    }
    Ok(hiding_policies(table, schema, options)?.map(|policies| (table, policies)))
}

/// A key whose referenced rows some acting role may not hold in full, which
/// SQLite therefore keeps no foreign key for.
struct UnheldKey<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The referenced table.
    parent: &'s DB::Table,
    /// The `SELECT` policies that may hide its rows, `None` when the roles
    /// lack `SELECT` alone.
    policies: Option<Rc<[String]>>,
    /// The roles whose replica may lack a row or a column the key references.
    lifted: RoleSet,
}

impl<'s, DB: sql_traits::traits::DatabaseLike> UnheldKey<'s, DB> {
    /// The key referencing the columns `referenced` of `target`, or its
    /// primary key when they are none. `None` when every acting role holds
    /// what it references, and when no acting role is named, the replica
    /// leaves every foreign key to the server, `target` names no table or the
    /// table is left off the replica.
    ///
    /// # Errors
    ///
    /// Fails as [`hidden_rows`] does.
    fn of<'name>(
        target: &ObjectName,
        referenced: impl Iterator<Item = (&'name str, bool)>,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        if options.is_foreign_keys_omitted()
            || session_variable::first_served(schema, options)?.is_none()
        {
            return Ok(None);
        }
        let Some(parent) = resolve_key_parent(schema, target)? else { return Ok(None) };
        if OffReplica::of_table(parent, schema, options)?.is_some() {
            return Ok(None);
        }
        let grants = RoleTable::acting(parent, schema, options)?;
        let mut lifted = grants.reading_none();
        if let Some(refused) = Withheld::of(parent, schema, &grants)?.refused_among(referenced) {
            lifted = lifted.union(&refused);
        }
        if let Some(missing) = roles_missing_rows(parent, schema, options)? {
            lifted = lifted.union(&missing);
        }
        if lifted.is_none() {
            return Ok(None);
        }
        Ok(Some(Self { parent, policies: hiding_policies(parent, schema, options)?, lifted }))
    }

    /// Whether triggers on `child`, the referencing table, check the key for
    /// the roles holding what it references.
    fn is_checked(&self, child: &DB::Table, options: &TranslationContext<'_, DB>) -> bool {
        !self.lifted.is_every()
            && stored_table_name(child) != stored_table_name(self.parent)
            && !overlay::is_overlaid(child, options)
            && !overlay::is_overlaid(self.parent, options)
    }

    /// What reports the check of the key `name` left to the server.
    fn warning(
        self,
        name: &str,
        names: &Names,
        options: &TranslationContext<'_, DB>,
    ) -> TranslationWarning {
        if let Some(policies) = self.policies {
            return TranslationWarning::HiddenReferencedRows {
                name: name.to_owned(),
                table: names.child.clone(),
                referenced: names.parent.clone(),
                policies: policies.to_vec(),
            };
        }
        let roles: Vec<&str> = options
            .get_deployment()
            .into_iter()
            .flat_map(|deployment| {
                self.lifted.held().filter_map(|position| deployment.acting_roles().nth(position))
            })
            .collect();
        TranslationWarning::LeftToServer {
            construct: "FOREIGN KEY".to_owned(),
            name: name.to_owned(),
            table: names.child.clone(),
            reason: format!(
                "it references columns of {} that {} cannot read",
                names.parent,
                roles.join(", ")
            ),
        }
    }
}

/// Whether a key referencing the columns `referenced` of `target` emits no
/// SQLite foreign key, since that table is left off the replica or some acting
/// role may not hold every row and column the key references.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn no_sqlite_key<'name, DB: sql_traits::traits::DatabaseLike>(
    target: &ObjectName,
    referenced: impl Iterator<Item = (&'name str, bool)>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    Ok(OffReplica::referenced_by(target, schema, options)?.is_some()
        || UnheldKey::of(target, referenced, schema, options)?.is_some())
}

/// Whether the replica checks that a row of `child` has the row it references
/// in `target`, a table it holds, for some acting role.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn checks_referencing_rows<'name, DB: sql_traits::traits::DatabaseLike>(
    child: &DB::Table,
    target: &ObjectName,
    referenced: impl Iterator<Item = (&'name str, bool)>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    Ok(UnheldKey::of(target, referenced, schema, options)?
        .is_none_or(|key| key.is_checked(child, options)))
}

/// Whether the replica guards the writes reaching `table`, as it does for a
/// table under row-level security and one the acting role may not write in
/// full, `false` for a table left off the replica.
fn guards_writes<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if OffReplica::of_table(table, schema, options)?.is_some() {
        return Ok(false);
    }
    if has_backing_table(table, schema, options)? {
        return Ok(true);
    }
    Ok(!RoleTable::acting(table, schema, options)?.writes_everything())
}

/// Whether `actions`, which `child` declares, write rows past the
/// guards of `child` as triggers, run under a key action frame. They do where
/// the replica guards the writes reaching `child`, and where they fire an
/// invoker trigger on `child` that has to run, or update rows a check has to
/// judge, as an owner other than the acting role, which SQLite's own action
/// cannot tell from the role's write.
fn acts_past_guards<DB: sql_traits::traits::DatabaseLike>(
    child: &DB::Table,
    target: &ObjectName,
    actions: [ReferentialAction; 2],
    columns: impl Iterator<Item = Ident>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if !writes_referencing_rows(actions)
        || !(guards_writes(child, schema, options)?
            || fires_owned_triggers(child, actions, columns, schema, options)?
            || updates_checked_rows(child, actions, schema, options)?)
    {
        return Ok(false);
    }
    runs_as_triggers(child, target, schema, options)
}

/// Whether an action in `actions` writes referencing rows.
fn writes_referencing_rows(actions: [ReferentialAction; 2]) -> bool {
    actions.into_iter().any(writes_rows)
}

/// Whether the replica runs `actions` writing rows, which `child`
/// declares, as triggers on the referenced table: those writing rows past the
/// guards of `child`, and every one under
/// [`with_server_derived_write_function`](crate::options::Pg2SqliteOptions::with_server_derived_write_function),
/// which marks their writes as the server's.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn runs_actions<'name, DB: sql_traits::traits::DatabaseLike>(
    child: &DB::Table,
    target: &ObjectName,
    actions: [ReferentialAction; 2],
    columns: impl Iterator<Item = Ident>,
    referenced: impl Iterator<Item = (&'name str, bool)>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if options.get_server_derived_write_function().is_none() {
        return acts_past_guards(child, target, actions, columns, schema, options);
    }
    Ok(writes_referencing_rows(actions)
        && Withheld::referenced_by(target, referenced, schema, options)?.is_empty()
        && runs_as_triggers(child, target, schema, options)?)
}

/// Whether the replica runs the actions of a key referencing `target`, which
/// `child` declares, as triggers once they write rows past the guards of
/// `child`.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
fn runs_as_triggers<DB: sql_traits::traits::DatabaseLike>(
    child: &DB::Table,
    target: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if hidden_rows(target, schema, options)?.is_some() {
        return Ok(true);
    }
    Ok(!options.is_foreign_keys_omitted()
        && OffReplica::referenced_by(target, schema, options)?.is_none()
        && !overlay::is_overlaid(child, options)
        && !resolve_key_parent(schema, target)?
            .is_some_and(|parent| overlay::is_overlaid(parent, options)))
}

/// Whether the actions `on_delete` and `on_update` writing rows of `child` fire
/// an invoker trigger that runs as an owner of `child` other than the acting
/// role.
fn fires_owned_triggers<DB: sql_traits::traits::DatabaseLike>(
    child: &DB::Table,
    [on_delete, on_update]: [ReferentialAction; 2],
    columns: impl Iterator<Item = Ident>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let mut events = Vec::new();
    if on_delete == ReferentialAction::Cascade {
        events.push(TriggerEvent::Delete);
    }
    if (on_delete != ReferentialAction::Cascade && writes_rows(on_delete)) || writes_rows(on_update)
    {
        events.push(TriggerEvent::Update(columns.collect()));
    }
    if events.is_empty() || definer::action_owner(child, schema, options)?.is_none() {
        return Ok(false);
    }
    Ok(definer::invoker_triggers(child, schema, options)?
        .into_iter()
        .any(|trigger| definer::fires_on(&trigger.events, &events)))
}

/// Whether an action in `actions` updates rows of `child` that its owner, other
/// than the acting role, checks differently.
fn updates_checked_rows<DB: sql_traits::traits::DatabaseLike>(
    child: &DB::Table,
    actions: [ReferentialAction; 2],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if !updates_rows(actions) {
        return Ok(false);
    }
    match definer::action_owner(child, schema, options)? {
        Some(owner) => owner_differs(child, owner, schema, options),
        None => Ok(false),
    }
}

/// Whether an action in `actions` updates referencing rows.
fn updates_rows([on_delete, on_update]: [ReferentialAction; 2]) -> bool {
    writes_rows(on_update) || (on_delete != ReferentialAction::Cascade && writes_rows(on_delete))
}

/// Whether a foreign key action updates rows of `table` past its guards.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn receives_key_updates<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    receives_actions(table, updates_rows, schema, options)
}

/// Whether a foreign key action writes `table` past its guards.
///
/// # Errors
///
/// Fails as [`hidden_rows`] does.
pub(crate) fn receives_key_actions<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    receives_actions(table, writes_referencing_rows, schema, options)
}

/// Whether the actions of a key of `table` that `counted` holds for write it
/// past its guards.
fn receives_actions<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    counted: fn([ReferentialAction; 2]) -> bool,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    for key in Key::of(table, schema, options)? {
        let actions = [key.constraint.on_delete(schema), key.constraint.on_update(schema)];
        if counted(actions)
            && acts_past_guards(
                table,
                &target_object_name(&key.constraint.referenced_table_name()),
                actions,
                key.constraint.host_columns(schema)?.map(declared_column_ident),
                schema,
                options,
            )?
        {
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
pub(crate) fn sqlite_actions<DB: sql_traits::traits::DatabaseLike>(
    key: &ForeignKeyConstraint,
    columns: &[Ident],
    table: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<ForeignKeyConstraint>, Error> {
    let Some(child) = resolve_translation_table(schema, table)? else { return Ok(None) };
    let guarded = runs_actions(
        child,
        &key.foreign_table,
        [
            key.on_delete.unwrap_or(ReferentialAction::NoAction),
            key.on_update.unwrap_or(ReferentialAction::NoAction),
        ],
        columns.iter().cloned(),
        key.referred_columns
            .iter()
            .map(|column| (column.value.as_str(), column.quote_style.is_some())),
        schema,
        options,
    )?;
    let restricts_itself = [key.on_delete, key.on_update]
        .contains(&Some(ReferentialAction::Restrict))
        && key.characteristics.is_none_or(|characteristics| {
            characteristics.initially != Some(DeferrableInitial::Deferred)
        })
        && resolve_key_parent(schema, &key.foreign_table)?
            .is_some_and(|parent| core::ptr::eq(parent, child));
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
pub(crate) fn native_actions<'c, DB: sql_traits::traits::DatabaseLike>(
    column: &'c ColumnDef,
    table: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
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
pub(crate) fn key_member<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(ObjectName, bool, String)>, Error> {
    let index = KeyIndex::of(schema, options)?;
    let name = last_ident_value_or_display(name).to_ascii_lowercase();
    let Some(&(position, update)) = index.triggers.get(&name) else { return Ok(None) };
    let key = index.key(schema, position);
    let event = if update { Event::Update } else { Event::Delete };
    let sort = match firing_order::placement(&key, event, schema, options)? {
        firing_order::Placement::Last => firing_order::last_key_sort(position),
        _ => firing_order::key_sort(position),
    };
    Ok(Some((target_object_name(&key.constraint.referenced_table_name()), update, sort)))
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
pub(crate) fn bind_declared_keys<DB: sql_traits::traits::DatabaseLike>(
    statement: &Statement,
    schema: &DB,
) -> Result<Option<Statement>, Error> {
    let mut bound = statement.clone();
    let mut changed = false;
    for key in declared_keys_mut(&mut bound) {
        if let [ObjectNamePart::Identifier(name)] = key.foreign_table.0.as_slice()
            && resolve_translation_table(schema, &key.foreign_table)?
                .is_some_and(TableLike::is_temporary)
        {
            key.foreign_table = ObjectName::from(vec![Ident::new("pg_temp"), name.clone()]);
            changed = true;
        }
    }
    Ok(changed.then_some(bound))
}

/// A foreign key as a schema holds it.
struct Key<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The table declaring the key.
    table: &'s DB::Table,
    /// The key as the schema holds it.
    constraint: &'s ForeignKey<DB>,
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

impl<'s, DB: sql_traits::traits::DatabaseLike> Key<'s, DB> {
    /// Every key `table` holds in `schema`, in the order they were declared,
    /// as `schema` resolves them anew.
    fn read(table: &'s DB::Table, schema: &'s DB) -> Result<Vec<Self>, Error> {
        let mut keys = Vec::new();
        for held in table.foreign_keys(schema)? {
            let name = held.constraint_name(schema)?.map(Cow::into_owned).unwrap_or_default();
            let kept = Rc::new(KeptKey {
                name,
                schema: address(schema),
                parent: OnceCell::new(),
                referenced: OnceCell::new(),
            });
            keys.push(Self { table, constraint: held, kept });
        }
        Ok(keys)
    }

    /// Every key `table` holds in `schema`, in the order they were declared,
    /// kept for the batch `options` translates when it holds `schema`.
    fn of(
        table: &'s DB::Table,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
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
            .map(|(held, kept)| Self { table, constraint: held, kept: Rc::clone(kept) })
            .collect())
    }

    /// Every key the table `name` names holds in `schema`, none when it holds
    /// no such table.
    fn of_named(
        name: &ObjectName,
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Self>, Error> {
        let table = resolve_translation_table(schema, name)?;
        Ok(table.map(|table| Self::of(table, schema, options)).transpose()?.unwrap_or_default())
    }

    /// The name PostgreSQL gives the key.
    fn name(&self) -> &str {
        &self.kept.name
    }

    /// The table the key references, as `schema` holds it.
    fn parent(&self, schema: &'s DB) -> Result<Option<&'s DB::Table>, Error> {
        let origin = address(schema) == self.kept.schema;
        if let Some(position) = self.kept.parent.get().filter(|_| origin) {
            return Ok(position.and_then(|position| schema.table_by_id(position)));
        }
        let parent = resolve_key_parent(
            schema,
            &target_object_name(&self.constraint.referenced_table_name()),
        )?;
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
    fn referenced_columns(&self, schema: &DB) -> Result<Rc<[String]>, Error> {
        let origin = address(schema) == self.kept.schema;
        if let Some(referenced) = self.kept.referenced.get().filter(|_| origin) {
            return Ok(Rc::clone(referenced));
        }
        let referenced: Rc<[String]> = self
            .constraint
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
    fn actions(&self, schema: &DB) -> [(Event, ReferentialAction); 2] {
        [
            (Event::Delete, self.constraint.on_delete(schema)),
            (Event::Update, self.constraint.on_update(schema)),
        ]
    }

    /// Whether the key checks `action` at commit, which only a `NO ACTION`
    /// key declared `INITIALLY DEFERRED` does.
    fn queues(&self, action: ReferentialAction, schema: &DB) -> bool {
        action == ReferentialAction::NoAction
            && self.constraint.deferral(schema) == ConstraintDeferral::InitiallyDeferred
    }

    /// The events whose checks the key queues for the commit.
    fn queued_events(&self, schema: &DB) -> Vec<DeferredEvent> {
        self.actions(schema)
            .into_iter()
            .filter(|(_, action)| self.queues(*action, schema))
            .map(|(event, _)| event.deferred())
            .collect()
    }

    /// The names the key's triggers and refusal carry.
    fn names(&self) -> Names {
        let child = self.table.table_name().to_owned();
        let parent = self.constraint.referenced_table_name().name().to_owned();
        let base = format!("{child}_{}{MARKER}", self.name());
        Names { child, parent, base }
    }

    /// Whether the replica keeps no half of the key, since no acting role
    /// reads every column it references.
    fn references_withheld(
        &self,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<bool, Error> {
        Ok(!Withheld::referenced_by(
            &target_object_name(&self.constraint.referenced_table_name()),
            self.constraint.referenced_column_names(),
            schema,
            options,
        )?
        .is_empty())
    }

    /// The key `child` declares as `key` on its referencing `columns`, which
    /// a column's `REFERENCES` leaves out of `key`.
    fn declaring(
        child: &'s DB::Table,
        key: &ForeignKeyConstraint,
        columns: &[Ident],
        schema: &'s DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Self>, Error> {
        let characteristics = key.characteristics.unwrap_or_default();
        let deferral = match (characteristics.deferrable, characteristics.initially) {
            (Some(false), _) => ConstraintDeferral::NotDeferrable,
            (_, Some(DeferrableInitial::Deferred)) => ConstraintDeferral::InitiallyDeferred,
            (Some(true), _) => ConstraintDeferral::InitiallyImmediate,
            (None, _) => ConstraintDeferral::NotDeferrable,
        };
        for held in Self::of(child, schema, options)? {
            let constraint = held.constraint;
            if super::trigger_slots::table_key(&target_object_name(
                &constraint.referenced_table_name(),
            )) == super::trigger_slots::table_key(&key.foreign_table)
                && constraint.on_delete(schema)
                    == key.on_delete.unwrap_or(ReferentialAction::NoAction)
                && constraint.on_update(schema)
                    == key.on_update.unwrap_or(ReferentialAction::NoAction)
                && constraint.deferral(schema) == deferral
                && constraint.is_enforced(schema) == characteristics.enforced.unwrap_or(true)
                && constraint.match_kind(schema)
                    == key
                        .match_kind
                        .unwrap_or(sqlparser::ast::ConstraintReferenceMatchKind::Simple)
                && constraint.host_columns(schema)?.map(|column| column.stored_column_name()).eq(
                    columns.iter().map(|column| {
                        sql_traits::utils::identifier_resolution::stored_identifier(
                            &column.value,
                            column.quote_style.is_some(),
                        )
                    }),
                )
            {
                return Ok(Some(held));
            }
        }
        Ok(None)
    }

    /// Whether the key's actions run as triggers and pass the child's guards.
    fn action_triggers(
        &self,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<(bool, bool), Error> {
        let Some(child) = resolve_translation_table(schema, &stored_table_name(self.table))? else {
            return Ok((false, false));
        };
        let target = target_object_name(&self.constraint.referenced_table_name());
        let actions = [self.constraint.on_delete(schema), self.constraint.on_update(schema)];
        let runs = runs_actions(
            child,
            &target,
            actions,
            self.constraint.host_columns(schema)?.map(declared_column_ident),
            self.constraint.referenced_column_names(),
            schema,
            options,
        )?;
        let past_guards = acts_past_guards(
            child,
            &target,
            actions,
            self.constraint.host_columns(schema)?.map(declared_column_ident),
            schema,
            options,
        )?;
        Ok((runs, past_guards))
    }

    /// Whether the key's part on each event of its referenced table, delete
    /// then update, runs as a trigger in PostgreSQL's order.
    fn ordered(
        &self,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<[bool; 2], Error> {
        let mut ordered = [false; 2];
        for (slot, event) in ordered.iter_mut().zip([Event::Delete, Event::Update]) {
            *slot = firing_order::placement(self, event, schema, options)?
                != firing_order::Placement::Native;
        }
        Ok(ordered)
    }
}

/// Where each foreign key a schema holds sits among them in the order they were
/// created, worked out once for the schema.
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
    /// Fails as [`Key::of`] does, or when the creation order of a key does not
    /// resolve.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Rc<Self>, Error> {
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
        let mut created = Vec::new();
        for (table_position, table) in schema.tables().enumerate() {
            for (key_position, key) in Key::of(table, schema, options)?.into_iter().enumerate() {
                let order = key.constraint.creation_order(schema)?;
                created.push((order, table_position, key_position, key));
            }
        }
        created.sort_by_key(|(order, ..)| *order);
        for (position, (_, table_position, key_position, key)) in created.into_iter().enumerate() {
            let names = key.names();
            for event in [Event::Delete, Event::Update] {
                index
                    .triggers
                    .entry(names.trigger(event).to_ascii_lowercase())
                    .or_insert((position, event == Event::Update));
            }
            index
                .named
                .entry((key.table.stored_table_name().into_owned(), key.name().to_owned()))
                .or_insert(position);
            index.keys.push((table_position, key_position, key.kept));
        }
        let index = Rc::new(index);
        let mut cache = cache.borrow_mut();
        if cache.holds(at) {
            cache.key_indexes.keep(at, Rc::clone(&index));
        }
        Ok(index)
    }

    /// The key at `position`, of `schema`, which the index was built from.
    fn key<'s, DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &'s DB,
        position: usize,
    ) -> Key<'s, DB> {
        Self::held(schema, &self.keys[position])
    }

    /// The key `entry` places in `schema`, which the index was built from.
    fn held<'s, DB: sql_traits::traits::DatabaseLike>(
        schema: &'s DB,
        (table, key, kept): &(usize, usize, Rc<KeptKey>),
    ) -> Key<'s, DB> {
        let table = schema.table_by_id(*table).expect("the index was built from this schema");
        let held = table
            .foreign_keys(schema)
            .ok()
            .and_then(|mut keys| keys.nth(*key))
            .expect("the index was built from the table's keys");
        Key { table, constraint: held, kept: Rc::clone(kept) }
    }

    /// The position of the key `name` the table `table` names declares.
    fn named<T: TableLike>(&self, table: &T, name: &str) -> Option<usize> {
        self.named.get(&(table.stored_table_name().into_owned(), name.to_owned())).copied()
    }

    /// The keys of `schema`, which the index was built from, with the keys
    /// referencing each table.
    ///
    /// # Errors
    ///
    /// Fails when a key's referenced table or columns do not resolve.
    fn graph<'i, 's, DB: sql_traits::traits::DatabaseLike>(
        &'i self,
        schema: &'s DB,
    ) -> Result<Graph<'i, 's, DB>, Error> {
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
struct Graph<'i, 's, DB: sql_traits::traits::DatabaseLike> {
    index: &'i KeyIndex,
    schema: &'s DB,
    referencing: &'i Referencing,
}

impl<'s, DB: sql_traits::traits::DatabaseLike> Graph<'_, 's, DB> {
    /// The key at `position`.
    fn key(&self, position: usize) -> Key<'s, DB> {
        self.index.key(self.schema, position)
    }

    /// The keys referencing `table`, in the schema order of their tables,
    /// each by its position and with its referenced columns.
    fn referencing(&self, table: &DB::Table) -> &[(usize, Rc<[String]>)] {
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

    /// What the triggers checking the referencing rows are named after.
    fn referencing(&self) -> String {
        format!("{}_check", self.base)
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
/// last `added`, with the referencing checks SQLite keeps no key for. Each is
/// reported as a [`TranslationWarning::HiddenReferencedRows`] when a policy
/// may hide its referenced rows from an acting role, and as a
/// [`TranslationWarning::LeftToServer`] when some roles alone cannot read a
/// column it references. A key whose action fires triggers PostgreSQL runs
/// later is reported as a [`TranslationWarning::ReorderedTriggers`].
///
/// # Errors
///
/// Fails as [`hidden_rows`] does, refuses a key whose referenced table
/// declares no primary key for it to reference, a `SET DEFAULT` whose default
/// the translation refuses, and a key on a cycle of actions writing rows.
pub(crate) fn declared<DB: sql_traits::traits::DatabaseLike>(
    table: &ObjectName,
    added: Option<usize>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let written = options.written_schema().unwrap_or(schema);
    let keys = Key::of_named(table, written, options)?;
    let skipped = added.map_or(0, |added| keys.len().saturating_sub(added));
    let settled = Key::of_named(table, schema, options)?;
    let mut statements = Vec::new();
    for key in &keys[skipped..] {
        // A key declared again after a rollback is another key in `schema`.
        let held = settled.iter().find(|held| held.name() == key.name()).unwrap_or(key);
        warn_reordered(held, schema, options, emit)?;
        statements.extend(referenced_side((key, written), (held, schema), options, emit)?);
        statements.extend(referencing_side(key, written, schema, options)?);
    }
    statements.extend(body_statement_keys::declared(table, added, schema, options)?);
    Ok(statements)
}

/// Reports each event of the referenced table of `key`, as `schema` holds it,
/// whose triggers the replica may run after those the key's action fires.
fn warn_reordered<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<(), Error> {
    for event in [Event::Delete, Event::Update] {
        if let Some(firing_order::Reordered { triggers, fired }) =
            firing_order::reordered(key, event, schema, options)?
        {
            let Names { child, parent, .. } = key.names();
            emit(TranslationWarning::ReorderedTriggers {
                name: key.name().to_owned(),
                table: child,
                referenced: parent,
                event: event.keyword().to_owned(),
                triggers,
                fired,
            });
        }
    }
    Ok(())
}

/// The triggers on the referencing table refusing a row whose referenced row
/// the replica does not hold, for every role but the ones that may not hold
/// it, its columns read from `written` and its rows held or not as `schema`
/// has them. None when SQLite keeps the key or the check is the server's
/// alone.
///
/// An `INITIALLY DEFERRED` key queues the check for the commit. The referenced
/// row is missing only while a referencing row still holds the key, since a
/// `BEFORE` trigger the replica runs after the write may have replaced it.
fn referencing_side<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    written: &DB,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let unheld = UnheldKey::of(
        &target_object_name(&key.constraint.referenced_table_name()),
        key.constraint.referenced_column_names(),
        schema,
        options,
    )?;
    let Some(unheld) = unheld.filter(|unheld| unheld.is_checked(key.table, options)) else {
        return Ok(Vec::new());
    };
    let parts = Parts::of(key, written, schema, true, options)?;
    let names = key.names();
    let queues = key.constraint.deferral(written) == ConstraintDeferral::InitiallyDeferred;
    let missing = parts.missing_referenced();
    let mut body = raise(&format!(
        "{}insert or update on table \"{}\" violates foreign key constraint \"{}\"",
        message_prefix(sqlstate::pg::FOREIGN_KEY_VIOLATION),
        names.child,
        key.name(),
    ));
    if queues {
        body = format!("{body} WHERE {missing}");
    }
    let columns: Vec<Ident> = parts.names.iter().map(|name| quoted_ident(name)).collect();
    let assigned = update_of(&columns, key.table, written, options)?.unwrap_or(columns);
    let mut events = Vec::with_capacity(2);
    for (kind, event) in [
        (DeferredEvent::Insert, TriggerEvent::Insert),
        (DeferredEvent::Update, TriggerEvent::Update(assigned)),
    ] {
        let mut conditions: Vec<String> = delivery_condition_expr(None, options)
            .map(|guard| guard.to_string())
            .into_iter()
            .collect();
        conditions.extend(parts.columns.iter().map(|column| format!("NEW.{column} IS NOT NULL")));
        if kind == DeferredEvent::Update {
            let moved: Vec<String> = parts
                .columns
                .iter()
                .map(|column| format!("OLD.{column} IS NOT NEW.{column}"))
                .collect();
            conditions.push(format!("({})", moved.join(" OR ")));
        }
        if !queues {
            conditions.push(missing.clone());
        }
        let condition: Expr = sqlite(&conditions.join(" AND "), |parser| parser.parse_expr())?;
        events.push(QueuedEvent {
            table: sqlite(&parts.referencing, |parser| parser.parse_object_name(false))?,
            kind,
            event,
            condition: Some(role_case(&unheld.lifted, false, condition, options)),
            body: sqlite(&body, |parser| parser.parse_statements())?,
        });
    }
    let base = names.referencing();
    if queues {
        return deferred_constraint::queued(&plain_name(&base), events);
    }
    Ok(events
        .into_iter()
        .map(|QueuedEvent { table, kind, event, condition, body }| {
            let suffix = if kind == DeferredEvent::Insert { "insert" } else { "update" };
            ast_builder::trigger(
                plain_name(&format!("{base}_{suffix}")),
                table,
                TriggerPeriod::After,
                event,
                true,
                condition,
                body,
            )
        })
        .collect())
}

/// The statements keeping the referenced side of `key`, its columns read from
/// `written` and its rows held or not as `schema` has them, where `held` is
/// the key of that name, every action for a
/// key into rows some acting role may not hold, the actions writing rows
/// [`runs_actions`] runs as triggers and what runs in PostgreSQL's order for
/// any other.
fn referenced_side<DB: sql_traits::traits::DatabaseLike>(
    (key, written): (&Key<'_, DB>, &DB),
    (held, schema): (&Key<'_, DB>, &DB),
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let unheld = UnheldKey::of(
        &target_object_name(&key.constraint.referenced_table_name()),
        key.constraint.referenced_column_names(),
        schema,
        options,
    )?;
    let hides = unheld.is_some();
    let (runs, past_guards) = held.action_triggers(schema, options)?;
    let ordered = if hides { [false; 2] } else { held.ordered(schema, options)? };
    if (!hides && !runs && !ordered.contains(&true)) || key.references_withheld(schema, options)? {
        return Ok(Vec::new());
    }
    let names = key.names();
    if let Some(unheld) = unheld {
        emit(unheld.warning(key.name(), &names, options));
    }
    refuse_cycle(held, hides, past_guards, schema, options)?;
    let parent_backed = hides
        || references_table_with_backing(
            schema,
            &target_object_name(&key.constraint.referenced_table_name()),
            options,
        )?;
    let parts = Parts::of(key, written, schema, parent_backed, options)?;
    let derived = options.get_server_derived_write_function();
    let mut statements = Vec::new();
    let mut queued = Vec::new();
    for ((event, action), ordered) in key.actions(written).into_iter().zip(ordered) {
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
            Some(condition) if key.queues(action, written) => {
                (format!("{body} WHERE {condition}"), None)
            }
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
        if key.queues(action, written) {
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
fn refusal_message<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    names: &Names,
    event: Event,
    action: ReferentialAction,
    options: &TranslationContext<'_, DB>,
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
struct Firing<'s, DB: DatabaseLike> {
    table: &'s DB::Table,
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
fn refuse_cycle<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    hides: bool,
    past_guards: bool,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(parent) = key.parent(schema)? else { return Ok(()) };
    let index = KeyIndex::of(schema, options)?;
    let graph = index.graph(schema)?;
    let references_itself = core::ptr::eq(parent, key.table);
    let referenced = key.referenced_columns(schema)?;
    for (event, action) in key.actions(schema) {
        if !writes_rows(action) {
            continue;
        }
        let start = Firing { table: parent, event, columns: referenced.to_vec() };
        let first = written_by(key, event, action, schema)?;
        let cascades_itself = references_itself && action == ReferentialAction::Cascade;
        let carried = |from: &Firing<'_, DB>, held: &Key<'_, DB>| {
            cascades_itself
                && from.event == event
                && match event {
                    Event::Delete => {
                        core::ptr::eq(from.table, key.table)
                            && core::ptr::eq(held.table, key.table)
                            && held.constraint.on_delete(schema) == ReferentialAction::Cascade
                    }
                    Event::Update => core::ptr::eq(held.constraint, key.constraint),
                }
        };
        let mut path = vec![parent.table_name().to_owned(), first.table.table_name().to_owned()];
        let mut seen = Vec::new();
        let returns = !cascades_itself && first.fires(&start);
        let walk = Walk { graph: &graph, carried: &carried, options };
        if returns || walk.reaches(&first, &start, &mut seen, &mut path)? {
            let child = key.table.table_name().to_owned();
            let (reason, remedy) = if options.get_server_derived_write_function().is_some() {
                ("writes rows the server derives, which the replica marks as it writes them", None)
            } else if hides {
                (
                    "references rows a policy may hide from the acting role",
                    Some(format!("read every row of {}", parent.table_name().to_owned())),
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
fn written_by<'s, DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'s, DB>,
    event: Event,
    action: ReferentialAction,
    schema: &DB,
) -> Result<Firing<'s, DB>, Error> {
    if event == Event::Delete && action == ReferentialAction::Cascade {
        return Ok(Firing { table: key.table, event: Event::Delete, columns: Vec::new() });
    }
    let columns = key
        .constraint
        .host_columns(schema)?
        .map(|column| column.column_name().to_owned())
        .collect();
    Ok(Firing { table: key.table, event: Event::Update, columns })
}

impl<DB: DatabaseLike> Clone for Firing<'_, DB> {
    fn clone(&self) -> Self {
        Self { table: self.table, event: self.event, columns: self.columns.clone() }
    }
}

impl<DB: DatabaseLike> PartialEq for Firing<'_, DB> {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self.table, other.table)
            && self.event == other.event
            && self.columns == other.columns
    }
}

impl<DB: DatabaseLike> Eq for Firing<'_, DB> {}

impl<DB: DatabaseLike> Firing<'_, DB> {
    /// Whether these written rows fire the trigger `target` stands for.
    fn fires(&self, target: &Firing<'_, DB>) -> bool {
        self.event == target.event && self.acts_on(target.table, &target.columns)
    }

    /// Whether these written rows are an event a key into the `referenced`
    /// columns of `parent` acts on.
    fn acts_on(&self, parent: &DB::Table, referenced: &[String]) -> bool {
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
struct Walk<'w, 's, 'o, DB: sql_traits::traits::DatabaseLike> {
    graph: &'w Graph<'w, 's, DB>,
    carried: &'w dyn Fn(&Firing<'_, DB>, &Key<'_, DB>) -> bool,
    options: &'w TranslationContext<'o, DB>,
}

impl<'s, DB: sql_traits::traits::DatabaseLike> Walk<'_, 's, '_, DB> {
    /// Whether the rows the actions write from `from` lead back to `target`,
    /// recording the tables passed in `path`.
    ///
    /// # Errors
    ///
    /// Fails as [`OffReplica::of`] does.
    fn reaches(
        &self,
        from: &Firing<'s, DB>,
        target: &Firing<'s, DB>,
        seen: &mut Vec<Firing<'s, DB>>,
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
                || OffReplica::referenced_by(
                    &target_object_name(&held.constraint.referenced_table_name()),
                    self.graph.schema,
                    self.options,
                )?
                .is_some()
            {
                continue;
            }
            let action = match from.event {
                Event::Delete => held.constraint.on_delete(self.graph.schema),
                Event::Update => held.constraint.on_update(self.graph.schema),
            };
            if !writes_rows(action) {
                continue;
            }
            let next = written_by(&held, from.event, action, self.graph.schema)?;
            path.push(next.table.table_name().to_owned());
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
pub(crate) fn deferred_checks<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<DeferredTrigger>, Error> {
    let mut checks = Vec::new();
    for key in Key::of(table, schema, options)? {
        if key.constraint.deferral(schema) != ConstraintDeferral::InitiallyDeferred {
            continue;
        }
        let Some(unheld) = UnheldKey::of(
            &target_object_name(&key.constraint.referenced_table_name()),
            key.constraint.referenced_column_names(),
            schema,
            options,
        )?
        else {
            continue;
        };
        if key.references_withheld(schema, options)? {
            continue;
        }
        let names = key.names();
        let events = key.queued_events(schema);
        if !events.is_empty() {
            checks.push(names.deferred_check(events));
        }
        if unheld.is_checked(table, options) {
            checks.push(DeferredTrigger::of_queued(
                plain_name(&names.referencing()),
                &names.child,
                vec![DeferredEvent::Insert, DeferredEvent::Update],
            ));
        }
    }
    Ok(checks)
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
    /// The parts of `key`, its columns read from `written`, its referencing
    /// rows held in a backing table when `replica` has one, its referenced
    /// rows when `parent_backed`.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        key: &Key<'_, DB>,
        written: &DB,
        replica: &DB,
        parent_backed: bool,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        let table = &stored_table_name(key.table);
        let mut referencing = normalize_schema_qualified_object_name_for_sqlite(written, table)?;
        if names_table_with_backing(replica, table, options)? {
            referencing = append_suffix(&referencing, options.get_rls_table_suffix());
        }
        let parent = key.constraint.referenced_table(written)?;
        let mut referenced_name = sqlite_table_name(replica, parent)?;
        if parent_backed {
            referenced_name = append_suffix(&referenced_name, options.get_rls_table_suffix());
        }
        let names: Vec<String> = key
            .constraint
            .host_columns(written)?
            .map(|column| column.column_name().to_owned())
            .collect();
        let referenced_columns: Vec<Ident> =
            key.referenced_columns(written)?.iter().map(|column| quoted_ident(column)).collect();
        let fired = update_of(&referenced_columns, parent, written, options)?;
        let itself = core::ptr::eq(parent, key.table);
        let mut deleting_keys = Vec::new();
        if itself {
            for held in Key::of(key.table, written, options)? {
                if held.constraint.on_delete(written) == ReferentialAction::Cascade
                    && held.parent(written)?.is_some_and(|parent| core::ptr::eq(parent, key.table))
                {
                    let columns = held
                        .constraint
                        .host_columns(written)?
                        .map(|column| quoted_ident(column.column_name()).to_string())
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

    /// Whether no referenced row holds the key of the referencing row `NEW`
    /// while a referencing row does.
    fn missing_referenced(&self) -> String {
        let referenced = self
            .referenced_columns
            .iter()
            .zip(&self.columns)
            .map(|(referenced, column)| format!("{referenced} = NEW.{column}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let referencing = self
            .columns
            .iter()
            .map(|column| format!("{column} = NEW.{column}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        format!(
            "NOT EXISTS (SELECT 1 FROM {} WHERE {referenced}) AND EXISTS (SELECT 1 FROM {} WHERE \
             {referencing})",
            self.referenced, self.referencing
        )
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
    fn defaults<DB: sql_traits::traits::DatabaseLike>(
        &self,
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Vec<String>, Error> {
        let scope = crate::options::table_column_scope(Some(table), schema);
        let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
        let options = scoped.as_ref().unwrap_or(options).without_subqueries();
        let mut defaults = Vec::with_capacity(self.columns.len());
        for name in &self.names {
            let default = match table
                .column(name, schema, COLUMN_LOOKUP_CASE)?
                .map_or(Ok(None), |column| super::column::bare_default(column, schema, &options))?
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
    fn event<DB: sql_traits::traits::DatabaseLike>(
        &self,
        event: Event,
        body: &str,
        when: Option<String>,
        delivered_skips: bool,
        options: &TranslationContext<'_, DB>,
    ) -> Result<QueuedEvent, Error> {
        let delivery = delivery_condition_expr(None, options).filter(|_| delivered_skips);
        let mut conditions = Vec::new();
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
            condition: merge_conditions(delivery, condition),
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
