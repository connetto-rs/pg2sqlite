//! What `RETURNING` answers for a column a `BEFORE` row trigger assigns.
//!
//! PostgreSQL returns the row the trigger leaves. The replica runs such a
//! trigger after the write ([`replica_filled`]), and SQLite answers
//! `RETURNING` before that, from the row as the statement wrote it. The
//! assigned value therefore reaches the returned list in one of two ways.
//!
//! | The value | Where it is computed |
//! | --- | --- |
//! | Decided by the written row | In place of the column in `RETURNING` |
//! | Reads `OLD` of a column the update writes | In `SET`, which reads the old row |
//!
//! `OLD` of a column the update leaves alone is the written row's own. The
//! trigger still fires on a value `SET` computed, so only a value it computes
//! again unchanged goes there. Any other returned column is refused.
//!
//! [`replica_filled`]: super::replica_filled

use core::ops::ControlFlow;

use sql_traits::{
    traits::{ColumnLike, DatabaseLike, TableLike, TriggerLike},
    utils::walk::walk_expressions,
};
use sqlparser::ast::{
    AssignmentTarget, BinaryOperator, Expr, Ident, SelectItem, TriggerEvent, TriggerPeriod, Update,
    Value,
};

use super::{
    create_trigger::{delivery_guard, merge_conditions, without_delivery_guard},
    insert_stamp::{assigned_values, columns_read, is_deterministic, settles},
    plpgsql::fold,
    reentry::{MaintainedEvent, marker_table, row_identity, unmarked},
    replica_filled::filled_on,
    rls::prefixed_column_expr,
    trigger_slots::{TableKey, is_slotted, stored_declaration, trigger_table_key},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::{Footprint, fillers, written_trigger_function},
        expr_helpers::{case_when, map_expr_children},
        object_name::{declared_column_ident, last_ident, stored_table_name},
        shared_helpers::{ColumnReferences, extract_columns_from_expr},
    },
    options::TranslationContext,
};

/// A returned column a trigger assigns.
struct Fill {
    column: String,
    /// The names of the triggers assigning it.
    triggers: Vec<String>,
    /// The assigned value over `NEW` and `OLD`, `None` where no single
    /// readable trigger decides it.
    value: Option<Expr>,
}

