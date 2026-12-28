//! What the `SELECT` policies of a table read, held to the role each binds.
//!
//! PostgreSQL checks that a role may read what the policies binding it read,
//! and never looks at the policies binding another. One view serves every
//! acting role a runtime role function answers, so SQLite resolves the
//! policies of all of them for each, and tells its authorizer the name of a
//! view a policy reads as it does one the statement names. A policy therefore
//! reads the rows of a relation some acting role may not read in place of its
//! name, and the record refuses the table itself to a role whose own policies
//! read past its privileges.

use alloc::collections::BTreeMap;

use pg2sqlite_runtime::write_guard::permission_denied;
use sql_traits::{
    structs::{GatedCommand, RowStatement, RowVersion},
    traits::{DatabaseLike, RoleLike, TableLike, ViewLike},
    utils::walk::Walk,
};
use sqlparser::ast::ObjectName;

use super::{
    create_view::{read_rows, view_rows},
    rls::shown_rows,
    view_table::ViewShape,
    view_writes::{resolve_view, unreadable_columns, view_permission_denied},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address,
        object_name::resolve_translation_table,
        privileges::{Checked, RoleTable, has_backing_table, unheld_by_policy, unheld_table},
        role_reach::{ReadsRows, decide_nested_tests},
        row_answers::served_rows,
        scoped_relations::relation_occurrences,
        session_variable::served_roles,
    },
    options::TranslationContext,
};

type Role<DB> = <DB as DatabaseLike>::Role;

/// PostgreSQL's refusal of a read of `table` by `role` whose own `SELECT`
/// policies read a relation it may not, in their text or through the policies
/// of a table or the body of an invoker view they read. `None` where it may
/// read them all.
///
/// # Errors
///
/// Fails as [`served_rows`] does.
pub(crate) fn refused_policy_read<DB: DatabaseLike>(
    table: &DB::Table,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    if !table.has_row_level_security(schema)? {
        return Ok(None);
    }
    let at = (address(schema), address(table));
    let cache = options.batch_cache();
    if let Some(kept) = cache.borrow().refused_policy_reads.of(at, Some(role.name())) {
        return Ok(kept.clone());
    }
    let refused = first_refused_read(table, role, RowStatement::Select, schema, options)?;
    let mut cache = cache.borrow_mut();
    if cache.holds(at.0) {
        cache.refused_policy_reads.keep(at, Some(role.name()), refused.clone());
    }
    Ok(refused)
}

/// [`refused_policy_read`] for a locking read, which the `UPDATE` policies
/// gate too.
///
/// # Errors
///
/// Fails as [`refused_policy_read`] does.
pub(super) fn refused_locking_read<DB: DatabaseLike>(
    table: &DB::Table,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    if !table.has_row_level_security(schema)? {
        return Ok(None);
    }
    first_refused_read(table, role, RowStatement::SelectLocking, schema, options)
}

/// The first refusal of what the policies gating `statement` on `table` read
/// as `role`. Policies reading each other in a circle are refused where the
/// rows are settled, so the walk ends.
fn first_refused_read<DB: DatabaseLike>(
    table: &DB::Table,
    role: &Role<DB>,
    statement: RowStatement,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    let rows = served_rows(table, schema, statement, &[role], options)?;
    let gates = [GatedCommand::Select, GatedCommand::Update]
        .into_iter()
        .filter_map(|command| rows.gate(command, RowVersion::Existing));
    for term in gates.flat_map(|gate| gate.permissive().iter().chain(gate.restrictive())) {
        let condition = term.expression();
        if let Some(unheld) = unheld_by_policy(condition, table, role, schema, options)? {
            return Ok(Some(permission_denied(unheld.table_name())));
        }
        let read = relation_occurrences(condition);
        if let Some(refused) = refused_relation(&read, table, role, schema, options)? {
            return Ok(Some(refused));
        }
    }
    Ok(None)
}

