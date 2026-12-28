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
//!
//! PostgreSQL runs the `AFTER` triggers an action fires once the statement ran
//! those of the referenced table for every row it changed. SQLite fires them
//! as the action writes, so an action firing one that a later trigger of the
//! referenced table meets runs as a trigger after them all. It stays in its
//! place where a later member touches the rows it writes, or where it leads
//! back to the referenced table, whose trigger SQLite would not fire again.
//! A statement changing several referenced rows still interleaves them, which
//! [`reordered`] reports.

use alloc::{collections::BTreeSet, rc::Rc};

use sql_traits::traits::{ColumnLike, ForeignKeyLike, FunctionLike, PolicyLike, TableLike};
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
            plpgsql::{ReadBodies, body_reach, relations_read},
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

/// The name the key at `position` sorts under when it runs after every other
/// member, no name PostgreSQL stores sorting after it.
pub(super) fn last_key_sort(position: usize) -> String {
    format!("{}{}", char::MAX, key_sort(position))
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
    /// A trigger on the referenced table after its other `AFTER` row triggers
    /// on the event, so that the triggers it fires run after them.
    Last,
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
    /// Adds what `other` touches.
    fn extend(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::Every, _) => {}
            (_, Self::Every) => *self = Self::Every,
            (
                Self::Tables { reads, writes },
                Self::Tables { reads: other_reads, writes: other_writes },
            ) => {
                reads.extend(other_reads);
                writes.extend(other_writes);
            }
        }
    }

    /// Whether it may write `table`, folded.
    fn may_write(&self, table: &str) -> bool {
        match self {
            Self::Every => true,
            Self::Tables { writes, .. } => writes.contains(table),
        }
    }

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
    /// The trigger's name as written, for a user trigger.
    trigger: Option<String>,
}

/// What a key's action does, apart from the `AFTER` triggers it fires.
struct Cascade {
    /// What its writes touch, those of the keys and `BEFORE` triggers they
    /// fire included.
    direct: Touches,
    /// The `AFTER` row triggers its writes fire.
    fired: Vec<Fired>,
}

/// An `AFTER` row trigger an action fires.
struct Fired {
    /// Its name as written.
    name: String,
    touches: Touches,
}

impl Cascade {
    /// Whether the outcome of a trigger it fires and of `touches` depends on
    /// which runs first.
    fn fires_into(&self, touches: &Touches) -> bool {
        self.fired.iter().any(|fired| fired.touches.meets(touches))
    }
}

