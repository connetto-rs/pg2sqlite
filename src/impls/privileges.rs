//! What the acting role may do with a table, column by column, and the shape
//! its translation takes as a result.
//!
//! A table the role reads and writes in full stays a plain table. A table the
//! role cannot read in full, can insert into only in part, or holds a default
//! drawing from a sequence the role may not advance has a backing table
//! behind a view holding its logical name, as a table with row-level security
//! does. The view projects the readable columns, and its `INSTEAD OF`
//! triggers see which columns an insert supplied, which a `BEFORE` trigger on
//! a plain table cannot tell from a default.

mod needs;
pub(crate) mod statement_refusals;

use alloc::rc::Rc;

pub(crate) use needs::{Checked, columns_read, unheld_table};
use sql_traits::traits::{ColumnLike, DatabaseLike, RoleLike, SequenceLike, TableLike};
use sqlparser::ast::{ForeignKeyConstraint, ObjectName};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address,
        object_name::{
            append_suffix, resolve_key_parent, resolve_translation_table,
            sqlite_unqualified_object_name,
        },
        role_set::{RoleSet, by_roles},
        session_variable,
    },
    manifest::RolePermissions,
    options::TranslationContext,
};

/// The privileges held on one column, each by the roles holding it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ColumnGrant {
    name: String,
    select: RoleSet,
    insert: RoleSet,
    update: RoleSet,
}

/// A column whose default draws from a sequence some role may not advance,
/// holding neither `USAGE` nor `UPDATE` on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UndrawnDefault {
    column: String,
    sequence: String,
    /// The roles that may not advance it.
    refused: RoleSet,
}

/// What one role, or each acting role a translation serves, may do with one
/// table, as PostgreSQL's privilege checks answer for each command and
/// column. A question naming no role answers whether some role holds the
/// privilege, and the sets of roles name the ones lacking it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleTable {
    /// Every column in declaration order.
    columns: Vec<ColumnGrant>,
    delete: RoleSet,
    truncate: RoleSet,
    /// The columns whose default a role may not draw, in declaration order.
    undrawn: Vec<UndrawnDefault>,
    /// Whether a role's grants need a view over a backing table.
    needs_view: bool,
    /// Whether the view shows every column whoever reads it, as the one
    /// layout serving every acting role does.
    full_width: bool,
}

