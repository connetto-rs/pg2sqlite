//! PostgreSQL's order among the `AFTER` row triggers of a referenced table on
//! one event. Each foreign key into the table runs there as a trigger named
//! `RI_ConstraintTrigger_a_` and its OID, so the keys run in creation order
//! among the table's own triggers, which run in name order.
//!
//! The replica keeps a key native where SQLite's timing gives PostgreSQL's
//! outcome. SQLite runs a native action and a `RESTRICT` check while writing
//! the row, before every `AFTER` trigger, and a `NO ACTION` check once the
//! statement ends. A native action or `RESTRICT` check therefore runs as a
//! trigger once a member PostgreSQL runs before it may see or change what it
//! touches, and a `NO ACTION` check once a member PostgreSQL runs after it may
//! change what it reads. A check runs as a trigger only on a delete from a
//! table other than the referencing one, and a `RESTRICT` check only once
//! the server's major is named.

use alloc::collections::BTreeSet;

use sql_traits::traits::{ColumnLike, ForeignKeyLike, TableLike};
use sqlparser::ast::{ObjectName, ReferentialAction, TriggerEvent, TriggerPeriod};

use super::{Event, Firing, Graph, Key, KeyIndex, writes_rows, written_by};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::target_object_name,
        translator_impls::{
            off_replica::OffReplica,
            plpgsql::{ReadBodies, body_reach},
            trigger_slots::TableKey,
        },
        trigger_function::trigger_function,
    },
    options::{TableTrigger, TranslationContext},
};

const KEY_TRIGGER_PREFIX: &str = "RI_ConstraintTrigger_a_";

/// The name the key at `position` among the keys a schema holds sorts under
/// among its referenced table's triggers.
pub(super) fn key_sort(position: usize) -> String {
    format!("{KEY_TRIGGER_PREFIX}{position:010}")
}

/// Where the replica runs the part of a key that one event of its referenced
/// table fires.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    /// SQLite's own foreign key.
    Native,
    /// A trigger on the referenced table, in PostgreSQL's order with the
    /// table's other `AFTER` row triggers on the event.
    Ordered,
}

/// The tables a member reads and writes, folded.
enum Touches {
    /// Every table, for a member whose writes fire a user trigger or whose
    /// body the replica cannot read.
    Every,
    /// The tables it only reads, and those it writes and may read.
    Tables { reads: BTreeSet<String>, writes: BTreeSet<String> },
}

impl Touches {
    /// Whether the outcome of `self` and `other` depends on which runs first.
    fn meets(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Every, _) | (_, Self::Every) => true,
            (
                Self::Tables { reads, writes },
                Self::Tables { reads: other_reads, writes: other_writes },
            ) => {
                let touched = |reads: &BTreeSet<String>, writes: &BTreeSet<String>, table| {
                    reads.contains(table) || writes.contains(table)
                };
                writes.iter().any(|table| touched(other_reads, other_writes, table))
                    || other_writes.iter().any(|table| touched(reads, writes, table))
            }
        }
    }
}

/// What a member does on the event.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A user trigger.
    Trigger,
    /// A key's check, `RESTRICT` or `NO ACTION`.
    Check { restrict: bool },
    /// A key's action writing referencing rows.
    Action,
}

/// One `AFTER` row trigger PostgreSQL runs on the event.
struct Member {
    /// The name PostgreSQL orders the member by.
    sort: String,
    role: Role,
    touches: Touches,
    /// The member's position among the keys the schema holds, for a key.
    key: Option<usize>,
}

/// Where the replica runs the part of `key` that `event` of its referenced
/// table fires, as `schema` holds the key and its siblings.
///
/// # Errors
///
/// Fails when a table, key or trigger function does not resolve.
pub(super) fn placement<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    event: Event,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Placement, Error> {
    if options.is_foreign_keys_omitted()
        || OffReplica::referenced_by(
            &target_object_name(&key.constraint.referenced_table_name()),
            schema,
            options,
        )?
        .is_some()
    {
        return Ok(Placement::Native);
    }
    let index = KeyIndex::of(schema, options)?;
    let Some(own) = index.named(key.table, key.name()) else {
        return Ok(Placement::Native);
    };
    let graph = index.graph(schema)?;
    let child = graph.key(own).table;
    let Some(parent) = graph.key(own).parent(schema)? else { return Ok(Placement::Native) };
    let members = members(parent, event, &graph, options)?;
    let Some(index) = members.iter().position(|member| member.key == Some(own)) else {
        return Ok(Placement::Native);
    };
    let member = &members[index];
    let crowded = match member.role {
        // PostgreSQL checks once the statement wrote every row, a trigger as
        // each row is written, which agree only when the statement removes
        // rows another table references.
        Role::Check { .. } if event != Event::Delete || core::ptr::eq(parent, child) => false,
        // Run as a trigger, a `RESTRICT` refuses with the SQLSTATE of the
        // server's major.
        Role::Check { restrict: true } if options.get_postgres_major().is_none() => false,
        Role::Check { restrict: false } => {
            members[index + 1..].iter().any(|later| member.touches.meets(&later.touches))
        }
        _ => members[..index].iter().any(|earlier| earlier.touches.meets(&member.touches)),
    };
    Ok(if crowded { Placement::Ordered } else { Placement::Native })
}

