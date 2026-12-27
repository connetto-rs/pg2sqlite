//! The marker rows that keep a maintenance trigger's own write from firing
//! the triggers PostgreSQL does not fire for it.
//!
//! A `BEFORE` row trigger assigning `NEW` columns runs as an `AFTER` trigger
//! whose body writes the assigned values over the row with an `UPDATE`, and
//! under `recursive_triggers = ON` that `UPDATE` fires the table's `UPDATE`
//! triggers again. The body holds the row's `rowid` in its table's marker
//! table for the duration of the `UPDATE`, with the event the body runs
//! after, and every `BEFORE` or `AFTER UPDATE` trigger fires only on a row
//! the marker table does not hold, since PostgreSQL fires no trigger for
//! what a `BEFORE` trigger assigns. They read the marker at `OLD.rowid`, which
//! the body's write keeps where it moves the row. Those triggers name the
//! marker table whether or not the table has a maintenance trigger yet, so one
//! created later needs none of them translated again.
//!
//! The row-security guard on the table's `UPDATE` reads the marker too.
//! PostgreSQL holds the row a `BEFORE INSERT` trigger returns to the `INSERT`
//! policies alone, so the guard lets the `INSERT` body's write past the
//! `UPDATE` policies. It holds the row a `BEFORE UPDATE` trigger returns to
//! the `UPDATE` policies' checks of the new row, whose existing row the
//! caller's `UPDATE` already answered for, so the guard lets the `UPDATE`
//! body's write past their `USING`.
//!
//! Each table has a marker table of its own, named after the table and named
//! in every trigger as a table. SQLite rewrites those references when the
//! marker table is renamed along with its table, where a literal naming the
//! table would keep the name the table had when each trigger was created.
//!
//! An aborted statement takes the marker back with it. A caller statement
//! written `OR FAIL` keeps the rows before a failing one, so a failure inside
//! the body's `UPDATE` would leave the marker behind, and the row's
//! maintenance triggers would stop firing. PostgreSQL has no `OR FAIL`, and
//! no translated statement carries one.
//!
//! Under strict validation a table's view marks its forwarding insert in a
//! second marker table, so that the backing table's guard holds only the rows
//! a statement writes there directly to the `SELECT` policies. PostgreSQL
//! applies them to an `INSERT ... RETURNING` and to an `INSERT ... ON
//! CONFLICT` naming a conflict target, the inserts strict validation sends
//! past the view, and not to a plain insert. The view marks right before its
//! forwarding insert, whose `BEFORE INSERT` guard clears the mark, so a write
//! a trigger of the forwarded row makes is held to the policies again. A guard
//! judging the row once its triggers have filled it runs last and leaves the
//! mark to the view, which clears its own after the insert. An insert those
//! triggers make past the view then passes the `SELECT` policies, which the
//! server holds it to.
//!
//! The record table keeps per-row records a framed `AFTER UPDATE` trigger of
//! [`trigger_slots`](super::trigger_slots) reads, cleared by a `BEFORE
//! UPDATE` trigger skipping the row since no frame will claim them.

use alloc::collections::BTreeSet;
use core::ops::ControlFlow;

use sql_traits::utils::{identifier_resolution::is_temporary_schema, walk::walk_relations};
use sqlparser::ast::{
    BinaryOperator, DataType, Expr, Ident, ObjectName, ObjectNamePart, Statement, TriggerEvent,
};

use super::trigger_slots::TableKey;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        ast_builder,
        expr_helpers::is_null,
        function_helpers::{simple_function_expr, string_literal},
        object_name::{
            append_suffix, last_ident, last_ident_value_or_display, strip_folded_suffix,
        },
        query_builder::{from_relation, plain_table_factor, single_expr_query},
    },
    manifest::HelperKind,
};

/// What a table's name takes on to name its marker table.
const SUFFIX: &str = "_pg2sqlite_reentries";

/// What a table's name takes on to name the marker table of its view's
/// forwarding insert.
const FORWARD_SUFFIX: &str = "_pg2sqlite_forwards";

/// What a table's name takes on to name its record table.
const RECORD_SUFFIX: &str = "_pg2sqlite_records";

/// The record table's column holding the code of what a record is about,
/// which the frame writing it numbers.
pub(crate) const MEMBER: &str = "member";