impl RoleTable {
    /// What `role` holds on `table`, or every privilege when no acting role is
    /// named, which is how a translation without a deployment runs.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn of<'db, DB: sql_traits::traits::DatabaseLike>(
        table: &'db DB::Table,
        role: Option<&'db <DB as DatabaseLike>::Role>,
        schema: &'db DB,
    ) -> Result<Self, Error> {
        let Some(role) = role else {
            let columns = table
                .columns(schema)?
                .map(|column| {
                    ColumnGrant {
                        name: column.column_name().to_string(),
                        select: RoleSet::single(true),
                        insert: RoleSet::single(true),
                        update: RoleSet::single(true),
                    }
                })
                .collect();
            return Ok(Self {
                columns,
                delete: RoleSet::single(true),
                truncate: RoleSet::single(true),
                undrawn: Vec::new(),
                needs_view: false,
                full_width: false,
            });
        };
        let held = table.privileges(role, schema)?;
        let columns: Vec<ColumnGrant> = table
            .columns(schema)?
            .map(|column| {
                ColumnGrant {
                    name: column.column_name().to_string(),
                    select: RoleSet::single(held.select.on_column(column)),
                    insert: RoleSet::single(held.insert.on_column(column)),
                    update: RoleSet::single(held.update.on_column(column)),
                }
            })
            .collect();
        let mut undrawn = Vec::new();
        for column in table.columns(schema)? {
            for sequence in column.drawn_sequences(schema) {
                let drawable = sequence.privileges(role, schema)?;
                if !(drawable.usage || drawable.update) {
                    undrawn.push(UndrawnDefault {
                        column: column.column_name().to_string(),
                        sequence: sequence.stored_sequence_name().into_owned(),
                        refused: RoleSet::single(true),
                    });
                    break;
                }
            }
        }
        // A plain table can neither hide a column nor tell an insert supplying
        // one apart from its default.
        let reads_all = columns.iter().all(|column| column.select.is_every());
        let inserts_any = columns.iter().any(|column| column.insert.is_every());
        let inserts_all = columns.iter().all(|column| column.insert.is_every());
        let needs_view = columns.iter().any(|column| column.select.is_every())
            && (!reads_all || (inserts_any && !(inserts_all && undrawn.is_empty())));
        Ok(Self {
            columns,
            delete: RoleSet::single(held.delete),
            truncate: RoleSet::single(held.truncate),
            undrawn,
            needs_view,
            full_width: false,
        })
    }

    /// What the roles holding `tables`, each what one role holds on the same
    /// table, hold together, in that order. A table some role may not read in
    /// full takes a view, so what reads it with its owner's rights names the
    /// backing table.
    fn merged(tables: &[Rc<Self>]) -> Self {
        let first = &tables[0];
        let columns: Vec<ColumnGrant> = first
            .columns
            .iter()
            .enumerate()
            .map(|(position, column)| {
                let of_each = || tables.iter().map(|table| &table.columns[position]);
                ColumnGrant {
                    name: column.name.clone(),
                    select: RoleSet::of(of_each().map(|column| column.select.is_every())),
                    insert: RoleSet::of(of_each().map(|column| column.insert.is_every())),
                    update: RoleSet::of(of_each().map(|column| column.update.is_every())),
                }
            })
            .collect();
        let mut undrawn: Vec<UndrawnDefault> = Vec::new();
        for (role, table) in tables.iter().enumerate() {
            for default in &table.undrawn {
                let listed = undrawn.iter().position(|listed| {
                    listed.column == default.column && listed.sequence == default.sequence
                });
                let listed = listed.unwrap_or_else(|| {
                    undrawn.push(UndrawnDefault {
                        column: default.column.clone(),
                        sequence: default.sequence.clone(),
                        refused: RoleSet::empty(tables.len()),
                    });
                    undrawn.len() - 1
                });
                undrawn[listed].refused.insert(role);
            }
        }
        let needs_view = columns.iter().any(|column| !column.select.is_every())
            || tables.iter().any(|table| table.needs_view);
        Self {
            columns,
            delete: RoleSet::of(tables.iter().map(|table| table.delete.is_every())),
            truncate: RoleSet::of(tables.iter().map(|table| table.truncate.is_every())),
            undrawn,
            needs_view,
            full_width: true,
        }
    }

    /// [`Self::of`] for `role`, kept for the batch `options` translates when
    /// it holds `schema`.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn kept<'db, DB: sql_traits::traits::DatabaseLike>(
        table: &'db DB::Table,
        role: &'db <DB as DatabaseLike>::Role,
        schema: &'db DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Rc<Self>, Error> {
        let at = (address(schema), address(table), address(role));
        let cache = options.batch_cache();
        if let Some(kept) = cache.borrow().role_tables.of(at.0, at.1, at.2) {
            return Ok(Rc::clone(kept));
        }
        let held = Rc::new(Self::of(table, Some(role), schema)?);
        let mut cache = cache.borrow_mut();
        if cache.holds(at.0) {
            cache.role_tables.keep(at.0, at.1, at.2, Rc::clone(&held));
        }
        Ok(held)
    }

    /// What `role` holds on `table` of `schema`, the schema of the batch
    /// `options` translates.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn in_batch<'db, DB: sql_traits::traits::DatabaseLike>(
        table: &'db DB::Table,
        role: Option<&'db <DB as DatabaseLike>::Role>,
        schema: &'db DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Rc<Self>, Error> {
        let Some(role) = role else { return Ok(Rc::new(Self::of(table, None, schema)?)) };
        Self::kept(table, role, schema, options)
    }

    /// What the acting role `options` names holds on `table`, or each acting
    /// role a runtime role function answers, as [`Self::in_batch`] reads it.
    ///
    /// # Errors
    ///
    /// Refuses an acting role the deployment or the schema does not declare
    /// and, under a runtime role function, a statement translated outside the
    /// batch that checks it for every acting role, and propagates a lookup
    /// failure.
    pub(crate) fn acting<DB: sql_traits::traits::DatabaseLike>(
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Rc<Self>, Error> {
        let roles = session_variable::checked_roles(schema, options)?;
        if options.get_runtime_role_function().is_none() || roles.is_empty() {
            return Self::in_batch(table, roles.first().copied(), schema, options);
        }
        Self::of_roles(table, roles, schema, options)
    }

    /// What `roles` hold together on `table`, in their order.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn of_roles<'db, DB: sql_traits::traits::DatabaseLike>(
        table: &'db DB::Table,
        roles: Vec<&'db <DB as DatabaseLike>::Role>,
        schema: &'db DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Rc<Self>, Error> {
        let mut held = Vec::with_capacity(roles.len());
        for role in roles {
            held.push(Self::kept(table, role, schema, options)?);
        }
        Ok(Rc::new(Self::merged(&held)))
    }

    /// What each acting role `options` translate for holds on `table`, as the
    /// manifest lists it.
    ///
    /// # Errors
    ///
    /// Refuses an acting role the deployment or the schema does not declare,
    /// and propagates a lookup failure.
    pub(crate) fn permissions<DB: sql_traits::traits::DatabaseLike>(
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Vec<RolePermissions>, Error> {
        session_variable::served_roles(schema, options)?
            .into_iter()
            .map(|role| {
                let held = Self::kept(table, role, schema, options)?;
                let columns = |privilege: fn(&ColumnGrant) -> &RoleSet| {
                    held.columns
                        .iter()
                        .filter(|column| privilege(column).is_every())
                        .map(|column| column.name.clone())
                        .collect()
                };
                Ok(RolePermissions {
                    role: role.name().to_owned(),
                    select: columns(|column| &column.select),
                    insert: columns(|column| &column.insert),
                    update: columns(|column| &column.update),
                    delete: held.delete.is_every(),
                    truncate: held.truncate.is_every(),
                })
            })
            .collect()
    }

    fn column(&self, name: &str) -> Option<&ColumnGrant> {
        self.columns.iter().find(|column| column.name.eq_ignore_ascii_case(name))
    }

    /// Whether some role may `SELECT` some column, which is what brings rows
    /// of the table into the replica.
    pub(crate) fn reads_any(&self) -> bool {
        self.columns.iter().any(|column| !column.select.is_none())
    }

    /// Whether some role may `SELECT` each column, as a wildcard reads them.
    pub(crate) fn reads_all(&self) -> bool {
        self.columns.iter().all(|column| !column.select.is_none())
    }

    /// Whether some role may `SELECT` `column`.
    pub(crate) fn reads(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| !column.select.is_none())
    }

    /// The roles that may not `SELECT` `column`, which the table declares.
    pub(crate) fn select_refused_on(&self, column: &str) -> RoleSet {
        self.column(column)
            .map_or_else(|| self.delete.none_of(), |column| column.select.complement())
    }

    /// The roles that may `SELECT` no column.
    pub(crate) fn reading_none(&self) -> RoleSet {
        self.columns
            .iter()
            .fold(self.delete.none_of(), |reading, column| reading.union(&column.select))
            .complement()
    }

    /// Whether the relation holding the table's name shows `column`.
    pub(crate) fn shows(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| self.shows_grant(column))
    }

    fn shows_grant(&self, column: &ColumnGrant) -> bool {
        self.full_width || !column.select.is_none()
    }

    /// The columns the relation holding the table's name shows, in
    /// declaration order.
    pub(crate) fn shown(&self) -> impl Iterator<Item = &str> {
        self.columns
            .iter()
            .filter(|column| self.shows_grant(column))
            .map(|column| column.name.as_str())
    }

    /// Whether some role may `INSERT` into `column`.
    pub(crate) fn inserts(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| !column.insert.is_none())
    }

    /// Whether some role may `UPDATE` `column`.
    pub(crate) fn updates(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| !column.update.is_none())
    }

    /// Whether some role may `INSERT` into some column, which is what gives
    /// the table an insert path.
    pub(crate) fn inserts_any(&self) -> bool {
        self.columns.iter().any(|column| !column.insert.is_none())
    }

    /// Whether some role may `UPDATE` some column.
    pub(crate) fn updates_any(&self) -> bool {
        self.columns.iter().any(|column| !column.update.is_none())
    }

    /// Whether some role may `DELETE`.
    pub(crate) fn deletes(&self) -> bool {
        !self.delete.is_none()
    }

    /// Whether some role may `TRUNCATE`.
    pub(crate) fn truncates(&self) -> bool {
        !self.truncate.is_none()
    }

    /// Whether no role holds any write privilege.
    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only_roles().is_every()
    }

    /// Whether every role holds every write privilege on every column.
    pub(crate) fn writes_everything(&self) -> bool {
        self.delete.is_every()
            && self
                .columns
                .iter()
                .all(|column| column.insert.is_every() && column.update.is_every())
    }

    /// The roles holding no write privilege.
    pub(crate) fn read_only_roles(&self) -> RoleSet {
        self.insert_refused().without(&self.update_refused().complement()).without(&self.delete)
    }

    /// The roles that may `INSERT` into no column.
    pub(crate) fn insert_refused(&self) -> RoleSet {
        self.refused_everywhere(|column| &column.insert)
    }

    /// The roles that may `UPDATE` no column.
    pub(crate) fn update_refused(&self) -> RoleSet {
        self.refused_everywhere(|column| &column.update)
    }

    /// The roles holding on no column what `held` answers.
    fn refused_everywhere(&self, held: impl Fn(&ColumnGrant) -> &RoleSet) -> RoleSet {
        self.columns
            .iter()
            .fold(self.delete.none_of(), |somewhere, column| somewhere.union(held(column)))
            .complement()
    }

    /// The roles that may not `DELETE`.
    pub(crate) fn delete_refused(&self) -> RoleSet {
        self.delete.complement()
    }

    /// The roles that may not `TRUNCATE`.
    pub(crate) fn truncate_refused(&self) -> RoleSet {
        self.truncate.complement()
    }

    /// The roles that may not `INSERT` into `column`, which the table
    /// declares.
    pub(crate) fn insert_refused_on(&self, column: &str) -> RoleSet {
        self.column(column)
            .map_or_else(|| self.delete.none_of(), |column| column.insert.complement())
    }

    /// The roles that may not `UPDATE` `column`, which the table declares.
    pub(crate) fn update_refused_on(&self, column: &str) -> RoleSet {
        self.column(column)
            .map_or_else(|| self.delete.none_of(), |column| column.update.complement())
    }

    /// Whether a plain table cannot carry a role's grants, because a column
    /// has to be hidden, an insert has to be told apart from a default, or a
    /// default draws from a sequence the role may not advance.
    pub(crate) const fn needs_view(&self) -> bool {
        self.needs_view
    }

    /// Each column whose default draws from a sequence some role may not
    /// advance, with the first such sequence, as PostgreSQL's
    /// `permission denied for sequence` names it, and the roles refused.
    pub(crate) fn undrawn_defaults(&self) -> impl Iterator<Item = (&str, &str, &RoleSet)> {
        self.undrawn
            .iter()
            .map(|undrawn| (undrawn.column.as_str(), undrawn.sequence.as_str(), &undrawn.refused))
    }

    /// The columns no role may `SELECT`, in declaration order.
    pub(crate) fn unreadable(&self) -> impl Iterator<Item = &str> {
        self.columns
            .iter()
            .filter(|column| column.select.is_none())
            .map(|column| column.name.as_str())
    }

    /// The columns the view shows that some role may not `UPDATE`, which its
    /// `UPDATE OF` gate names, under the roles refused each.
    pub(crate) fn shown_not_updatable(&self) -> Vec<(RoleSet, Vec<&str>)> {
        self.not_updatable_of(|column| self.shows_grant(column))
    }

    /// The columns some role may not `UPDATE`, which a plain table's
    /// `UPDATE OF` gate names, under the roles refused each.
    pub(crate) fn not_updatable(&self) -> Vec<(RoleSet, Vec<&str>)> {
        self.not_updatable_of(|_| true)
    }

    fn not_updatable_of(&self, listed: impl Fn(&ColumnGrant) -> bool) -> Vec<(RoleSet, Vec<&str>)> {
        by_roles(
            self.columns
                .iter()
                .filter(|column| listed(column))
                .map(|column| (column.update.complement(), column.name.as_str())),
        )
    }
}

