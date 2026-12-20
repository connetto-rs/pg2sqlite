//! The constraints reading a column that a `BEFORE` row trigger the replica
//! runs assigns, judged on the row once that trigger has written it.
//!
//! PostgreSQL checks a row against its `CHECK` and `NOT NULL` constraints
//! after its `BEFORE` row triggers have returned it. The replica runs a trigger
//! assigning `NEW` after the write, as an `UPDATE` of the written row
//! ([`reentry`](super::reentry)), and SQLite judges the table's own
//! constraints on the row as the statement wrote it. Each `CHECK` reading a
//! column such a trigger assigns, or a generated column computed from one,
//! therefore leaves the table, as does `NOT NULL` on such a column, and
//! [`check_triggers`](super::check_triggers) judges each on the stored row
//! after the triggers have written it.

use alloc::{borrow::Cow, collections::BTreeSet};

use sqlparser::ast::{
    CheckConstraint, ColumnDef, ColumnOption, CreateTable, Ident, TableConstraint,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::replica_filled,
        expr_helpers::is_null,
        object_name::reads_column,
        translator_impls::{
            check_triggers::{Enforced, Judged, TriggerConstraint},
            clock_check::{check_names, read_through_new},
            column_option::warn_no_inherit_dropped,
            plpgsql::fold,
            rls::prefixed_column_expr,
            statement::negate,
        },
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// The columns of a table, folded, that a `BEFORE` row trigger the replica
/// runs may assign, with the generated columns computed from them.
pub(crate) struct Filled(BTreeSet<String>);

impl Filled {
    /// The filled columns of `create_table`, whose triggers' functions
    /// `schema` holds.
    ///
    /// # Errors
    ///
    /// Fails as [`replica_filled`] does.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        create_table: &CreateTable,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        let fillers = replica_filled(create_table, schema, options)?;
        let mut filled: BTreeSet<String> = create_table
            .columns
            .iter()
            .map(|column| fold(&column.name))
            .filter(|column| fillers.iter().any(|filler| filler.fills(column)))
            .collect();
        while !filled.is_empty() {
            let computed: Vec<String> = create_table
                .columns
                .iter()
                .filter(|column| {
                    !filled.contains(&fold(&column.name))
                        && generation(column).is_some_and(|expression| {
                            create_table.columns.iter().any(|input| {
                                filled.contains(&fold(&input.name))
                                    && reads_column(expression, &input.name)
                            })
                        })
                })
                .map(|column| fold(&column.name))
                .collect();
            if computed.is_empty() {
                break;
            }
            filled.extend(computed);
        }
        Ok(Self(filled))
    }

    /// Whether one of `columns` is filled.
    pub(crate) fn reads_any(&self, columns: &[Ident]) -> bool {
        columns.iter().any(|column| self.0.contains(&fold(column)))
    }

    /// Takes out of `create_table` the checks reading a filled column and
    /// `NOT NULL` on each filled column, answering the definition the table is
    /// created from and those constraints, judged on the stored row.
    ///
    /// `stored` is the table as `written` holds it, the schema the statement
    /// was written against, with the names PostgreSQL gives its checks, and
    /// `relation` its name as PostgreSQL reports it. A table `written` does
    /// not hold keeps its constraints. A check left to the table translation,
    /// one `NOT ENFORCED` and, when the caller drops every column check, a
    /// column's, stays there, as does one that does not translate when the
    /// caller drops unsupported checks. `options` is the table's scope, which
    /// every check reads its columns from.
    ///
    /// # Errors
    ///
    /// Propagates a check that does not translate, and refuses one the schema
    /// holds no name for.
    pub(crate) fn split<'t, DB: sql_traits::traits::DatabaseLike>(
        &self,
        create_table: &'t CreateTable,
        (stored, relation): (Option<&DB::Table>, &str),
        written: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
        let Some(stored) = stored.filter(|_| !self.0.is_empty()) else {
            return Ok((Cow::Borrowed(create_table), Vec::new()));
        };
        let columns: Vec<&Ident> = create_table.columns.iter().map(|column| &column.name).collect();
        let reads = |check: &CheckConstraint| -> Vec<Ident> {
            columns
                .iter()
                .filter(|column| reads_column(&check.expr, column))
                .map(|column| (*column).clone())
                .collect()
        };
        let dropping = options.is_remove_unsupported_check_constraints_enabled();
        let check_options = options.without_subqueries();
        let mut taken = Vec::new();
        let mut take = |slot: Slot, check: &'t CheckConstraint| -> Result<(), Error> {
            if check.enforced == Some(false) || !self.reads_any(&reads(check)) {
                return Ok(());
            }
            match check.expr.translate_with_warnings(written, &check_options, emit) {
                Ok(condition) => {
                    taken.push((slot, check, condition));
                    Ok(())
                }
                Err(_) if dropping => Ok(()),
                Err(error) => Err(error),
            }
        };
        for (column_index, column) in create_table.columns.iter().enumerate() {
            for (option_index, option) in column.options.iter().enumerate() {
                if let ColumnOption::Check(check) = &option.option
                    && !dropping
                {
                    take(Slot::Column(column_index, option_index), check)?;
                }
            }
        }
        for (index, constraint) in create_table.constraints.iter().enumerate() {
            if let TableConstraint::Check(check) = constraint {
                take(Slot::Table(index), check)?;
            }
        }
        let not_null = self.not_null(create_table);
        if taken.is_empty() && not_null.is_empty() {
            return Ok((Cow::Borrowed(create_table), Vec::new()));
        }

        let names = check_names(stored, taken.iter().map(|(_, check, _)| *check), written)?;
        let mut constraints = Vec::with_capacity(taken.len() + not_null.len());
        let mut slots = Vec::with_capacity(taken.len() + not_null.len());
        for ((slot, check, mut condition), name) in taken.into_iter().zip(names) {
            let Some(name) = name else {
                return Err(Error::forward_refusal(format!(
                    "CHECK ({}) on {} reads a column a BEFORE trigger fills, and the translation \
                     schema holds no check of the table with that expression to name the \
                     triggers judging it after that trigger runs.",
                    check.expr, create_table.name
                )));
            };
            warn_no_inherit_dropped("CHECK ... NO INHERIT", "CHECK", check.no_inherit, emit);
            read_through_new(&mut condition, &columns);
            constraints.push(TriggerConstraint {
                message: crate::write_guard::check_violation(relation, &name),
                name,
                broken: negate(condition),
                reads: reads(check),
                // PostgreSQL rechecks the whole row on any update.
                insert: Enforced::Always,
                update: Enforced::Always,
                judged: Judged::Stored,
            });
            slots.push(slot);
        }
        for (column_index, option_index) in not_null {
            let column = &create_table.columns[column_index].name;
            constraints.push(TriggerConstraint {
                // PostgreSQL's name for the constraint.
                name: format!("{relation}_{}_not_null", column.value),
                message: crate::write_guard::not_null_violation(&column.value, relation),
                broken: is_null(prefixed_column_expr("NEW", &column.value)),
                reads: vec![column.clone()],
                insert: Enforced::Always,
                update: Enforced::Always,
                judged: Judged::Stored,
            });
            slots.push(Slot::Column(column_index, option_index));
        }
        Ok((Cow::Owned(without(create_table, slots)), constraints))
    }

    /// The slots of `NOT NULL` on each filled column of `create_table` that
    /// is not its primary key.
    fn not_null(&self, create_table: &CreateTable) -> Vec<(usize, usize)> {
        create_table
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| self.0.contains(&fold(&column.name)) && !is_primary_key(column))
            .filter_map(|(column_index, column)| {
                column
                    .options
                    .iter()
                    .position(|option| matches!(option.option, ColumnOption::NotNull))
                    .map(|option_index| (column_index, option_index))
            })
            .collect()
    }
}