/// The `AFTER` row triggers PostgreSQL runs on `event` of `parent`, in its
/// order.
fn members<DB: sql_traits::traits::DatabaseLike>(
    parent: &DB::Table,
    event: Event,
    graph: &Graph<'_, '_, DB>,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Member>, Error> {
    let schema = graph.schema;
    let mut members = Vec::new();
    for &(position, _) in graph.referencing(parent) {
        let key = graph.key(position);
        if key.references_withheld(schema, options)? {
            continue;
        }
        let action = match event {
            Event::Delete => key.constraint.on_delete(graph.schema),
            Event::Update => key.constraint.on_update(graph.schema),
        };
        let (role, touches) = match action {
            ReferentialAction::NoAction | ReferentialAction::Restrict
                if !key.queues(action, schema) =>
            {
                let tables: BTreeSet<String> = [
                    key.table.stored_table_name().into_owned(),
                    parent.stored_table_name().into_owned(),
                ]
                .into_iter()
                .collect();
                (
                    Role::Check { restrict: action == ReferentialAction::Restrict },
                    Touches::Tables { reads: tables, writes: BTreeSet::new() },
                )
            }
            written if writes_rows(written) => {
                (
                    Role::Action,
                    spread(vec![written_by(&key, event, written, schema)?], graph, options)?,
                )
            }
            _ => continue,
        };
        members.push(Member { sort: key_sort(position), role, touches, key: Some(position) });
    }
    let table = TableKey::from(parent);
    let mut bodies = ReadBodies::default();
    for trigger in options.batch_triggers() {
        if trigger.table != table
            || !trigger.row_level
            || trigger.period != Some(TriggerPeriod::After)
            || !fires_on(trigger, event)
            || options.is_left_out_trigger(&trigger.name, &trigger.table, &trigger.folded_name)
        {
            continue;
        }
        members.push(Member {
            sort: trigger.folded_name.clone(),
            role: Role::Trigger,
            touches: trigger_touches(trigger.function.as_ref(), graph, options, &mut bodies)?,
            key: None,
        });
    }
    members.sort_by(|first, second| first.sort.cmp(&second.sort));
    Ok(members)
}

fn fires_on(trigger: &TableTrigger, event: Event) -> bool {
    trigger.events.iter().any(|fired| {
        matches!(
            (fired, event),
            (TriggerEvent::Delete, Event::Delete) | (TriggerEvent::Update(_), Event::Update)
        )
    })
}

/// What a user trigger running `function` touches, every table when its body
/// cannot be read.
fn trigger_touches<DB: sql_traits::traits::DatabaseLike>(
    function: Option<&ObjectName>,
    graph: &Graph<'_, '_, DB>,
    options: &TranslationContext<'_, DB>,
    bodies: &mut ReadBodies,
) -> Result<Touches, Error> {
    let schema = graph.schema;
    let Some(function) = function else { return Ok(Touches::Every) };
    let declared = trigger_function(schema, function)?;
    let Some(reach) = body_reach(function, declared, schema, bodies) else {
        return Ok(Touches::Every);
    };
    let mut firings = Vec::new();
    for table in
        schema.tables().filter(|table| reach.written.contains(table.stored_table_name().as_ref()))
    {
        let columns =
            table.columns(schema)?.map(|column| column.column_name().to_owned()).collect();
        firings.push(Firing { table, event: Event::Delete, columns: Vec::new() });
        firings.push(Firing { table, event: Event::Update, columns });
    }
    let Touches::Tables { writes, .. } = spread(firings, graph, options)? else {
        return Ok(Touches::Every);
    };
    Ok(Touches::Tables { reads: reach.relations, writes })
}

/// The tables the writes `start` stands for reach through the actions of the
/// keys of `graph`, every table once one of them fires a user trigger.
fn spread<'s, DB: sql_traits::traits::DatabaseLike>(
    start: Vec<Firing<'s, DB>>,
    graph: &Graph<'_, 's, DB>,
    options: &TranslationContext<'_, DB>,
) -> Result<Touches, Error> {
    let mut seen: Vec<Firing<'s, DB>> = Vec::new();
    let mut tables = BTreeSet::new();
    let mut pending = start;
    while let Some(firing) = pending.pop() {
        if seen.contains(&firing) {
            continue;
        }
        if fires_user_trigger(firing.table, firing.event, options) {
            return Ok(Touches::Every);
        }
        tables.insert(firing.table.stored_table_name().into_owned());
        for (position, referenced) in graph.referencing(firing.table) {
            if !firing.acts_on(firing.table, referenced) {
                continue;
            }
            let key = graph.key(*position);
            let action = match firing.event {
                Event::Delete => key.constraint.on_delete(graph.schema),
                Event::Update => key.constraint.on_update(graph.schema),
            };
            if writes_rows(action) {
                pending.push(written_by(&key, firing.event, action, graph.schema)?);
            }
        }
        seen.push(firing);
    }
    Ok(Touches::Tables { reads: BTreeSet::new(), writes: tables })
}

/// Whether a row written on `table` by `event` fires a user trigger.
fn fires_user_trigger<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    event: Event,
    options: &TranslationContext<'_, DB>,
) -> bool {
    let table = TableKey::from(table);
    options.batch_triggers().iter().any(|trigger| {
        trigger.table == table
            && fires_on(trigger, event)
            && !options.is_left_out_trigger(&trigger.name, &trigger.table, &trigger.folded_name)
    })
}