/// `returning`, the translated list of an insert into `table`, with each
/// column a trigger assigns replaced by the value it assigns. `updates` says
/// whether the insert may update a row instead, and `left_out` answers which
/// of the columns it is given the returned row holds no value for.
///
/// # Errors
///
/// Refuses a returned column whose assigned value the written row does not
/// decide, and propagates a failed lookup.
pub(super) fn answer_insert<DB: DatabaseLike>(
    returning: Vec<SelectItem>,
    table: &DB::Table,
    updates: bool,
    left_out: &mut dyn FnMut(&[SelectItem]) -> Result<bool, Error>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<SelectItem>, Error> {
    let returned = Returned::of(&returning, table, schema)?;
    let mut fills = returned.fills(MaintainedEvent::Insert, &|_| true, table, schema, options)?;
    if updates {
        for fill in returned.fills(MaintainedEvent::Update, &|_| true, table, schema, options)? {
            match fills.iter_mut().find(|held| held.column == fill.column) {
                Some(held) => held.triggers.extend(fill.triggers),
                None => fills.push(fill),
            }
        }
    }
    let mut answers = Vec::with_capacity(fills.len());
    for fill in fills {
        let stamped = match options
            .insert_stamps_on(table)
            .find(|stamp| stamp.columns().any(|column| column.eq_ignore_ascii_case(&fill.column)))
        {
            Some(stamp) => {
                stamp.stored_value(
                    &fill.column,
                    &mut |column| Ok(prefixed_column_expr("NEW", column)),
                    options,
                )?
            }
            None => None,
        };
        let value = match (&fill.value, stamped) {
            _ if updates => None,
            (_, Some(stamped)) => Some(stamped),
            (value, None) => value.clone(),
        };
        let Some(value) = value.filter(|value| reads_row(value, options)) else {
            return Err(refusal(&fill.column, &fill.triggers, table));
        };
        let read: Vec<SelectItem> = row_columns(&value)
            .into_iter()
            .map(|column| SelectItem::UnnamedExpr(Expr::Identifier(Ident::new(column))))
            .collect();
        if left_out(&read)? {
            return Err(refusal(&fill.column, &fill.triggers, table));
        }
        answers.push((fill.column, over_written(&value)));
    }
    answered_items(returning, &answers, table, schema)
}

/// Has `update`, the translated update of `table`, return each column a
/// trigger assigns as the value it assigns.
///
/// # Errors
///
/// Refuses a returned column whose assigned value neither the written row nor
/// `SET` decides, and propagates a failed lookup.
pub(super) fn answer_update<DB: DatabaseLike>(
    update: &mut Update,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(returning) = update.returning.take() else { return Ok(()) };
    let written = written_columns(update);
    let writes = |column: &str| written.iter().any(|name| name.eq_ignore_ascii_case(column));
    let fires = |event: &TriggerEvent| {
        matches!(event, TriggerEvent::Update(columns)
            if columns.is_empty() || columns.iter().any(|column| writes(&fold(column))))
    };
    let returned = Returned::of(&returning, table, schema)?;
    let mut answers = Vec::new();
    let mut set = Vec::new();
    for fill in returned.fills(MaintainedEvent::Update, &fires, table, schema, options)? {
        let refused = || refusal(&fill.column, &fill.triggers, table);
        let value = fill.value.as_ref().ok_or_else(refused)?;
        let kept = over_kept(value, &writes);
        if reads_row(&kept, options) {
            answers.push((fill.column.clone(), over_written(&kept)));
            continue;
        }
        let computed = if settles(value, &fill.column)
            && !is_read_before(&fill.column, &fill.triggers, table, schema, options)?
        {
            in_set(value, update, options)
        } else {
            None
        };
        let position = update.assignments.iter().position(|assignment| {
            assigned_column(&assignment.target)
                .is_some_and(|column| column.eq_ignore_ascii_case(&fill.column))
        });
        let (Some(computed), Some(position)) = (computed, position) else {
            return Err(refused());
        };
        set.push((position, computed));
    }
    for (position, computed) in set {
        update.assignments[position].value = computed;
    }
    update.returning = Some(answered_items(returning, &answers, table, schema)?);
    Ok(())
}

/// The columns a returned list reads.
struct Returned {
    /// Their names as the table declares them.
    columns: Vec<String>,
    /// Whether an item reads the row in a way that cannot be rewritten.
    opaque: bool,
}

impl Returned {
    fn of<DB: DatabaseLike>(
        returning: &[SelectItem],
        table: &DB::Table,
        schema: &DB,
    ) -> Result<Self, Error> {
        let mut named = Vec::new();
        let mut every = false;
        let mut opaque = false;
        for item in returning {
            match item {
                SelectItem::UnnamedExpr(expr)
                | SelectItem::ExprWithAlias { expr, .. }
                | SelectItem::ExprWithAliases { expr, .. } => {
                    match extract_columns_from_expr(expr) {
                        ColumnReferences::Complete(columns) => named.extend(columns),
                        ColumnReferences::Unknown => opaque = true,
                    }
                }
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => every = true,
            }
        }
        let columns = table
            .columns(schema)?
            .map(ColumnLike::column_name)
            .filter(|column| {
                every || opaque || named.iter().any(|name| name.eq_ignore_ascii_case(column))
            })
            .map(ToOwned::to_owned)
            .collect();
        Ok(Self { columns, opaque })
    }

    /// The columns read that a trigger the replica runs on `event` assigns,
    /// `fires` answering which triggers the write fires.
    ///
    /// # Errors
    ///
    /// Refuses a returned column generated from an assigned one, and
    /// propagates a failed lookup.
    fn fills<DB: DatabaseLike>(
        &self,
        event: MaintainedEvent,
        fires: &dyn Fn(&TriggerEvent) -> bool,
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Fill>, Error> {
        if self.columns.is_empty() {
            return Ok(Vec::new());
        }
        let key = TableKey::from(table);
        let mut fills = Vec::new();
        if options.splits_trigger_of(&key) {
            let triggers: Vec<String> = options
                .batch_triggers()
                .iter()
                .filter(|trigger| {
                    trigger.table == key && trigger.period == Some(TriggerPeriod::Before)
                })
                .map(|trigger| trigger.name.clone())
                .collect();
            for column in filled_on(table, event, schema, options)? {
                fills.push(Fill { column, triggers: triggers.clone(), value: None });
            }
        } else {
            let mut firing = fillers(&key, schema, options, false)?;
            firing.retain(|filler| {
                filler
                    .events()
                    .iter()
                    .any(|fired| MaintainedEvent::after(fired) == Some(event) && fires(fired))
            });
            if firing.is_empty() {
                return Ok(Vec::new());
            }
            for column in table.columns(schema)? {
                let folded = fold(&declared_column_ident(column));
                let assigning: Vec<&str> = firing
                    .iter()
                    .filter(|filler| filler.fills(&folded))
                    .map(|filler| filler.trigger())
                    .collect();
                let name = column.column_name();
                let value = match assigning.as_slice() {
                    [] => continue,
                    [trigger] if !self.opaque && self.reads(name) => {
                        assigned_value(trigger, name, event, table, schema, options)?
                    }
                    _ => None,
                };
                fills.push(Fill {
                    column: name.to_owned(),
                    triggers: assigning.into_iter().map(ToOwned::to_owned).collect(),
                    value,
                });
            }
        }
        for column in table.columns(schema)? {
            let (Some(generated), true) =
                (column.generation_expression(), self.reads(column.column_name()))
            else {
                continue;
            };
            let read = extract_columns_from_expr(generated);
            if let Some(fill) = fills.iter().find(|fill| {
                match &read {
                    ColumnReferences::Complete(columns) => {
                        columns.iter().any(|read| read.eq_ignore_ascii_case(&fill.column))
                    }
                    ColumnReferences::Unknown => true,
                }
            }) {
                return Err(refusal(column.column_name(), &fill.triggers, table));
            }
        }
        fills.retain(|fill| self.reads(&fill.column));
        Ok(fills)
    }

    fn reads(&self, column: &str) -> bool {
        self.columns.iter().any(|read| read.eq_ignore_ascii_case(column))
    }
}

/// `returning` with each of `answers` in place of its column, a wildcard
/// written out where it reads one.
fn answered_items<DB: DatabaseLike>(
    returning: Vec<SelectItem>,
    answers: &[(String, Expr)],
    table: &DB::Table,
    schema: &DB,
) -> Result<Vec<SelectItem>, Error> {
    if answers.is_empty() {
        return Ok(returning);
    }
    let mut items = Vec::with_capacity(returning.len());
    for item in returning {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                let answered = answered(&expr, answers);
                let named = match &expr {
                    Expr::Identifier(name) => Some(name),
                    Expr::CompoundIdentifier(parts) => parts.last(),
                    _ => None,
                };
                items.push(match named {
                    Some(name) if answered != expr => {
                        SelectItem::ExprWithAlias { expr: answered, alias: name.clone() }
                    }
                    _ => SelectItem::UnnamedExpr(answered),
                });
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                items.push(SelectItem::ExprWithAlias { expr: answered(&expr, answers), alias });
            }
            SelectItem::ExprWithAliases { expr, aliases } => {
                items.push(SelectItem::ExprWithAliases { expr: answered(&expr, answers), aliases });
            }
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                for column in table.columns(schema)? {
                    let name = Ident::with_quote('"', column.column_name());
                    let expr = Expr::Identifier(name.clone());
                    let answered = answered(&expr, answers);
                    items.push(if answered == expr {
                        SelectItem::UnnamedExpr(expr)
                    } else {
                        SelectItem::ExprWithAlias { expr: answered, alias: name }
                    });
                }
            }
        }
    }
    Ok(items)
}