/// The record table's column holding a recorded value.
pub(crate) const VALUE: &str = "value";

/// The record table's column holding the `id` of the frame that claimed the
/// record, `NULL` until one does.
pub(crate) const FRAME: &str = "frame";

/// The marker table's column holding the `rowid` of the row being written.
pub(crate) const ROW: &str = "row_id";

/// The marker table's column holding the event the body runs after.
const EVENT: &str = "event";

/// The event a maintenance body runs after, which its marker records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaintainedEvent {
    Insert,
    Update,
}

impl MaintainedEvent {
    /// Every event, in the order the marker table's check lists them.
    const ALL: [Self; 2] = [Self::Insert, Self::Update];

    /// The event a maintenance body running after `event` records, `None` for
    /// an event no maintenance body runs after.
    pub(crate) const fn after(event: &TriggerEvent) -> Option<Self> {
        match event {
            TriggerEvent::Insert => Some(Self::Insert),
            TriggerEvent::Update(_) => Some(Self::Update),
            _ => None,
        }
    }

    /// The event a maintenance trigger firing on `events` runs after. A
    /// trigger firing on `INSERT` and another event is split into an
    /// `INSERT` half and a half for the rest before its body is built.
    pub(crate) fn of(events: &[TriggerEvent]) -> Self {
        if events.iter().any(|event| matches!(event, TriggerEvent::Insert)) {
            Self::Insert
        } else {
            Self::Update
        }
    }

    const fn keyword(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
        }
    }
}

/// The marker table in its owner's SQLite namespace.
pub(crate) fn marker_table(table: &ObjectName) -> ObjectName {
    marker_name(table, SUFFIX)
}

/// The record table in its owner's SQLite namespace.
pub(crate) fn record_table(table: &ObjectName) -> ObjectName {
    marker_name(table, RECORD_SUFFIX)
}

fn marker_name(table: &ObjectName, suffix: &str) -> ObjectName {
    let mut name =
        append_suffix(&ObjectName(table.0.last().cloned().into_iter().collect()), suffix);
    if table.0.len() > 1
        && table
            .0
            .first()
            .and_then(ObjectNamePart::as_ident)
            .is_some_and(|schema| is_temporary_schema(&schema.value, schema.quote_style.is_some()))
    {
        name.0.insert(0, ObjectNamePart::Identifier(Ident::new("temp")));
    }
    name
}

/// Deletes the records of the row a `BEFORE UPDATE` trigger skips that no
/// frame claimed, from `records`.
pub(crate) fn clear_unclaimed(records: &ObjectName, identity: &str) -> Statement {
    ast_builder::delete(
        records.clone(),
        Some(Expr::BinaryOp {
            left: Box::new(marks_row("NEW", identity)),
            op: BinaryOperator::And,
            right: Box::new(is_null(Expr::Identifier(Ident::new(FRAME)))),
        }),
    )
}

/// The unshadowed SQLite row identity of a table.
pub(crate) fn row_identity<DB: sql_traits::traits::DatabaseLike>(
    table: &ObjectName,
    schema: &DB,
) -> Result<&'static str, crate::errors::Error> {
    use sql_traits::traits::{ColumnLike, TableLike};
    let table = crate::impls::object_name::resolve_translation_table(schema, table)?
        .expect("row maintenance belongs to a declared table");
    let mut aliases = [Some("rowid"), Some("_rowid_"), Some("oid")];
    for column in table.columns(schema)? {
        for alias in &mut aliases {
            if alias.is_some_and(|alias| column.column_name().eq_ignore_ascii_case(alias)) {
                *alias = None;
            }
        }
    }
    aliases.into_iter().flatten().next().ok_or_else(|| {
        crate::errors::Error::forward_refusal(
            "Trigger maintenance requires an unshadowed SQLite row identity.".to_string(),
        )
    })
}

/// Selects the marker of the row being written.
pub(crate) fn marks_row(row: &str, identity: &str) -> Expr {
    Expr::BinaryOp {
        left: Box::new(Expr::Identifier(Ident::new(ROW))),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::CompoundIdentifier(vec![Ident::new(row), Ident::new(identity)])),
    }
}