/// PostgreSQL's refusal of what reading the relations `names`, for a policy
/// on `table`, reads past the privileges of `role`.
///
/// # Errors
///
/// Fails as [`refused_policy_read`] does.
fn refused_relation<DB: DatabaseLike>(
    names: &[ObjectName],
    table: &DB::Table,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    for name in names {
        let refused = if let Some(view) = resolve_view(name, schema)? {
            refused_view_read(view, table, role, schema, options)?
        } else if let Some(read) = resolve_translation_table(schema, name)?
            && !core::ptr::eq(read, table)
        {
            refused_policy_read(read, role, schema, options)?
        } else {
            None
        };
        if refused.is_some() {
            return Ok(refused);
        }
    }
    Ok(None)
}

/// PostgreSQL's refusal of a read of `view` by `role` for a policy on
/// `table`. An invoker view reads its relations as `role` too, where another
/// reads them as its owner.
///
/// # Errors
///
/// Fails as [`refused_policy_read`] does.
fn refused_view_read<DB: DatabaseLike>(
    view: &DB::View,
    table: &DB::Table,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    if unreadable_columns(view, role, schema)?.contains(&None) {
        return Ok(Some(view_permission_denied(view)));
    }
    if !view.is_security_invoker() {
        return Ok(None);
    }
    let body = view.definition();
    if let Some(unheld) = unheld_table(Checked::Query(body), role, schema)? {
        return Ok(Some(permission_denied(unheld.table_name())));
    }
    refused_relation(&relation_occurrences(body), table, role, schema, options)
}

/// Points each read `node`, the policies on `table` of a view serving every
/// acting role or an invoker view they read, makes of a relation some of them
/// may not read at the rows its own view shows. A view declared by the source
/// keeps its name where a role may read some of its columns alone, whose
/// refusal is the authorizer's. The rows keep the arms of the roles that reach
/// them alone.
///
/// # Errors
///
/// Fails as translating the policies of the relations read does.
pub(super) fn read_in_place<N: Walk + ReadsRows, DB: DatabaseLike>(
    node: &mut N,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    if options.get_runtime_role_function().is_none() {
        return Ok(());
    }
    let roles = served_roles(schema, options)?;
    let mut rows = BTreeMap::new();
    for name in relation_occurrences(&*node) {
        if rows.contains_key(&name) {
            continue;
        }
        if let Some(read) = resolve_translation_table(schema, &name)? {
            if has_backing_table(read, schema, options)?
                && refused_to_some(read, &roles, schema, options)?
            {
                rows.insert(name, Box::new(shown_rows(read, schema, &options.declaring())?));
            }
        } else if let Some(view) = resolve_view(&name, schema)? {
            let mut refused = false;
            let mut in_part = false;
            for &role in &roles {
                refused |= refused_view_read(view, table, role, schema, options)?.is_some();
                in_part |= unreadable_columns(view, role, schema)?.iter().any(Option::is_some);
            }
            let declaring = options.declaring();
            if refused
                && !in_part
                && !matches!(ViewShape::of(view, schema, &declaring)?, ViewShape::Table(_))
                && let Some(mut shown) = view_rows(view, false, schema, &declaring, false)?
            {
                if view.is_security_invoker() {
                    read_in_place(&mut shown, table, schema, options)?;
                }
                rows.insert(name, Box::new(shown));
            }
        }
    }
    if !rows.is_empty() {
        read_rows(node, rows);
        decide_nested_tests(node, options);
    }
    Ok(())
}

/// Whether some of `roles` may not read every column of `table`, or is
/// refused what its policies on it read.
///
/// # Errors
///
/// Fails as [`refused_policy_read`] does.
fn refused_to_some<DB: DatabaseLike>(
    table: &DB::Table,
    roles: &[&Role<DB>],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    for &role in roles {
        if !RoleTable::kept(table, role, schema, options)?.reads_all()
            || refused_policy_read(table, role, schema, options)?.is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}