/// `expr` with each of `answers` in place of its column.
fn answered(expr: &Expr, answers: &[(String, Expr)]) -> Expr {
    let column = match expr {
        Expr::Identifier(name) => Some(name),
        Expr::CompoundIdentifier(parts) => parts.last(),
        _ => None,
    };
    match column {
        Some(column) => {
            answers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&column.value))
                .map_or_else(|| expr.clone(), |(_, value)| Expr::Nested(Box::new(value.clone())))
        }
        None => map_expr_children(expr, &|child| answered(child, answers)),
    }
}

/// What the trigger named `name` stores in `column` on `event`, over `NEW` and
/// `OLD`, the column itself where it does not fire. `None` where its
/// translation does more than write one value over the row.
fn assigned_value<DB: DatabaseLike>(
    name: &str,
    column: &str,
    event: MaintainedEvent,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    let key = TableKey::from(table);
    let Some(trigger) = schema
        .triggers()
        .find(|trigger| trigger.name() == name && trigger_table_key(*trigger) == key)
    else {
        return Ok(None);
    };
    let mut declared = stored_declaration(trigger, schema);
    declared.events.retain(|fired| MaintainedEvent::after(fired) == Some(event));
    declared.table_name = stored_table_name(table);
    // The translation of the trigger itself reports what it refuses.
    let marked = marker_table(&declared.table_name);
    let identity = row_identity(&declared.table_name, schema)?;
    let Some((condition, values)) = assigned_values(declared, schema, options).unwrap_or(None)
    else {
        return Ok(None);
    };
    let Some((_, value)) =
        values.into_iter().find(|(assigned, _)| assigned.eq_ignore_ascii_case(column))
    else {
        return Ok(None);
    };
    let delivery = delivery_guard(options);
    let condition = match &delivery {
        Some(delivery) => without_delivery_guard(condition, delivery),
        None => condition,
    };
    let condition = match event {
        MaintainedEvent::Insert => condition,
        MaintainedEvent::Update => without_trailing(condition, &unmarked(&marked, "OLD", identity)),
    };
    Ok(Some(match merge_conditions(delivery, condition) {
        Some(fires) => case_when(fires, value, Some(prefixed_column_expr("NEW", column))),
        None => value,
    }))
}

