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
//! after the triggers have written it. The row-security guards of the table
//! do so too for a policy reading a column [`filled_on`] answers.

use alloc::{borrow::Cow, collections::BTreeSet};

use sql_traits::traits::{CheckConstraintLike, ColumnLike, TableLike};
use sqlparser::ast::{
    CheckConstraint, ColumnDef, ColumnOption, CreateTable, CreateTrigger, DropTrigger, Expr, Ident,
    ObjectType, Statement, TableConstraint, TriggerPeriod,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::{fillers, replica_filled},
        emitted_namespace::key,
        expr_helpers::is_null,
        object_name::{declared_column_ident, reads_column},
        translator_impls::{
            check_triggers::{Enforced, Judged, TriggerConstraint},
            clock_check::{constraint_name, read_through_new},
            column_option::warn_no_inherit_dropped,
            plpgsql::fold,
            reentry::MaintainedEvent,
            rls::{judges_stored_row, prefixed_column_expr},
            statement::negate,
            trigger_slots::TableKey,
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
    /// not hold keeps its constraints. Checks marked `NOT ENFORCED` stay for
    /// the table translation.
    ///
    /// # Errors
    ///
    /// Propagates a check that does not translate, and refuses one the schema
    /// holds no name for.
    pub(crate) fn split<'t, DB: sql_traits::traits::DatabaseLike>(
        &self,
        create_table: &'t CreateTable,
        (stored, relation): (Option<&DB::Table>, &str),
        held_checks: &mut [Option<&DB::CheckConstraint>],
        written: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
        let Some(_) = stored.filter(|_| !self.0.is_empty()) else {
            return Ok((Cow::Borrowed(create_table), Vec::new()));
        };
        let columns: Vec<&Ident> = create_table.columns.iter().map(|column| &column.name).collect();
        let reads = |expression: &Expr| -> Vec<Ident> {
            columns
                .iter()
                .filter(|column| reads_column(expression, column))
                .map(|column| (*column).clone())
                .collect()
        };
        let dropping = options.is_remove_unsupported_check_constraints_enabled();
        let subquery_free = options.without_subqueries();
        let check_options = subquery_free.with_catalog_expression();
        let mut taken = Vec::new();
        let mut take = |slot: Slot, check: &CheckConstraint| {
            if check.enforced != Some(false) && self.reads_any(&reads(&check.expr)) {
                taken.push(slot);
            }
        };
        for (column_index, column) in create_table.columns.iter().enumerate() {
            for (option_index, option) in column.options.iter().enumerate() {
                if let ColumnOption::Check(check) = &option.option {
                    take(Slot::Column(column_index, option_index), check);
                }
            }
        }
        for (index, constraint) in create_table.constraints.iter().enumerate() {
            if let TableConstraint::Check(check) = constraint {
                take(Slot::Table(index), check);
            }
        }
        let not_null = self.not_null(create_table);
        if taken.is_empty() && not_null.is_empty() {
            return Ok((Cow::Borrowed(create_table), Vec::new()));
        }

        let mut constraints = Vec::with_capacity(taken.len() + not_null.len());
        let mut slots = taken;
        for held in held_checks {
            let Some(check) = *held else { continue };
            let expression = check.expression(written);
            let reads = reads(expression);
            if !check.is_enforced() || !self.reads_any(&reads) {
                continue;
            }
            let mut condition =
                match expression.translate_with_warnings(written, &check_options, emit) {
                    Ok(condition) => condition,
                    Err(_) if dropping => continue,
                    Err(error) => return Err(error),
                };
            let name = constraint_name(check, written)?;
            warn_no_inherit_dropped("CHECK ... NO INHERIT", "CHECK", check.no_inherit(), emit);
            read_through_new(&mut condition, &columns);
            constraints.push(TriggerConstraint {
                message: crate::write_guard::check_violation(relation, &name),
                name,
                broken: negate(condition),
                reads,
                // PostgreSQL rechecks the whole row on any update.
                insert: Enforced::Always,
                update: Enforced::Always,
                judged: Judged::Stored,
                is_check: true,
            });
            *held = None;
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
                is_check: false,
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

/// The columns of `table` a `BEFORE` row trigger the replica runs on `event`
/// may assign for some role served.
///
/// # Errors
///
/// Fails as [`fillers`] does.
pub(crate) fn filled_on<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    event: MaintainedEvent,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<String>, Error> {
    let key = TableKey::from(table);
    let mut filled: Vec<String> = Vec::new();
    let mut fill = |options: &TranslationContext<'_, DB>| -> Result<(), Error> {
        let mut fillers = fillers(&key, schema, options, false)?;
        fillers.retain(|filler| {
            filler.events().iter().any(|fired| MaintainedEvent::after(fired) == Some(event))
        });
        if fillers.is_empty() {
            return Ok(());
        }
        for column in table.columns(schema)? {
            let folded = fold(&declared_column_ident(column));
            let name = column.column_name();
            if fillers.iter().any(|filler| filler.fills(&folded))
                && !filled.iter().any(|held| held == name)
            {
                filled.push(name.to_owned());
            }
        }
        Ok(())
    };
    match options.get_deployment() {
        Some(deployment) if options.splits_trigger_of(&key) => {
            for role in deployment.acting_roles() {
                fill(&options.with_role_in_force(Some(role)))?;
            }
        }
        _ => fill(options)?,
    }
    Ok(filled)
}

/// Creates again, after each row-security guard judging the stored row, the
/// `AFTER` triggers of its table and event the script created before it, since
/// SQLite fires the newest first and the guard judges what they store.
///
/// A guard follows its table's triggers when it waits for a relation it reads
/// or when a change of the table creates it anew.
pub(crate) fn fire_fills_first(translated: &mut [Vec<Statement>]) {
    let mut live: Vec<&CreateTrigger> = Vec::new();
    let mut refired: Vec<(usize, usize, Vec<Statement>)> = Vec::new();
    for (unit, statements) in translated.iter().enumerate() {
        for (position, statement) in statements.iter().enumerate() {
            match statement {
                Statement::DropTrigger(drop) => {
                    let dropped = key(&drop.trigger_name);
                    live.retain(|trigger| key(&trigger.name) != dropped);
                }
                Statement::Drop {
                    object_type: ObjectType::Table | ObjectType::View,
                    names,
                    ..
                } => {
                    let dropped: Vec<String> = names.iter().map(key).collect();
                    live.retain(|trigger| !dropped.contains(&key(&trigger.table_name)));
                }
                Statement::CreateTrigger(created) => {
                    if judges_stored_row(created) {
                        let table = key(&created.table_name);
                        let again: Vec<Statement> = live
                            .iter()
                            .filter(|trigger| {
                                trigger.period == Some(TriggerPeriod::After)
                                    && key(&trigger.table_name) == table
                                    && trigger.events.iter().any(|event| {
                                        created.events.iter().any(|judged| {
                                            core::mem::discriminant(event)
                                                == core::mem::discriminant(judged)
                                        })
                                    })
                            })
                            .flat_map(|trigger| {
                                [
                                    Statement::DropTrigger(DropTrigger {
                                        if_exists: false,
                                        trigger_name: trigger.name.clone(),
                                        table_name: None,
                                        option: None,
                                    }),
                                    Statement::CreateTrigger((*trigger).clone()),
                                ]
                            })
                            .collect();
                        if !again.is_empty() {
                            refired.push((unit, position + 1, again));
                        }
                    }
                    live.push(created);
                }
                _ => {}
            }
        }
    }
    for (unit, position, again) in refired.into_iter().rev() {
        translated[unit].splice(position..position, again);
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