/// Whether `table` has a backing table under the configured suffix, with a
/// view holding its logical name. Row-level security puts one there for every
/// role, and the acting role's grants do when a plain table cannot carry them.
///
/// # Errors
///
/// Refuses an acting role the deployment or the schema does not declare, and
/// propagates a lookup failure.
pub(crate) fn has_backing_table<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if table.has_row_level_security(schema)? {
        return Ok(true);
    }
    Ok(RoleTable::acting(table, schema, options)?.needs_view())
}

/// [`has_backing_table`] for the table `name` resolves to, `false` for a name
/// naming no table.
///
/// # Errors
///
/// As [`has_backing_table`].
pub(crate) fn names_table_with_backing<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    name: &ObjectName,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    match resolve_translation_table(schema, name)? {
        Some(table) => has_backing_table(table, schema, options),
        None => Ok(false),
    }
}

/// [`has_backing_table`] for the table `target` names, `false` when it
/// names no table.
///
/// # Errors
///
/// As [`has_backing_table`].
pub(crate) fn references_table_with_backing<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    target: &ObjectName,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    match resolve_key_parent(schema, target)? {
        Some(table) => has_backing_table(table, schema, options),
        None => Ok(false),
    }
}

/// The table the SQLite foreign key of `key` references. SQLite looks a
/// key's parent up in the child's own database, so the name carries no
/// qualifier, and a table with a backing table is referenced through it.
///
/// # Errors
///
/// As [`has_backing_table`].
pub(crate) fn sqlite_referenced_table<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    key: &ForeignKeyConstraint,
    options: &TranslationContext<'_, DB>,
) -> Result<ObjectName, Error> {
    let referenced = sqlite_unqualified_object_name(&key.foreign_table);
    if references_table_with_backing(schema, &key.foreign_table, options)? {
        return Ok(append_suffix(&referenced, options.get_rls_table_suffix()));
    }
    Ok(referenced)
}