/// `condition` without `guard`, the last of the conditions it joins.
fn without_trailing(condition: Option<Expr>, guard: &Expr) -> Option<Expr> {
    let is_guard = |last: &Expr| matches!(last, Expr::Nested(last) if **last == *guard);
    match condition? {
        condition if condition == *guard => None,
        Expr::BinaryOp { left, op: BinaryOperator::And, right } if is_guard(&right) => {
            Some(match *left {
                Expr::Nested(rest) => *rest,
                rest => rest,
            })
        }
        condition => Some(condition),
    }
}

/// Whether the columns of `NEW` and the statement decide `value`, the
/// delivery function answering the same throughout one.
fn reads_row<DB: DatabaseLike>(value: &Expr, options: &TranslationContext<'_, DB>) -> bool {
    columns_read(&without_delivery(value, options)).is_some()
}

/// `value` with each delivery guard replaced by a constant.
fn without_delivery<DB: DatabaseLike>(value: &Expr, options: &TranslationContext<'_, DB>) -> Expr {
    fn replaced(value: &Expr, delivery: &Expr) -> Expr {
        if value == delivery {
            Expr::Value(Value::Null.with_empty_span())
        } else {
            map_expr_children(value, &|child| replaced(child, delivery))
        }
    }
    match delivery_guard(options) {
        Some(delivery) => replaced(value, &delivery),
        None => value.clone(),
    }
}

/// The row and the column `expr` names, for a field of `NEW` or `OLD`.
fn row_field(expr: &Expr) -> Option<(bool, &Ident)> {
    let Expr::CompoundIdentifier(parts) = expr else { return None };
    let [row, column] = parts.as_slice() else { return None };
    if row.value.eq_ignore_ascii_case("NEW") {
        Some((true, column))
    } else if row.value.eq_ignore_ascii_case("OLD") {
        Some((false, column))
    } else {
        None
    }
}

/// The columns of `NEW` and `OLD` that `value` reads.
fn row_columns(value: &Expr) -> Vec<String> {
    let mut columns = Vec::new();
    let _: ControlFlow<()> = walk_expressions(value, |expr| {
        if let Some((_, column)) = row_field(expr) {
            columns.push(column.value.clone());
        }
        ControlFlow::Continue(())
    });
    columns
}

/// `value` reading `NEW` for each column of `OLD` the update does not write.
fn over_kept(value: &Expr, writes: &impl Fn(&str) -> bool) -> Expr {
    match row_field(value) {
        Some((false, column)) if !writes(&column.value) => {
            Expr::CompoundIdentifier(vec![Ident::new("NEW"), column.clone()])
        }
        Some(_) => value.clone(),
        None => map_expr_children(value, &|child| over_kept(child, writes)),
    }
}

/// `value` reading the columns of the written row for those of `NEW`.
fn over_written(value: &Expr) -> Expr {
    match row_field(value) {
        Some((_, column)) => Expr::Identifier(column.clone()),
        None => map_expr_children(value, &|child| over_written(child)),
    }
}

/// `value` as `update` can assign it, reading the columns of the old row for
/// `OLD` and what the update writes for `NEW`. `None` where that repeats an
/// expression answering differently each time, or reads past one row.
fn in_set<DB: DatabaseLike>(
    value: &Expr,
    update: &Update,
    options: &TranslationContext<'_, DB>,
) -> Option<Expr> {
    let every_field = over_kept(value, &|_| false);
    if update.from.is_some() || !reads_row(&every_field, options) {
        return None;
    }
    let mut written = Vec::new();
    for column in row_columns(value) {
        let assigned = update.assignments.iter().find(|assignment| {
            assignment_columns(&assignment.target).any(|name| name.eq_ignore_ascii_case(&column))
        });
        if let Some(assignment) = assigned {
            if assigned_column(&assignment.target).is_none() || !is_repeatable(&assignment.value) {
                return None;
            }
            written.push((column, assignment.value.clone()));
        }
    }
    Some(over_assignments(value, &written))
}