/// The condition holding unless `marker` holds a marker `selection` picks.
fn no_marker(marker: &ObjectName, selection: Expr) -> Expr {
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            Expr::Value(sqlparser::ast::Value::Number("1".to_string(), false).into()),
            from_relation(plain_table_factor(marker.clone())),
            Some(selection),
        )),
        negated: true,
    }
}

/// The condition holding unless `marker` holds the `rowid` of `row`, `NEW` or
/// `OLD`, so unless the row is a maintenance body's own write.
pub(crate) fn unmarked(marker: &ObjectName, row: &str, identity: &str) -> Expr {
    no_marker(marker, marks_row(row, identity))
}

/// The condition holding unless `marker` holds the `rowid` of `row` for the
/// body running after `event`, so unless the row is that body's own write.
pub(crate) fn unmarked_after(
    marker: &ObjectName,
    row: &str,
    event: MaintainedEvent,
    identity: &str,
) -> Expr {
    no_marker(
        marker,
        Expr::BinaryOp {
            left: Box::new(marks_row(row, identity)),
            op: BinaryOperator::And,
            right: Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Identifier(Ident::new(EVENT))),
                op: BinaryOperator::Eq,
                right: Box::new(string_literal(event.keyword())),
            }),
        },
    )
}

/// Records the row identity before the maintenance body's `UPDATE`.
pub(crate) fn mark(marker: &ObjectName, event: MaintainedEvent, identity: &str) -> Statement {
    ast_builder::insert(
        marker.clone(),
        [ROW, EVENT]
            .into_iter()
            .map(|column| ObjectName(vec![ObjectNamePart::Identifier(Ident::new(column))]))
            .collect(),
        ast_builder::values(vec![vec![
            Expr::CompoundIdentifier(vec![Ident::new("NEW"), Ident::new(identity)]),
            string_literal(event.keyword()),
        ]]),
    )
}

/// Clears the marker [`mark`] recorded, after the maintenance body's
/// `UPDATE`.
pub(crate) fn unmark(marker: &ObjectName, identity: &str) -> Statement {
    ast_builder::delete(marker.clone(), Some(marks_row("NEW", identity)))
}

/// The marker table of `table`'s view's forwarding insert.
pub(crate) fn forward_marker_table(table: &ObjectName) -> ObjectName {
    marker_name(table, FORWARD_SUFFIX)
}

/// Records in `marker` that the view is forwarding a row.
pub(crate) fn mark_forward(marker: &ObjectName) -> Statement {
    ast_builder::insert(
        marker.clone(),
        vec![ObjectName(vec![ObjectNamePart::Identifier(Ident::new("id"))])],
        ast_builder::values(vec![vec![Expr::Value(sqlparser::ast::Value::Null.into())]]),
    )
}

/// Clears the mark [`mark_forward`] recorded, as the guard passes the
/// forwarded row.
pub(crate) fn clear_forward(marker: &ObjectName) -> Statement {
    ast_builder::delete(marker.clone(), None)
}

/// Clears the latest mark [`mark_forward`] recorded, leaving the marks of the
/// forwarding inserts it is nested in.
pub(crate) fn clear_latest_forward(marker: &ObjectName) -> Statement {
    let id = || Expr::Identifier(Ident::new("id"));
    let latest = Expr::Subquery(Box::new(single_expr_query(
        simple_function_expr("max", vec![id()], None),
        from_relation(plain_table_factor(marker.clone())),
        None,
    )));
    ast_builder::delete(
        marker.clone(),
        Some(Expr::BinaryOp {
            left: Box::new(id()),
            op: BinaryOperator::Eq,
            right: Box::new(latest),
        }),
    )
}

/// The condition holding unless the view is forwarding a row.
pub(crate) fn not_forwarding(marker: &ObjectName) -> Expr {
    no_marker(marker, Expr::Value(sqlparser::ast::Value::Boolean(true).into()))
}

/// The name `marker` takes on `suffix` to, when it ends with `suffix`.
fn stripped<'m>(marker: &'m ObjectName, suffix: &str) -> Option<&'m str> {
    strip_folded_suffix(&last_ident(marker)?.value, suffix)
}

/// The name of the table `marker` belongs to, when `marker` names a marker
/// table of any kind.
pub(crate) fn marked_table(marker: &ObjectName) -> Option<&str> {
    stripped(marker, SUFFIX)
        .or_else(|| stripped(marker, FORWARD_SUFFIX))
        .or_else(|| stripped(marker, RECORD_SUFFIX))
}

