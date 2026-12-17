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

pub(crate) use needs::{Checked, unheld_table};
use sql_traits::{
    structs::ParserDB,
    traits::{ColumnLike, DatabaseLike, SequenceLike, TableLike},
};
use sqlparser::ast::{CreateTable, ForeignKeyConstraint, ObjectName};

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
        session_variable,
    },
    options::TranslationContext,
};

/// The privileges the acting role holds on one column.
#[derive(Debug, Clone)]
struct ColumnGrant {
    name: String,
    select: bool,
    insert: bool,
    update: bool,
}

/// A column whose default draws from a sequence the acting role may not
/// advance, holding neither `USAGE` nor `UPDATE` on it.
#[derive(Debug, Clone)]
struct UndrawnDefault {
    column: String,
    sequence: String,
}

/// What the acting role may do with one table, as PostgreSQL's privilege
/// checks answer for each command and column.
#[derive(Debug, Clone)]
pub(crate) struct RoleTable {
    /// Every column in declaration order.
    columns: Vec<ColumnGrant>,
    delete: bool,
    truncate: bool,
    /// The columns whose default the role may not draw, in declaration order.
    undrawn: Vec<UndrawnDefault>,
}

impl RoleTable {
    /// What `role` holds on `table`, or every privilege when no acting role is
    /// named, which is how a translation without a deployment runs.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn of<'db>(
        table: &'db CreateTable,
        role: Option<&'db <ParserDB as DatabaseLike>::Role>,
        schema: &'db ParserDB,
    ) -> Result<Self, Error> {
        let Some(role) = role else {
            let columns = table
                .columns(schema)?
                .map(|column| {
                    ColumnGrant {
                        name: column.column_name().to_string(),
                        select: true,
                        insert: true,
                        update: true,
                    }
                })
                .collect();
            return Ok(Self { columns, delete: true, truncate: true, undrawn: Vec::new() });
        };
        let held = table.privileges(role, schema)?;
        let columns = table
            .columns(schema)?
            .map(|column| {
                ColumnGrant {
                    name: column.column_name().to_string(),
                    select: held.select.on_column(column),
                    insert: held.insert.on_column(column),
                    update: held.update.on_column(column),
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
                    });
                    break;
                }
            }
        }
        Ok(Self { columns, delete: held.delete, truncate: held.truncate, undrawn })
    }

    /// [`Self::of`] for `role`, kept for the batch `options` translates when
    /// it holds `schema`.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn kept<'db>(
        table: &'db CreateTable,
        role: &'db <ParserDB as DatabaseLike>::Role,
        schema: &'db ParserDB,
        options: &TranslationContext<'_>,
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

    /// What `role` holds on `table` of `schema`, an epoch's schema of the
    /// batch `options` translates. A table `role` reads only in a later epoch
    /// holds every column read and none written until then, the shape of a
    /// read-only table, so the rows its owner writes stay on the replica.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn in_batch<'db>(
        table: &'db CreateTable,
        role: Option<&'db <ParserDB as DatabaseLike>::Role>,
        schema: &'db ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<Rc<Self>, Error> {
        let Some(role) = role else { return Ok(Rc::new(Self::of(table, None, schema)?)) };
        let held = Self::kept(table, role, schema, options)?;
        if held.reads_any() || !options.is_pending_table(schema, &table.name) {
            return Ok(held);
        }
        let mut held = Rc::unwrap_or_clone(held);
        for column in &mut held.columns {
            column.select = true;
            column.insert = false;
            column.update = false;
        }
        held.delete = false;
        held.truncate = false;
        Ok(Rc::new(held))
    }

    /// What the acting role `options` names holds on `table`, as
    /// [`Self::in_batch`] reads it.
    ///
    /// # Errors
    ///
    /// Refuses an acting role the deployment or the schema does not declare,
    /// and propagates a lookup failure.
    pub(crate) fn acting(
        table: &CreateTable,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<Rc<Self>, Error> {
        Self::in_batch(table, session_variable::acting_role(schema, options)?, schema, options)
    }

    fn column(&self, name: &str) -> Option<&ColumnGrant> {
        self.columns.iter().find(|column| column.name.eq_ignore_ascii_case(name))
    }

    /// Whether the role may `SELECT` some column, which is what brings the
    /// table into the replica.
    pub(crate) fn reads_any(&self) -> bool {
        self.columns.iter().any(|column| column.select)
    }

    /// Whether the role may `SELECT` every column, as a wildcard reads them.
    pub(crate) fn reads_all(&self) -> bool {
        self.columns.iter().all(|column| column.select)
    }

    /// Whether the role may `SELECT` `column`.
    pub(crate) fn reads(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| column.select)
    }

    /// Whether the role may `INSERT` into `column`.
    pub(crate) fn inserts(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| column.insert)
    }

    /// Whether the role may `UPDATE` `column`.
    pub(crate) fn updates(&self, column: &str) -> bool {
        self.column(column).is_some_and(|column| column.update)
    }

    /// Whether the role may `INSERT` into some column, which is what gives the
    /// table an insert path.
    pub(crate) fn inserts_any(&self) -> bool {
        self.columns.iter().any(|column| column.insert)
    }

    /// Whether the role may `UPDATE` some column.
    pub(crate) fn updates_any(&self) -> bool {
        self.columns.iter().any(|column| column.update)
    }

    /// Whether the role may `DELETE`.
    pub(crate) const fn deletes(&self) -> bool {
        self.delete
    }

    /// Whether the role may `TRUNCATE`.
    pub(crate) const fn truncates(&self) -> bool {
        self.truncate
    }

    /// Whether the role holds no write privilege at all.
    pub(crate) fn is_read_only(&self) -> bool {
        !self.inserts_any() && !self.updates_any() && !self.delete
    }

    /// Whether the role holds every write privilege on every column.
    pub(crate) fn writes_everything(&self) -> bool {
        self.delete && self.columns.iter().all(|column| column.insert && column.update)
    }

    /// Whether a plain table cannot carry the role's grants, because a column
    /// has to be hidden, an insert has to be told apart from a default, or a
    /// default draws from a sequence the role may not advance.
    pub(crate) fn needs_view(&self) -> bool {
        self.reads_any()
            && (!self.columns.iter().all(|column| column.select)
                || (self.inserts_any()
                    && (!self.columns.iter().all(|column| column.insert)
                        || !self.undrawn.is_empty())))
    }

    /// Each column whose default draws from a sequence the role may not
    /// advance, with the first such sequence, as PostgreSQL's
    /// `permission denied for sequence` names it.
    pub(crate) fn undrawn_defaults(&self) -> impl Iterator<Item = (&str, &str)> {
        self.undrawn.iter().map(|undrawn| (undrawn.column.as_str(), undrawn.sequence.as_str()))
    }

    /// The columns the role may `SELECT`, in declaration order.
    pub(crate) fn readable(&self) -> impl Iterator<Item = &str> {
        self.columns.iter().filter(|column| column.select).map(|column| column.name.as_str())
    }

    /// The columns the role may `SELECT` but not `UPDATE`, which a view's
    /// `UPDATE OF` gate names.
    pub(crate) fn readable_not_updatable(&self) -> impl Iterator<Item = &str> {
        self.columns
            .iter()
            .filter(|column| column.select && !column.update)
            .map(|column| column.name.as_str())
    }

    /// The columns the role may not `UPDATE`, which a plain table's
    /// `UPDATE OF` gate names.
    pub(crate) fn not_updatable(&self) -> impl Iterator<Item = &str> {
        self.columns.iter().filter(|column| !column.update).map(|column| column.name.as_str())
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
pub(crate) fn has_backing_table(
    table: &CreateTable,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    if table.has_row_level_security(schema)? {
        return Ok(true);
    }
    match session_variable::acting_role(schema, options)? {
        Some(role) => Ok(RoleTable::kept(table, role, schema, options)?.needs_view()),
        None => Ok(false),
    }
}

/// [`has_backing_table`] for the table `name` resolves to, `false` for a name
/// naming no table.
///
/// # Errors
///
/// As [`has_backing_table`].
pub(crate) fn names_table_with_backing(
    schema: &ParserDB,
    name: &ObjectName,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    match resolve_translation_table(schema, name)? {
        Some(table) => has_backing_table(table, schema, options),
        None => Ok(false),
    }
}

/// [`has_backing_table`] for the table `key` references, `false` when it
/// references no table.
///
/// # Errors
///
/// As [`has_backing_table`].
pub(crate) fn references_table_with_backing(
    schema: &ParserDB,
    key: &ForeignKeyConstraint,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    match resolve_key_parent(schema, key)? {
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
pub(crate) fn sqlite_referenced_table(
    schema: &ParserDB,
    key: &ForeignKeyConstraint,
    options: &TranslationContext<'_>,
) -> Result<ObjectName, Error> {
    let referenced = sqlite_unqualified_object_name(&key.foreign_table);
    if references_table_with_backing(schema, key, options)? {
        return Ok(append_suffix(&referenced, options.get_rls_table_suffix()));
    }
    Ok(referenced)
}
