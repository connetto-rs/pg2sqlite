//! `BEFORE INSERT` triggers whose assignments the row alone decides.
//!
//! The replica runs a trigger assigning `NEW` after the write, as an `UPDATE`
//! of the stored row, and SQLite compiles into every insert whatever that
//! `UPDATE` can fire. A trigger found here is computed before the row is
//! stored instead. The view's `INSTEAD OF INSERT` trigger forwards the values
//! it assigns, `COPY` writes them, and a guard on the backing table refuses a
//! row that arrives past them holding others. The rows the server delivers
//! keep what it assigned.
//!
//! [`find`] answers once for the batch, so the view, the guard and `COPY`
//! follow one answer. A trigger is taken when
//!
//! | Condition | Reason |
//! | --- | --- |
//! | A delivery function, a view, no overlay | The view writes the values and the guard spares deliveries |
//! | No strict validation, no body or view inserting into the table | Those inserts reach the backing table past the view |
//! | One definition over the batch, no row written before it | The view holds the values from the table's creation |
//! | Each value reads `NEW` and calls deterministic functions | The view and the guard compute the same value |
//! | Each value is the same computed from its own result | The guard reads the row the view wrote |
//! | No other `BEFORE INSERT` trigger reads or assigns what it does | They fire on the row the view wrote |
//!
//! Any other trigger assigning `NEW` keeps its `UPDATE`.

use alloc::{borrow::Cow, collections::BTreeSet};
use core::ops::ControlFlow;

use sql_traits::{
    traits::{ColumnLike, TableLike, TriggerLike},
    utils::walk::{walk_expressions, walk_relations},
};
use sqlparser::ast::{
    AssignmentTarget, BinaryOperator, CreateTrigger, Expr, FunctionArguments, Insert, SetExpr,
    Statement, TableObject, TriggerEvent, TriggerPeriod, UnaryOperator, Value,
};

use super::{
    create_trigger::{delivery_guard, insert_half, is_plain_row_trigger, merge_conditions},
    plpgsql::{ReadBodies, body_reach, inserts_into},
    rls::{TriggerColumn, generated_object_name, prefixed_column_expr, trigger_columns},
    trigger_slots::{
        TableKey, folded, folded_trigger_name, is_slotted, stored_declaration, trigger_key,
    },
    view_triggers::inserts_into_table,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    history::transactions::Outline,
    impls::{
        derived_writes::{Footprint, fillers, written_trigger_function},
        expr_helpers::{case_when, map_expr_children, null_safe_neq},
        function_helpers::function_arg_expr_or_err,
        object_name::{last_ident, resolve_translation_table, stored_table_name},
        privileges::has_backing_table,
        translator_impls::overlay::is_overlaid,
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// The functions, folded, that answer the same for the same arguments within
/// one statement, among those a translated value calls.
const DETERMINISTIC: [&str; 17] = [
    "abs", "coalesce", "date", "datetime", "hex", "ifnull", "instr", "length", "ltrim", "nullif",
    "replace", "round", "rtrim", "strftime", "substr", "time", "trim",
];

/// The columns a trigger assigns, each with its translated value over `NEW`.
pub(super) type Assignments = Vec<(String, Expr)>;

/// A `BEFORE INSERT` trigger computed before its row is stored.
#[derive(Clone)]
pub(crate) struct InsertStamp {
    table: TableKey,
    /// The folded name of the trigger, or of its `INSERT` half when it fires
    /// on other events too.
    half: String,
    /// The trigger's name as written.
    name: String,
    assignments: Assignments,
}

impl InsertStamp {
    /// Whether this is the trigger `folded` on `table`.
    pub(crate) fn is(&self, table: &TableKey, folded: &str) -> bool {
        self.table == *table && self.half == folded
    }

    pub(crate) fn is_on(&self, table: &TableKey) -> bool {
        self.table == *table
    }

    /// The value stored in `column`, `written` answering what the row holds in
    /// each column before the trigger. `None` where it assigns no `column`.
    ///
    /// # Errors
    ///
    /// Fails as `written` does.
    pub(crate) fn stored_value<DB: sql_traits::traits::DatabaseLike>(
        &self,
        column: &str,
        written: &mut dyn FnMut(&str) -> Result<Expr, Error>,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Expr>, Error> {
        let Some((_, value)) =
            self.assignments.iter().find(|(assigned, _)| assigned.eq_ignore_ascii_case(column))
        else {
            return Ok(None);
        };
        let mut row = Vec::new();
        for read in columns_read(value).into_iter().flatten() {
            let held = written(&read)?;
            row.push((read, held));
        }
        let stamped = over_row(value, &row);
        Ok(Some(match delivery_guard(options) {
            Some(local) => case_when(local, stamped, Some(written(column)?)),
            None => stamped,
        }))
    }

    /// The columns it assigns.
    pub(crate) fn columns(&self) -> impl Iterator<Item = &str> {
        self.assignments.iter().map(|(column, _)| column.as_str())
    }

    /// When the guard refuses a row, and why.
    pub(crate) fn refusal<DB: sql_traits::traits::DatabaseLike>(
        &self,
        options: &TranslationContext<'_, DB>,
    ) -> (Option<Expr>, String) {
        let differs = self
            .assignments
            .iter()
            .map(|(column, value)| {
                null_safe_neq(
                    prefixed_column_expr("NEW", column),
                    Expr::Nested(Box::new(value.clone())),
                )
            })
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::Or,
                    right: Box::new(right),
                }
            });
        let columns: Vec<&str> = self.columns().collect();
        let message = format!(
            "trigger \"{}\" assigns {} of \"{}\", so a row inserted past the view must hold the \
             value it assigns",
            self.name,
            columns.join(", "),
            self.table.name
        );
        (merge_conditions(delivery_guard(options), differs), message)
    }
}