/// Whether `name` names a marker table.
pub(crate) fn is_marker_table(name: &ObjectName) -> bool {
    marked_table(name).is_some()
}

/// The kind of marker table `name` names, `None` for any other name.
pub(crate) fn helper_kind(name: &ObjectName) -> Option<HelperKind> {
    [
        (SUFFIX, HelperKind::ReentryMarker),
        (FORWARD_SUFFIX, HelperKind::ForwardingMarker),
        (RECORD_SUFFIX, HelperKind::TriggerRecords),
    ]
    .into_iter()
    .find_map(|(suffix, kind)| stripped(name, suffix).map(|_| kind))
}

/// The folded name SQLite files `name` under, which the marker tables are
/// followed by.
fn table_key(name: &ObjectName) -> TableKey {
    TableKey {
        temporary: is_temporary_marker(name),
        name: last_ident_value_or_display(name).to_ascii_lowercase(),
    }
}

fn is_temporary_marker(name: &ObjectName) -> bool {
    name.0.len() > 1
        && name.0[0].as_ident().is_some_and(|schema| schema.value.eq_ignore_ascii_case("temp"))
}

/// The marker tables the replica has, followed through a batch so that each
/// statement creates the marker tables it names.
#[derive(Clone, Default)]
pub(crate) struct MarkerTables {
    /// Created by a statement of the batch, by folded marker table name.
    created: BTreeSet<TableKey>,
}

impl MarkerTables {
    /// Appends to `emitted` the marker tables its statements name and do not
    /// find.
    pub(crate) fn create_named(&mut self, emitted: &mut Vec<Statement>) {
        let mut named = Vec::new();
        for statement in emitted.iter() {
            let _ = walk_relations(statement, |name: &ObjectName| {
                let key = table_key(name);
                if is_marker_table(name)
                    && !self.created.contains(&key)
                    && !named.iter().any(|(known, _)| *known == key)
                {
                    named.push((key, name.clone()));
                }
                ControlFlow::<()>::Continue(())
            });
        }
        for (key, marker) in named {
            self.created.insert(key);
            emitted.push(create(marker));
        }
    }
}

/// `CREATE TABLE IF NOT EXISTS <marker> (id INTEGER PRIMARY KEY, row_id
/// INTEGER NOT NULL, event TEXT NOT NULL CHECK (event IN ('INSERT',
/// 'UPDATE'))) STRICT`, `CREATE TABLE IF NOT EXISTS <marker> (id INTEGER
/// PRIMARY KEY) STRICT` for a forwarding marker, and `CREATE TABLE IF NOT
/// EXISTS <records> (id INTEGER PRIMARY KEY, row_id INTEGER NOT NULL, member
/// INTEGER NOT NULL, value ANY, frame INTEGER) STRICT` for a record table.
fn create(marker: ObjectName) -> Statement {
    let columns = if stripped(&marker, FORWARD_SUFFIX).is_some() {
        vec![super::rls::generated_key_column()]
    } else if stripped(&marker, RECORD_SUFFIX).is_some() {
        vec![
            super::rls::generated_key_column(),
            super::rls::generated_table_column(ROW, DataType::Integer(None), true),
            super::rls::generated_table_column(MEMBER, DataType::Integer(None), true),
            super::rls::generated_table_column(
                VALUE,
                DataType::Custom(
                    ObjectName(vec![ObjectNamePart::Identifier(Ident::new("ANY"))]),
                    Vec::new(),
                ),
                false,
            ),
            super::rls::generated_table_column(FRAME, DataType::Integer(None), false),
        ]
    } else {
        vec![
            super::rls::generated_key_column(),
            super::rls::generated_table_column(ROW, DataType::Integer(None), true),
            super::rls::generated_text_column(
                EVENT,
                super::rls::one_of(EVENT, &MaintainedEvent::ALL.map(MaintainedEvent::keyword)),
            ),
        ]
    };
    let temporary = is_temporary_marker(&marker);
    let mut statement = ast_builder::create_table(marker, columns);
    if let Statement::CreateTable(create) = &mut statement {
        create.temporary = temporary;
    }
    statement
}