/// `create_table` without the constraints at `slots`.
fn without(create_table: &CreateTable, mut slots: Vec<Slot>) -> CreateTable {
    let mut kept = create_table.clone();
    // Last first, so every earlier slot keeps its position.
    slots.sort_unstable();
    for slot in slots.into_iter().rev() {
        match slot {
            Slot::Column(column, option) => drop(kept.columns[column].options.remove(option)),
            Slot::Table(index) => drop(kept.constraints.remove(index)),
        }
    }
    kept
}

/// Where a constraint sits in its table's definition.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    /// The option at `.1` of the column at `.0`.
    Column(usize, usize),
    /// The entry at `.0` of the constraint list.
    Table(usize),
}

/// The expression `column` is generated from, when it is generated.
fn generation(column: &ColumnDef) -> Option<&sqlparser::ast::Expr> {
    column.options.iter().find_map(|option| {
        match &option.option {
            ColumnOption::Generated { generation_expr, .. } => generation_expr.as_ref(),
            _ => None,
        }
    })
}

/// Whether `column` declares itself the primary key, which SQLite fills with
/// a fresh `rowid` where the row holds `NULL` once it loses `NOT NULL`.
fn is_primary_key(column: &ColumnDef) -> bool {
    column.options.iter().any(|option| matches!(option.option, ColumnOption::PrimaryKey { .. }))
}