/// `value` with each column of `NEW` replaced by what `row` holds in it.
fn over_row(value: &Expr, row: &[(String, Expr)]) -> Expr {
    if let Some(column) = new_column(value)
        && let Some((_, held)) = row.iter().find(|(read, _)| read.eq_ignore_ascii_case(column))
    {
        return held.clone();
    }
    map_expr_children(value, &|child| over_row(child, row))
}

/// The column of `NEW` that `expr` is.
fn new_column(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::CompoundIdentifier(parts) => {
            match parts.as_slice() {
                [row, column] if row.value.eq_ignore_ascii_case("NEW") => Some(&column.value),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The columns of `NEW` that `value` reads, `None` where something besides
/// them decides it.
pub(super) fn columns_read(value: &Expr) -> Option<BTreeSet<String>> {
    let mut columns = BTreeSet::new();
    let walked: ControlFlow<()> = walk_expressions(value, |expr| {
        let decided = match expr {
            Expr::CompoundIdentifier(_) => {
                new_column(expr).map(|column| columns.insert(column.to_owned())).is_some()
            }
            Expr::Value(value) => !matches!(value.value, Value::Placeholder(_)),
            _ => is_deterministic(expr),
        };
        if decided { ControlFlow::Continue(()) } else { ControlFlow::Break(()) }
    });
    walked.is_continue().then_some(columns)
}

/// Whether `expr`, an operator or a call, answers the same for the same
/// operands within one statement.
pub(super) fn is_deterministic(expr: &Expr) -> bool {
    match expr {
        Expr::Function(call) => {
            matches!(call.args, FunctionArguments::List(_))
                && call.over.is_none()
                && last_ident(&call.name).is_some_and(|name| {
                    DETERMINISTIC.contains(&name.value.to_ascii_lowercase().as_str())
                })
        }
        Expr::Nested(_)
        | Expr::Case { .. }
        | Expr::BinaryOp { .. }
        | Expr::UnaryOp { .. }
        | Expr::Cast { .. }
        | Expr::Between { .. }
        | Expr::IsNull { .. }
        | Expr::IsNotNull { .. }
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsDistinctFrom(..)
        | Expr::IsNotDistinctFrom(..) => true,
        _ => false,
    }
}

/// What a value is once its column is known to be `NULL` or not.
#[derive(PartialEq)]
enum Settled<'e> {
    /// The column itself.
    Own,
    Null,
    /// A value that does not read the column.
    Other(&'e Expr),
}

/// Whether `value`, assigned to `column` and computed again from its own
/// result, answers that result.
pub(super) fn settles(value: &Expr, column: &str) -> bool {
    match value {
        Expr::Nested(inner) => settles(inner, column),
        value if !reads(value, column) || is_column(value, column) => true,
        Expr::Case { operand: None, conditions, else_result, .. }
            if conditions.iter().all(|when| !reads(&when.condition, column)) =>
        {
            conditions.iter().all(|when| settles(&when.result, column))
                && else_result.as_ref().is_none_or(|otherwise| settles(otherwise, column))
        }
        value => {
            match (settled(value, column, true), settled(value, column, false)) {
                (Some(_), Some(Settled::Own)) | (Some(Settled::Own | Settled::Null), Some(_)) => {
                    true
                }
                (Some(from_null), Some(from_value)) => from_null == from_value,
                _ => false,
            }
        }
    }
}

fn reads(expr: &Expr, column: &str) -> bool {
    walk_expressions(expr, |expr| {
        if is_column(expr, column) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    })
    .is_break()
}

fn is_column(expr: &Expr, column: &str) -> bool {
    new_column(expr).is_some_and(|read| read.eq_ignore_ascii_case(column))
}

/// What `value` is where `column` is `NULL` or not, as `null` says, and `None`
/// where that does not decide it.
fn settled<'e>(value: &'e Expr, column: &str, null: bool) -> Option<Settled<'e>> {
    match value {
        Expr::Nested(inner) => settled(inner, column, null),
        Expr::Value(value) if value.value == Value::Null => Some(Settled::Null),
        value if is_column(value, column) => Some(if null { Settled::Null } else { Settled::Own }),
        value if !reads(value, column) => Some(Settled::Other(value)),
        Expr::Case { operand: None, conditions, else_result, .. } => {
            for when in conditions {
                if holds(&when.condition, column, null)? {
                    return settled(&when.result, column, null);
                }
            }
            match else_result {
                Some(otherwise) => settled(otherwise, column, null),
                None => Some(Settled::Null),
            }
        }
        Expr::Function(call)
            if last_ident(&call.name)
                .is_some_and(|name| name.value.eq_ignore_ascii_case("coalesce")) =>
        {
            let FunctionArguments::List(list) = &call.args else { return None };
            let (fallback, first) = list.args.split_last()?;
            for argument in first {
                match settled(function_arg_expr_or_err(argument).ok()?, column, null)? {
                    Settled::Null => {}
                    Settled::Own => return Some(Settled::Own),
                    Settled::Other(_) => return None,
                }
            }
            settled(function_arg_expr_or_err(fallback).ok()?, column, null)
        }
        _ => None,
    }
}

/// Whether `condition` holds where `column` is `NULL` or not, as `null` says,
/// and `None` where that does not decide it.
fn holds(condition: &Expr, column: &str, null: bool) -> Option<bool> {
    match condition {
        Expr::Nested(inner) => holds(inner, column, null),
        Expr::IsNull { expr: inner, .. } if is_column(inner, column) => Some(null),
        Expr::IsNotNull { expr: inner, .. } if is_column(inner, column) => Some(!null),
        Expr::UnaryOp { op: UnaryOperator::Not, expr } => {
            holds(expr, column, null).map(|held| !held)
        }
        _ => None,
    }
}

/// The triggers of `statements`, the batch, that are computed before their row
/// is stored. Of a batch translated against `starting`, those of that schema a
/// `COPY` of the batch may meet, whose values are the same where the replica
/// computes them again.
///
/// # Errors
///
/// Fails as the schema lookups do.
pub(crate) fn find<DB: sql_traits::traits::DatabaseLike>(
    (statements, outline): (&[Statement], &Outline),
    starting: Option<&DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<InsertStamp>, Error> {
    if options.get_delivery_function().is_none() || options.is_strict_rls_validation() {
        return Ok(Vec::new());
    }
    let declared: Vec<Cow<'_, CreateTrigger>> = match starting {
        Some(starting) => {
            if !statements.iter().any(|statement| matches!(statement, Statement::Copy { .. })) {
                return Ok(Vec::new());
            }
            starting
                .triggers()
                .map(|trigger| Cow::Owned(stored_declaration(trigger, starting)))
                .collect()
        }
        None => {
            statements
                .iter()
                .filter_map(|statement| {
                    match statement {
                        Statement::CreateTrigger(trigger) => Some(Cow::Borrowed(trigger)),
                        _ => None,
                    }
                })
                .collect()
        }
    };
    let mut stamps = Vec::new();
    for trigger in &declared {
        if let Some(stamp) = stamp(trigger, &declared, schema, options)?
            && (starting.is_some()
                || (is_steady(trigger, (statements, outline), schema)?
                    && !is_written_past(&stamp.table, schema, options)?))
        {
            stamps.push(stamp);
        }
    }
    Ok(stamps)
}

/// What `trigger`, among `declared`, assigns when the row alone decides it.
fn stamp<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    declared: &[Cow<'_, CreateTrigger>],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<InsertStamp>, Error> {
    if trigger.period != Some(TriggerPeriod::Before)
        || !trigger.events.contains(&TriggerEvent::Insert)
        || trigger.condition.is_some()
        || !is_slotted(trigger)
        || options.leaves_out_trigger(trigger)
    {
        return Ok(None);
    }
    let Some(table) = resolve_translation_table(schema, &trigger.table_name)? else {
        return Ok(None);
    };
    let (key, name) = trigger_key(trigger);
    if is_overlaid(table, options)
        || options.splits_trigger(trigger.name())
        || !has_backing_table(table, schema, options)?
        || is_plain_row_trigger(trigger, schema)?
    {
        return Ok(None);
    }
    // The translation of the trigger itself reports what it refuses.
    let Some((half, assignments)) = rewrite(trigger, table, schema, options).unwrap_or(None) else {
        return Ok(None);
    };
    if !decided_by_row::<DB>(&assignments, table, schema, options)? {
        return Ok(None);
    }
    let mut touched: BTreeSet<String> = BTreeSet::new();
    for (column, value) in &assignments {
        touched.insert(column.to_ascii_lowercase());
        touched.extend(
            columns_read(value).into_iter().flatten().map(|read| read.to_ascii_lowercase()),
        );
    }
    for other in fillers(&key, schema, options, false)? {
        if other.trigger() != trigger.name()
            && other.events().contains(&TriggerEvent::Insert)
            && touched.iter().any(|column| other.fills(column))
        {
            return Ok(None);
        }
    }
    for other in declared {
        let (other_key, other_name) = trigger_key(&**other);
        if other_key != key
            || other_name == name
            || other.period != Some(TriggerPeriod::Before)
            || !other.events.contains(&TriggerEvent::Insert)
        {
            continue;
        }
        let function = written_trigger_function(other, schema)?;
        let footprint = Footprint::of(&**other, function, schema, options)?;
        if assignments.iter().any(|(column, _)| footprint.reads_new(&column.to_ascii_lowercase())) {
            return Ok(None);
        }
    }
    Ok(Some(InsertStamp { table: key, half, name: trigger.name().to_owned(), assignments }))
}

/// The folded name of the `INSERT` half of `trigger` and the assignments of
/// the `UPDATE` it translates to, `None` where that translation holds more than
/// the `UPDATE` of the row it marks.
fn rewrite<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(String, Assignments)>, Error> {
    let registered = CreateTrigger { table_name: stored_table_name(table), ..trigger.clone() };
    let half = insert_half(&registered, schema);
    let name = folded_trigger_name(&half);
    Ok(assigned_values(half, schema, options)?
        .filter(|(condition, _)| *condition == delivery_guard(options))
        .map(|(_, assignments)| (name, assignments)))
}

/// The condition `trigger`, one firing on a single event, is translated to
/// fire under and the assignments of the `UPDATE` it translates to, `None`
/// where that translation holds more than the `UPDATE` of the row it marks.
///
/// # Errors
///
/// Fails as the trigger's translation does.
pub(super) fn assigned_values<DB: sql_traits::traits::DatabaseLike>(
    trigger: CreateTrigger,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(Option<Expr>, Assignments)>, Error> {
    let identity = super::reentry::row_identity(&trigger.table_name, schema)?;
    let translated = Statement::CreateTrigger(trigger).translate_with_warnings(
        schema,
        &options.with_written_schema(schema),
        &mut |_| {},
    )?;
    let [Statement::CreateTrigger(created)] = translated.as_slice() else { return Ok(None) };
    let body: Vec<&Statement> = created
        .statements
        .iter()
        .flat_map(sqlparser::ast::ConditionalStatements::statements)
        .collect();
    let [Statement::Insert(_), Statement::Update(update), Statement::Delete(_)] = body.as_slice()
    else {
        return Ok(None);
    };
    let own_row = update.selection.as_ref().is_some_and(|selection| {
        matches!(selection, Expr::BinaryOp { left, op: BinaryOperator::Eq, right }
            if matches!(&**left, Expr::Identifier(row) if row.value == identity)
                && new_column(right) == Some(identity))
    });
    if !own_row {
        return Ok(None);
    }
    Ok(update
        .assignments
        .iter()
        .map(|assignment| {
            match &assignment.target {
                AssignmentTarget::ColumnName(column) => {
                    last_ident(column)
                        .map(|column| (column.value.clone(), assignment.value.clone()))
                }
                AssignmentTarget::Tuple(_) => None,
            }
        })
        .collect::<Option<Vec<_>>>()
        .map(|assignments| (created.condition.clone(), assignments)))
}

/// Whether the view and the guard compute the same `assignments` for a row of
/// `table`, the guard reading what the view wrote.
fn decided_by_row<DB: sql_traits::traits::DatabaseLike>(
    assignments: &[(String, Expr)],
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let columns = trigger_columns(table, schema, options)?;
    // SQLite shows a `BEFORE` trigger -1 for the `rowid` it is to draw.
    let mut keys = table.primary_key_columns(schema)?;
    let key = keys.next().filter(|_| keys.next().is_none());
    for (assigned, value) in assignments {
        let Some(read) = columns_read(value) else { return Ok(false) };
        if !settles(value, assigned) {
            return Ok(false);
        }
        for column in read {
            let other = !column.eq_ignore_ascii_case(assigned);
            if other
                && (assignments.iter().any(|(own, _)| own.eq_ignore_ascii_case(&column))
                    || key.is_some_and(|key| key.column_name().eq_ignore_ascii_case(&column)))
            {
                return Ok(false);
            }
            let Some(held) =
                columns.iter().find(|declared| declared.name.eq_ignore_ascii_case(&column))
            else {
                return Ok(false);
            };
            let deterministic = held.is_forwarded()
                && held
                    .omitted_value(schema, options, &mut |_| {})
                    .is_ok_and(|default| columns_read(&default).is_some());
            if !deterministic {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether `statements` create `trigger` and the functions it runs once for
/// good, drop it nowhere, and write no row of its table before it exists.
fn is_steady<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    (statements, outline): (&[Statement], &Outline),
    schema: &DB,
) -> Result<bool, Error> {
    let (key, name) = trigger_key(trigger);
    let Some(body) = &trigger.exec_body else { return Ok(false) };
    let declared = crate::impls::trigger_function::trigger_function(schema, &body.func_desc.name)?;
    let Some(reach) =
        body_reach(&body.func_desc.name, declared, schema, &mut ReadBodies::default())
    else {
        return Ok(false);
    };
    let mut created = BTreeSet::new();
    let mut table_exists = false;
    let mut in_force = false;
    for (index, statement) in statements.iter().enumerate() {
        match statement {
            Statement::CreateTable(table) if folded(&table.name) == key.name => {
                table_exists = true;
            }
            Statement::CreateTrigger(other)
                if trigger_key(other) == (key.clone(), name.clone()) =>
            {
                if in_force || !table_exists || outline.undoes(index) {
                    return Ok(false);
                }
                in_force = true;
            }
            Statement::DropTrigger(drop) if folded(&drop.trigger_name) == name => {
                return Ok(false);
            }
            Statement::CreateFunction(function) => {
                let function = folded(&function.name);
                if reach.functions.contains(&function) && !created.insert(function) {
                    return Ok(false);
                }
            }
            Statement::Insert(_) | Statement::Copy { .. } | Statement::Query(_)
                if !in_force && names_relation(statement, &key.name) =>
            {
                return Ok(false);
            }
            _ => {}
        }
    }
    Ok(in_force)
}

/// Whether `statement`, one reading or writing rows, names `relation`, folded.
fn names_relation(statement: &Statement, relation: &str) -> bool {
    let target = match statement {
        Statement::Insert(Insert { table: TableObject::TableName(name), .. })
        | Statement::Copy {
            source: sqlparser::ast::CopySource::Table { table_name: name, .. },
            ..
        } => Some(name),
        _ => None,
    };
    target.is_some_and(|name| folded(name) == relation)
        || walk_relations(statement, |name| {
            if folded(name) == relation {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
}

/// Whether a function body or another view of `schema` inserts into `table`,
/// which can reach its backing table past its own view.
fn is_written_past<DB: sql_traits::traits::DatabaseLike>(
    table: &TableKey,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    for view in schema.views() {
        if inserts_into_table(view, table, schema, options)? {
            return Ok(true);
        }
    }
    let mut bodies = ReadBodies::default();
    Ok(schema.functions().any(|function| inserts_into(function, &table.name, schema, &mut bodies)))
}

/// Writes into `insert`, rows of literals for the backing table of `table`,
/// what the table's stamps assign.
///
/// # Errors
///
/// Fails as the translation of a default does.
pub(crate) fn stamp_rows<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<(), Error> {
    let Some(SetExpr::Values(values)) = insert.source.as_mut().map(|source| &mut *source.body)
    else {
        return Ok(());
    };
    let mut declared: Option<Vec<TriggerColumn>> = None;
    for stamp in options.insert_stamps_on(table) {
        let declared = match &declared {
            Some(declared) => declared,
            None => declared.insert(trigger_columns(table, schema, options)?),
        };
        let position = |column: &str| {
            insert.columns.iter().position(|name| {
                last_ident(name).is_some_and(|name| name.value.eq_ignore_ascii_case(column))
            })
        };
        for row in &mut values.rows {
            let mut stamped = Vec::with_capacity(stamp.assignments.len());
            for column in stamp.columns() {
                let mut written = |read: &str| {
                    match position(read) {
                        Some(position) => Ok(row.content[position].clone()),
                        None => omitted(declared, read, schema, options, &mut *emit),
                    }
                };
                if let Some(value) = stamp.stored_value(column, &mut written, options)? {
                    stamped.push((position(column), value));
                }
            }
            for (position, value) in stamped {
                match position {
                    Some(position) => row.content[position] = value,
                    None => row.content.push(value),
                }
            }
        }
        let added: Vec<_> = stamp
            .columns()
            .filter(|column| position(column).is_none())
            .map(generated_object_name)
            .collect();
        insert.columns.extend(added);
    }
    Ok(())
}

/// What a row omitting `column` holds in it before its triggers fire.
fn omitted<DB: sql_traits::traits::DatabaseLike>(
    declared: &[TriggerColumn],
    column: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    match declared.iter().find(|declared| declared.name.eq_ignore_ascii_case(column)) {
        Some(declared) => declared.omitted_value(schema, options, emit),
        None => Ok(Expr::Value(Value::Null.with_empty_span())),
    }
}