/// The members of an event with what their actions do.
struct Siblings {
    members: Vec<Member>,
    /// What each member that is an action does, by the member's index.
    actions: Vec<Option<Cascade>>,
    /// The actions that run after every other member, by index.
    last: Vec<usize>,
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
    let Some((Siblings { members, last, .. }, index, references_itself)) =
        siblings(key, event, schema, options)?
    else {
        return Ok(Placement::Native);
    };
    if last.contains(&index) {
        return Ok(Placement::Last);
    }
    let member = &members[index];
    let crowded = match member.role {
        // PostgreSQL checks once the statement wrote every row, a trigger as
        // each row is written, which agree only when the statement removes
        // rows another table references.
        Role::Check { .. } if event != Event::Delete || references_itself => false,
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

/// Triggers whose outcomes depend on which run first, by their names as
/// written.
pub(super) struct Reordered {
    /// Those of the referenced table, which PostgreSQL runs first.
    pub(super) triggers: Vec<String>,
    /// Those an action fires.
    pub(super) fired: Vec<String>,
}

/// The triggers of the referenced table of `key` on `event`, and those its
/// action fires, whose outcomes depend on which run first, `None` when there
/// are none. The replica may run the second before the first, where PostgreSQL
/// never does.
///
/// # Errors
///
/// Fails as [`placement`] does.
pub(super) fn reordered<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    event: Event,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Reordered>, Error> {
    let Some((Siblings { members, mut actions, .. }, index, _)) =
        siblings(key, event, schema, options)?
    else {
        return Ok(None);
    };
    let Some(cascade) = actions[index].take() else { return Ok(None) };
    let own: Vec<(&String, &Touches)> = members
        .iter()
        .filter_map(|member| Some((member.trigger.as_ref()?, &member.touches)))
        .collect();
    let triggers: Vec<String> = own
        .iter()
        .filter(|(_, touches)| cascade.fires_into(touches))
        .map(|(name, _)| (*name).clone())
        .collect();
    if triggers.is_empty() {
        return Ok(None);
    }
    let fired = cascade
        .fired
        .into_iter()
        .filter(|fired| own.iter().any(|(_, touches)| fired.touches.meets(touches)))
        .map(|fired| fired.name)
        .collect();
    Ok(Some(Reordered { triggers, fired }))
}

/// The members of `event` on the referenced table of `key`, the index of `key`
/// among them and whether it references its own table, `None` when the replica
/// runs no part of the key on the event.
fn siblings<DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'_, DB>,
    event: Event,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(Siblings, usize, bool)>, Error> {
    if options.is_foreign_keys_omitted()
        || OffReplica::referenced_by(
            &target_object_name(&key.constraint.referenced_table_name()),
            schema,
            options,
        )?
        .is_some()
    {
        return Ok(None);
    }
    let index = KeyIndex::of(schema, options)?;
    let Some(own) = index.named(key.table, key.name()) else { return Ok(None) };
    let graph = index.graph(schema)?;
    let child = graph.key(own).table;
    let Some(parent) = graph.key(own).parent(schema)? else { return Ok(None) };
    let members = members(parent, event, &graph, options)?;
    let Some(index) = members.iter().position(|member| member.key == Some(own)) else {
        return Ok(None);
    };
    let members = placed(members, parent, event, &graph, options)?;
    Ok(Some((members, index, core::ptr::eq(parent, child))))
}

/// `members`, those of `event` on `parent`, with what each action does and
/// the actions that run after every other member.
fn placed<DB: sql_traits::traits::DatabaseLike>(
    members: Vec<Member>,
    parent: &DB::Table,
    event: Event,
    graph: &Graph<'_, '_, DB>,
    options: &TranslationContext<'_, DB>,
) -> Result<Siblings, Error> {
    let mut actions: Vec<Option<Cascade>> = members.iter().map(|_| None).collect();
    let mut last = Vec::new();
    // The triggers an action fires pass no other when the table has none.
    if !members.iter().any(|member| member.role == Role::Trigger) {
        return Ok(Siblings { members, actions, last });
    }
    let mut bodies = ReadBodies::default();
    for (member, cascade) in members.iter().zip(&mut actions) {
        if let (Role::Action, Some(position)) = (member.role, member.key) {
            *cascade = Some(cascade_of(&graph.key(position), event, graph, options, &mut bodies)?);
        }
    }
    let table = parent.stored_table_name();
    for (index, cascade) in actions.iter().enumerate() {
        let Some(cascade) = cascade else { continue };
        let later = index + 1..members.len();
        let passed = later.clone().any(|later| {
            members[later].role == Role::Trigger && cascade.fires_into(&members[later].touches)
        }) || last
            .iter()
            .filter_map(|earlier: &usize| actions[*earlier].as_ref())
            .any(|earlier| earlier.fired.iter().any(|fired| cascade.fires_into(&fired.touches)));
        if !passed
            || cascade.direct.may_write(&table)
            || cascade.fired.iter().any(|fired| fired.touches.may_write(&table))
        {
            continue;
        }
        let mut observed = false;
        for later in later {
            observed = match &actions[later] {
                Some(action) => action.direct.meets(&cascade.direct),
                None => {
                    through_policies(&members[later].touches, graph, &mut bodies)?
                        .meets(&cascade.direct)
                }
            };
            if observed {
                break;
            }
        }
        if !observed {
            last.push(index);
        }
    }
    Ok(Siblings { members, actions, last })
}

/// What the action of `key` on `event` does.
fn cascade_of<'s, DB: sql_traits::traits::DatabaseLike>(
    key: &Key<'s, DB>,
    event: Event,
    graph: &Graph<'_, 's, DB>,
    options: &TranslationContext<'_, DB>,
    bodies: &mut ReadBodies,
) -> Result<Cascade, Error> {
    let action = match event {
        Event::Delete => key.constraint.on_delete(graph.schema),
        Event::Update => key.constraint.on_update(graph.schema),
    };
    let written = reached(written_by(key, event, action, graph.schema)?, graph)?;
    let mut fired: Vec<(&Rc<TableTrigger>, Touches)> = Vec::new();
    let mut direct = Touches::Tables { reads: BTreeSet::new(), writes: BTreeSet::new() };
    for firing in &written {
        direct.extend(Touches::Tables {
            reads: BTreeSet::new(),
            writes: BTreeSet::from([firing.table.stored_table_name().into_owned()]),
        });
        let table = TableKey::from(firing.table);
        for trigger in options.batch_triggers() {
            if trigger.table != table
                || !trigger.row_level
                || trigger.deferred
                || !fires_as(trigger, firing)
                || options.is_left_out_trigger(&trigger.name, &trigger.table, &trigger.folded_name)
                || fired.iter().any(|(held, _)| Rc::ptr_eq(held, trigger))
            {
                continue;
            }
            let touches = trigger_touches(trigger.function.as_ref(), graph, options, bodies)?;
            if trigger.period == Some(TriggerPeriod::After) {
                fired.push((trigger, touches));
            } else {
                direct.extend(touches);
            }
        }
    }
    let fired = fired
        .into_iter()
        .map(|(trigger, touches)| Fired { name: trigger.name.clone(), touches })
        .collect();
    Ok(Cascade { direct, fired })
}

/// Every row `start` stands for, with those the actions of the keys of
/// `graph` write from it.
fn reached<'s, DB: sql_traits::traits::DatabaseLike>(
    start: Firing<'s, DB>,
    graph: &Graph<'_, 's, DB>,
) -> Result<Vec<Firing<'s, DB>>, Error> {
    let mut reached: Vec<Firing<'s, DB>> = Vec::new();
    let mut pending = vec![start];
    while let Some(firing) = pending.pop() {
        if reached.contains(&firing) {
            continue;
        }
        follow_actions(&firing, graph, &mut pending)?;
        reached.push(firing);
    }
    Ok(reached)
}