fn over_assignments(value: &Expr, written: &[(String, Expr)]) -> Expr {
    match row_field(value) {
        Some((true, column)) => {
            written.iter().find(|(name, _)| name.eq_ignore_ascii_case(&column.value)).map_or_else(
                || Expr::Identifier(column.clone()),
                |(_, value)| Expr::Nested(Box::new(value.clone())),
            )
        }
        Some((false, column)) => Expr::Identifier(column.clone()),
        None => map_expr_children(value, &|child| over_assignments(child, written)),
    }
}

/// Whether `written`, a translated expression of `SET`, answers the same
/// wherever the statement computes it.
fn is_repeatable(written: &Expr) -> bool {
    walk_expressions(written, |expr| {
        let repeatable = match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
            // Each bare `?` takes the next parameter.
            Expr::Value(value) => {
                !matches!(&value.value, Value::Placeholder(token) if token == "?")
            }
            _ => is_deterministic(expr),
        };
        if repeatable { ControlFlow::Continue(()) } else { ControlFlow::Break(()) }
    })
    .is_continue()
}

/// Whether another `BEFORE` row trigger firing on an update of `table` than
/// those named `triggers` reads `column`, which it would then read as `SET`
/// computed it.
fn is_read_before<DB: DatabaseLike>(
    column: &str,
    triggers: &[String],
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let key = TableKey::from(table);
    for trigger in schema.triggers() {
        if trigger_table_key(trigger) != key
            || trigger.timing() != Some(TriggerPeriod::Before)
            || !is_slotted(trigger)
            || !trigger.events().iter().any(|event| matches!(event, TriggerEvent::Update(_)))
            || options.leaves_out_trigger(trigger)
        {
            continue;
        }
        let declared = stored_declaration(trigger, schema);
        if triggers.iter().any(|name| name == trigger.name()) {
            // What the trigger assigns elsewhere from the column.
            let mut fired = declared;
            fired.events.retain(|event| matches!(event, TriggerEvent::Update(_)));
            let Some((_, values)) = assigned_values(fired, schema, options)? else {
                return Ok(true);
            };
            if values.iter().any(|(assigned, value)| {
                !assigned.eq_ignore_ascii_case(column) && {
                    walk_expressions(value, |expr| {
                        match row_field(expr) {
                            Some((true, read)) if read.value.eq_ignore_ascii_case(column) => {
                                ControlFlow::Break(())
                            }
                            _ => ControlFlow::Continue(()),
                        }
                    })
                    .is_break()
                }
            }) {
                return Ok(true);
            }
            continue;
        }
        let function = written_trigger_function(&declared, schema)?;
        if Footprint::of(&declared, function, schema, options)?
            .reads_new(&column.to_ascii_lowercase())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The columns `update` writes.
fn written_columns(update: &Update) -> Vec<String> {
    update
        .assignments
        .iter()
        .flat_map(|assignment| assignment_columns(&assignment.target))
        .map(ToOwned::to_owned)
        .collect()
}

fn assignment_columns(target: &AssignmentTarget) -> impl Iterator<Item = &str> {
    let names = match target {
        AssignmentTarget::ColumnName(name) => core::slice::from_ref(name),
        AssignmentTarget::Tuple(names) => names.as_slice(),
    };
    names.iter().filter_map(last_ident).map(|name| name.value.as_str())
}

/// The column `target` alone names.
fn assigned_column(target: &AssignmentTarget) -> Option<&str> {
    match target {
        AssignmentTarget::ColumnName(name) => last_ident(name).map(|name| name.value.as_str()),
        AssignmentTarget::Tuple(_) => None,
    }
}

fn refusal(column: &str, triggers: &[String], table: &impl TableLike) -> Error {
    Error::forward_refusal(format!(
        "RETURNING reads {column}, which BEFORE trigger {} of {} decides. The replica runs the \
         trigger once the row is written, SQLite answers RETURNING before that, and the value \
         cannot be computed from the written row. Read the row back with a query.",
        triggers.join(", "),
        table.table_name()
    ))
}