/// Adds to `pending` the rows the actions of the keys of `graph` write as
/// `firing` changes the rows they reference.
fn follow_actions<'s, DB: sql_traits::traits::DatabaseLike>(
    firing: &Firing<'s, DB>,
    graph: &Graph<'_, 's, DB>,
    pending: &mut Vec<Firing<'s, DB>>,
) -> Result<(), Error> {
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
    Ok(())
}

/// `touches` with what the policies of the tables it names read, every table
/// when it names a relation that is no table, whose definition may read any.
fn through_policies<DB: sql_traits::traits::DatabaseLike>(
    touches: &Touches,
    graph: &Graph<'_, '_, DB>,
    bodies: &mut ReadBodies,
) -> Result<Touches, Error> {
    let schema = graph.schema;
    let Touches::Tables { reads, writes } = touches else { return Ok(Touches::Every) };
    let mut read = BTreeSet::new();
    let mut pending: Vec<String> = reads.iter().chain(writes).cloned().collect();
    while let Some(name) = pending.pop() {
        if read.contains(&name) {
            continue;
        }
        let Some(table) = schema.tables().find(|table| table.stored_table_name() == name.as_str())
        else {
            return Ok(Touches::Every);
        };
        read.insert(name);
        if !table.has_row_level_security(schema)? {
            continue;
        }
        for policy in table.policies(schema)? {
            let clauses = [policy.using_expression(schema)?, policy.check_expression(schema)?];
            for clause in clauses.into_iter().flatten() {
                pending.extend(relations_read(clause, schema));
            }
            for function in policy.using_functions(schema)?.chain(policy.check_functions(schema)?) {
                let name = target_object_name(&function.target_name());
                let Some(reach) = body_reach(&name, Some(function), schema, bodies) else {
                    return Ok(Touches::Every);
                };
                pending.extend(reach.relations);
            }
        }
    }
    Ok(Touches::Tables { reads: read, writes: writes.clone() })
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
        members.push(Member {
            sort: key_sort(position),
            role,
            touches,
            key: Some(position),
            trigger: None,
        });
    }
    let table = TableKey::from(parent);
    let mut bodies = ReadBodies::default();
    for trigger in options.batch_triggers() {
        if trigger.table != table
            || !trigger.row_level
            || trigger.deferred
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
            trigger: Some(trigger.name.clone()),
        });
    }
    members.sort_by(|first, second| first.sort.cmp(&second.sort));
    Ok(members)
}

/// Whether the rows `firing` stands for fire `trigger`.
fn fires_as<DB: sql_traits::traits::DatabaseLike>(
    trigger: &TableTrigger,
    firing: &Firing<'_, DB>,
) -> bool {
    trigger.events.iter().any(|event| {
        match (event, firing.event) {
            (TriggerEvent::Delete, Event::Delete) => true,
            (TriggerEvent::Update(columns), Event::Update) => {
                columns.is_empty()
                    || columns.iter().any(|column| {
                        firing
                            .columns
                            .iter()
                            .any(|written| written.eq_ignore_ascii_case(&column.value))
                    })
            }
            _ => false,
        }
    })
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
        follow_actions(&firing, graph, &mut pending)?;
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
