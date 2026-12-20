//! Row triggers that share a table, a timing and an event.
//!
//! PostgreSQL fires the row triggers of one table, timing and event in the
//! order of their names. SQLite documents no order among several triggers on
//! one event, and measured on 3.45 it fires the most recently created first.
//! Each such slot therefore becomes one SQLite trigger whose body runs every
//! member's translated body in name order, each under its own `WHEN`, which
//! [`create_trigger`](super::create_trigger) moves into the body for that
//! reason, past the conditions every member tests, which stay in the merged
//! trigger's `WHEN`. A trigger alone on its event keeps a SQLite trigger of its
//! own, named after it, with the event appended when it fires on several.
//!
//! [`Roster`] follows row triggers in statement order. Plain `CREATE TABLE`
//! declarations can share a rebuild because no parent write observes the
//! intermediate keys.
//!
//! | Input or job | Current slot | Pending slot |
//! | --- | --- | --- |
//! | Plain table adds a shared key | Hold rebuild | Move to latest contributor |
//! | Other plain table, `GRANT`, `REVOKE` | Keep | Keep |
//! | Reshape or trigger rebuild of this slot | Rebuild | Cancel pending and rebuild |
//! | Other source, even if skipped | Process | Flush first |
//! | End of batch | Finish | Flush first |
//! | Translation error | Discard batch | Discard batch |
//!
//! A flush replaces the installed names, twins and attachments at the last
//! contributing declaration and clears its pending entry.
//!
//! A table's `AFTER UPDATE` slot is framed by [`super::trigger_frame`] when the
//! table has `BEFORE UPDATE` triggers assigning `NEW` or its members name
//! different `UPDATE OF` columns.

use alloc::collections::{BTreeMap, BTreeSet};
use core::ops::ControlFlow;

use sql_traits::{
    structs::{ConstraintDeferral, TriggerRow},
    traits::{ColumnLike, FunctionLike, TableLike, TriggerLike},
    utils::{identifier_resolution::is_temporary_schema, walk::walk_relations},
};
use sqlparser::ast::{
    BeginEndStatements, BinaryOperator, ConditionalStatements, CreateTrigger, DropTrigger, Expr,
    Ident, ObjectName, ObjectNamePart, SelectItem, SetExpr, Statement, TriggerEvent, TriggerObject,
    TriggerObjectKind, TriggerPeriod, UnaryOperator,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{
            append_suffix, last_ident, quoted_ident, resolve_translation_table, stored_table_name,
            target_object_name, written_ident,
        },
        translator_impls::{
            create_trigger::{delivery_guard, merge_conditions, without_delivery_guard},
            hidden_referenced_rows::{is_key_trigger, key_member},
            trigger_frame::{Frame, FrameMember, guarded},
        },
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
};

/// When a row trigger fires relative to the row's write.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Timing {
    Before,
    After,
}

impl Timing {
    const fn of(period: Option<TriggerPeriod>) -> Option<Self> {
        match period {
            Some(TriggerPeriod::Before) => Some(Self::Before),
            Some(TriggerPeriod::After) => Some(Self::After),
            _ => None,
        }
    }

    const fn word(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// The write a row trigger fires on.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Insert,
    Update,
    Delete,
}

impl Event {
    fn of(event: &TriggerEvent) -> Option<Self> {
        match event {
            TriggerEvent::Insert => Some(Self::Insert),
            TriggerEvent::Update(_) => Some(Self::Update),
            TriggerEvent::Delete => Some(Self::Delete),
            TriggerEvent::Truncate => None,
        }
    }

    const fn word(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

/// One table, timing and event, whose row triggers PostgreSQL fires in name
/// order.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SlotKey {
    table: TableKey,
    timing: Timing,
    event: Event,
}

/// The name PostgreSQL stores for the last part of `name`, which folds an
/// undelimited identifier to lower case and keeps a delimited one.
pub(crate) fn folded(name: &ObjectName) -> String {
    last_ident(name).map_or_else(String::new, folded_ident)
}

pub(crate) fn folded_ident(ident: &Ident) -> String {
    folded_value(&ident.value, ident.quote_style.is_some())
}

/// The name PostgreSQL stores for the identifier `value`, delimited when
/// `quoted` holds.
pub(crate) fn folded_value(value: &str, quoted: bool) -> String {
    if quoted { value.to_owned() } else { value.to_ascii_lowercase() }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TableKey {
    pub(crate) temporary: bool,
    pub(crate) name: String,
}

impl<T: TableLike> From<&T> for TableKey {
    fn from(table: &T) -> Self {
        Self { temporary: table.is_temporary(), name: folded(&stored_table_name(table)) }
    }
}

/// Preserves the owner's schema when the rename destination is unqualified.
pub(crate) fn renamed_owner(from: &ObjectName, to: &ObjectName) -> ObjectName {
    if to.0.len() == 1 && from.0.len() > 1 {
        ObjectName(from.0[..from.0.len() - 1].iter().chain(&to.0).cloned().collect())
    } else {
        to.clone()
    }
}

/// The table's identity, including its temporary namespace.
pub(crate) fn table_key(name: &ObjectName) -> TableKey {
    let temporary = name.0.first().and_then(ObjectNamePart::as_ident).is_some_and(|schema| {
        name.0.len() > 1 && is_temporary_schema(&schema.value, schema.quote_style.is_some())
    });
    TableKey { temporary, name: folded(name) }
}

/// Names an emitted trigger in its owning table's database.
pub(crate) fn owned_name<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    table: &ObjectName,
    schema: &DB,
) -> Result<ObjectName, Error> {
    let owner = crate::impls::object_name::normalize_schema_qualified_object_name_for_sqlite(
        schema, table,
    )?;
    let temporary = resolve_translation_table(schema, table)?.is_some_and(TableLike::is_temporary);
    let qualifier = if temporary {
        Some(ObjectNamePart::Identifier(Ident::new("temp")))
    } else if owner.0.len() > 1 {
        owner.0.first().cloned()
    } else {
        None
    };
    Ok(ObjectName(qualifier.into_iter().chain(name.0.last().cloned()).collect()))
}

/// The name PostgreSQL stores for `trigger`, by which it orders a table's
/// triggers.
pub(crate) fn folded_trigger_name(trigger: &impl TriggerLike) -> String {
    folded_value(trigger.name(), trigger.name_is_quoted())
}

/// The name of `trigger`, quoted as written.
pub(crate) fn trigger_name(trigger: &impl TriggerLike) -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(written_ident(
        trigger.name(),
        trigger.name_is_quoted(),
    ))])
}

/// The name of the table or view `trigger` fires on, as the trigger names it.
pub(crate) fn trigger_relation_name(trigger: &impl TriggerLike) -> ObjectName {
    target_object_name(&trigger.target_relation_name())
}

/// The identity of the table or view `trigger` fires on.
pub(crate) fn trigger_table_key(trigger: &impl TriggerLike) -> TableKey {
    let target = trigger.target_relation_name();
    TableKey {
        temporary: target
            .schema()
            .is_some_and(|schema| is_temporary_schema(schema, target.schema_is_quoted())),
        name: folded_value(target.name(), target.name_is_quoted()),
    }
}

/// The folded table and trigger name identifying `trigger`, since PostgreSQL
/// scopes a trigger name to its table.
pub(crate) fn trigger_key(trigger: &impl TriggerLike) -> (TableKey, String) {
    (trigger_table_key(trigger), folded_trigger_name(trigger))
}

/// Whether `trigger` is a row trigger firing before or after the write, which
/// gives it a place in its slots.
pub(crate) fn is_slotted(trigger: &impl TriggerLike) -> bool {
    trigger.deferral().is_none()
        && Timing::of(trigger.timing()).is_some()
        && super::transition_rows::runs_per_row(trigger)
}

fn slots_of<T: TriggerLike>(trigger: &T) -> impl Iterator<Item = SlotKey> + '_ {
    let timing = Timing::of(trigger.timing());
    let table = trigger_table_key(trigger);
    trigger.events().iter().filter_map(Event::of).filter_map(move |event| {
        timing.map(|timing| SlotKey { table: table.clone(), timing, event })
    })
}

/// The SQLite name of the part of `trigger` firing on `event`, which is the
/// trigger's own name when it fires on one event.
pub(crate) fn part_name(trigger: &impl TriggerLike, event: &TriggerEvent) -> ObjectName {
    let name = trigger_name(trigger);
    match (trigger.events(), Event::of(event)) {
        ([_], _) | (_, None) => name,
        (_, Some(event)) => append_suffix(&name, &format!("_pg2sqlite_{}", event.word())),
    }
}

/// The SQLite name of the trigger running a slot's members in name order.
fn merged_name(slot: &SlotKey) -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(quoted_ident(&format!(
        "{}_pg2sqlite_{}_{}",
        slot.table.name,
        slot.timing.word(),
        slot.event.word()
    )))])
}

/// The row triggers in force, by folded table and trigger name, so a table's
/// triggers iterate in PostgreSQL's firing order.
#[derive(Default)]
struct Roster {
    triggers: BTreeMap<(TableKey, String), CreateTrigger>,
}

impl Roster {
    /// Adds to `shared` every member of a slot `trigger` shares with another.
    fn mark_shared(&self, trigger: &CreateTrigger, shared: &mut BTreeSet<(TableKey, String)>) {
        for slot in slots_of(trigger) {
            let members = self.members(&slot);
            if members.len() >= 2 {
                shared.extend(members.into_iter().map(trigger_key));
            }
        }
    }

    fn members(&self, slot: &SlotKey) -> Vec<&CreateTrigger> {
        self.triggers
            .range((slot.table.clone(), String::new())..)
            .take_while(|((table, _), _)| *table == slot.table)
            .map(|(_, trigger)| trigger)
            .filter(|trigger| slots_of(trigger).any(|candidate| candidate == *slot))
            .collect()
    }

    /// The key of the trigger `drop` removes, when it is in force.
    fn dropped_key(&self, drop: &DropTrigger) -> Option<(TableKey, String)> {
        let name = folded(&drop.trigger_name);
        match &drop.table_name {
            Some(table) => {
                Some((table_key(table), name)).filter(|key| self.triggers.contains_key(key))
            }
            None => self.triggers.keys().find(|(_, candidate)| *candidate == name).cloned(),
        }
    }
}

/// The triggers that share a slot with another row trigger at some statement
/// of the batch, by folded table and trigger name. A trigger `kept` refuses
/// never reaches SQLite and joins no slot, and one `maintains` accepts assigns
/// `NEW`, so that it frames its table's `AFTER UPDATE` triggers.
pub(crate) fn shared_slot_triggers(
    statements: &[Statement],
    kept: impl Fn(&CreateTrigger) -> bool,
    maintains: impl Fn(&CreateTrigger) -> bool,
) -> BTreeSet<(TableKey, String)> {
    let mut roster = Roster::default();
    let mut constraints = Roster::default();
    let mut maintainers = BTreeSet::new();
    let mut shared = BTreeSet::new();
    for statement in statements {
        match statement {
            Statement::CreateTrigger(trigger) => {
                let key = trigger_key(trigger);
                roster.triggers.remove(&key);
                constraints.triggers.remove(&key);
                maintainers.remove(&key);
                if !kept(trigger) {
                    continue;
                }
                if is_slotted(trigger) {
                    roster.triggers.insert(key.clone(), trigger.clone());
                    roster.mark_shared(trigger, &mut shared);
                } else if is_constraint_row(trigger) {
                    constraints.triggers.insert(key.clone(), trigger.clone());
                }
                if maintains(trigger) {
                    maintainers.insert(key.clone());
                }
                mark_framed(&roster, &constraints, &maintainers, &key.0, &mut shared);
            }
            Statement::DropTrigger(drop) => {
                for roster in [&mut roster, &mut constraints] {
                    if let Some(key) = roster.dropped_key(drop) {
                        roster.triggers.remove(&key);
                        maintainers.remove(&key);
                    }
                }
            }
            _ => {}
        }
    }
    shared
}

/// Adds to `shared` every trigger of `table`'s framed `AFTER INSERT` and
/// `AFTER UPDATE` slots.
fn mark_framed(
    slotted: &Roster,
    constraints: &Roster,
    maintainers: &BTreeSet<(TableKey, String)>,
    table: &TableKey,
    shared: &mut BTreeSet<(TableKey, String)>,
) {
    for event in [Event::Insert, Event::Update] {
        let after = SlotKey { table: table.clone(), timing: Timing::After, event };
        let before = SlotKey { timing: Timing::Before, ..after.clone() };
        let maintaining: Vec<&CreateTrigger> = slotted
            .members(&before)
            .into_iter()
            .filter(|trigger| maintainers.contains(&trigger_key(trigger)))
            .collect();
        let mut members = slotted.members(&after);
        members.extend(constraints.members(&after));
        if !maintaining.is_empty() && !members.is_empty() {
            shared.extend(maintaining.into_iter().chain(members).map(trigger_key));
        }
    }
}

/// Why running a row trigger assigning `NEW` as an `AFTER` trigger that
/// updates the row, after every other trigger on its slot, gives another
/// outcome than PostgreSQL's name order.
#[derive(Debug, thiserror::Error)]
enum OrderDependence {
    /// The slot fires after the write, where the replica cannot place the
    /// trigger's update among the others.
    #[error("`{maintenance}` assigns to NEW in a trigger firing after the write")]
    AfterWrite { maintenance: String },
    /// A trigger PostgreSQL runs later reads what the earlier one assigns.
    #[error("`{later}` reads NEW.{column}, which `{earlier}` assigns before it")]
    ReadsAssigned { earlier: String, later: String, column: String },
    /// Both triggers assign the same field, which keeps the later one's value.
    #[error("`{earlier}` and `{later}` both assign NEW.{column}")]
    BothAssign { earlier: String, later: String, column: String },
    /// A trigger PostgreSQL runs later writes a table, which the trigger
    /// assigning `NEW` would read.
    #[error("`{writer}` may write a table, and `{maintenance}`, which runs before it, reads one")]
    WritesRead { maintenance: String, writer: String },
    /// The trigger assigning `NEW` names a field or column PostgreSQL does
    /// not find, which it raises for before the later trigger can skip the
    /// row.
    #[error(
        "`{maintenance}` names a field of NEW or OLD or a column PostgreSQL does not find, \
         which PostgreSQL raises for before `{later}` runs"
    )]
    Undeclared { maintenance: String, later: String },
}

/// A row trigger in force on a slot, read as far as the order of the slot
/// needs it.
struct Member<'t> {
    trigger: &'t CreateTrigger,
    /// The trigger's name, folded, by which PostgreSQL orders the slot.
    name: String,
    /// The fields of `NEW` it assigns, folded, when it assigns any.
    assigned: Option<Vec<String>>,
    /// Whether it names a field of `NEW` or `OLD` or a column PostgreSQL does
    /// not find.
    undeclared: bool,
}

impl<'t> Member<'t> {
    /// A member assigning no field of `NEW`.
    fn plain(trigger: &'t CreateTrigger) -> Self {
        Self { trigger, name: folded_trigger_name(trigger), assigned: None, undeclared: false }
    }

    /// A member assigning the fields of `NEW` its function assigns.
    fn assigning<DB: sql_traits::traits::DatabaseLike>(
        trigger: &'t CreateTrigger,
        schema: &DB,
    ) -> Result<Self, Error> {
        let table = resolve_translation_table(schema, &trigger.table_name)?;
        let registered = CreateTrigger {
            table_name: table.map_or_else(|| trigger.table_name.clone(), stored_table_name),
            ..trigger.clone()
        };
        let function = crate::impls::derived_writes::written_trigger_function(&registered, schema)?;
        let facts = crate::impls::written_trigger::written_facts(&registered, function, schema);
        let assigned = facts
            .maintenance_assignments(schema)?
            .map(|(column, _)| column.stored_column_name().into_owned())
            .collect();
        let names_unresolved = trigger
            .exec_body
            .as_ref()
            .map(|exec_body| {
                super::plpgsql::names_unresolved(
                    &exec_body.func_desc.name,
                    &trigger.table_name,
                    schema,
                )
            })
            .transpose()?;
        let undeclared = facts.maintenance_undeclared_fields(schema)?.next().is_some()
            || names_unresolved == Some(true);
        Ok(Self { assigned: Some(assigned), undeclared, ..Self::plain(trigger) })
    }

    fn shown(&self) -> String {
        self.trigger.name().to_owned()
    }
}

/// What keeps the replica from running `earlier`, which PostgreSQL runs
/// first, after `later`, when `earlier` assigns `NEW`.
fn pair_dependence<DB: sql_traits::traits::DatabaseLike>(
    earlier: &Member<'_>,
    later: &Member<'_>,
    schema: &DB,
    context: &TranslationContext<'_, DB>,
) -> Result<Option<OrderDependence>, Error> {
    use crate::impls::derived_writes::{Footprint, written_trigger_function};

    if let Some(maintenance) = [earlier, later].into_iter().find(|member| {
        member.assigned.is_some() && member.trigger.period != Some(TriggerPeriod::Before)
    }) {
        return Ok(Some(OrderDependence::AfterWrite { maintenance: maintenance.shown() }));
    }
    let Some(assigned) = &earlier.assigned else { return Ok(None) };
    let footprint = |member: &Member<'_>| {
        let function = written_trigger_function(member.trigger, schema)?;
        Footprint::of(member.trigger, function, schema, context)
    };
    let first = footprint(earlier)?;
    let second = footprint(later)?;
    if let Some(column) = assigned.iter().find(|column| second.reads_new(column)) {
        return Ok(Some(OrderDependence::ReadsAssigned {
            earlier: earlier.shown(),
            later: later.shown(),
            column: column.clone(),
        }));
    }
    if let Some(column) = later.assigned.iter().flatten().find(|column| assigned.contains(column)) {
        return Ok(Some(OrderDependence::BothAssign {
            earlier: earlier.shown(),
            later: later.shown(),
            column: column.clone(),
        }));
    }
    // Translation refuses a write in a trigger assigning NEW, whose helpers
    // must be non-volatile to be written in place of their calls.
    if later.assigned.is_some() {
        return Ok(None);
    }
    if second.writes() && first.reads() {
        return Ok(Some(OrderDependence::WritesRead {
            maintenance: earlier.shown(),
            writer: later.shown(),
        }));
    }
    Ok(earlier.undeclared.then(|| {
        OrderDependence::Undeclared { maintenance: earlier.shown(), later: later.shown() }
    }))
}

/// The SQLite triggers the plain row triggers of a batch are emitted as, kept
/// in step with the batch so each statement emits the slots it changes.
///
/// A plain row trigger is one [`super::create_trigger::is_plain_row_trigger`]
/// accepts. The rest keep the form their own translation gives them, and
/// those assigning `NEW` are followed beside the slots they share, so that
/// their order with the slots' members is checked.
///
/// The triggers keeping the referenced side of a foreign key
/// ([`super::hidden_referenced_rows`]) join their referenced table's `AFTER`
/// slots under the name PostgreSQL's trigger for the key sorts under.
#[derive(Default)]
pub(crate) struct TriggerSlots {
    roster: Roster,
    /// The row triggers assigning `NEW` in force.
    assigning: Roster,
    /// The constraint row triggers in force, which join a framed slot.
    constraints: Roster,
    /// The key triggers in force, by folded name.
    keys: BTreeMap<String, KeyPart>,
    /// The last declaration contributing to each shared slot in this run.
    pending: BTreeMap<SlotKey, usize>,
    /// The SQLite name each occupied slot is emitted under.
    names: BTreeMap<SlotKey, ObjectName>,
    /// The `BEFORE UPDATE OF` twins of each framed slot.
    frames: BTreeMap<SlotKey, Vec<ObjectName>>,
    /// The trigger running a slot's key parts on the rows the server
    /// delivers, where the slot's own trigger skips them.
    delivered: BTreeMap<SlotKey, ObjectName>,
}

/// A key trigger as the translation emitted it, with its slot and the name
/// it sorts under there.
struct KeyPart {
    slot: SlotKey,
    sort: String,
    part: CreateTrigger,
}

/// Whether the key trigger `part` skips the rows the server delivers.
fn skips_deliveries(part: &CreateTrigger, delivery: &Expr) -> bool {
    without_delivery_guard(part.condition.clone(), delivery) != part.condition
}

/// The part of `part`'s `WHEN` past the leading `delivery` guard, which a
/// trigger running `part` inside it tests in `part`'s statements.
fn condition_past(part: &CreateTrigger, delivery: Option<&Expr>) -> Option<Expr> {
    match delivery {
        Some(delivery) => without_delivery_guard(part.condition.clone(), delivery),
        None => part.condition.clone(),
    }
}

/// `part` run inside another trigger firing under `when`, its statements
/// testing `rest`.
fn inlined(
    mut part: CreateTrigger,
    rest: Option<Expr>,
    when: Option<Expr>,
) -> Result<CreateTrigger, Error> {
    part.condition = when;
    if let (Some(rest), Some(ConditionalStatements::BeginEnd(body))) = (rest, &mut part.statements)
    {
        let mut statements = Vec::with_capacity(body.statements.len());
        for statement in core::mem::take(&mut body.statements) {
            statements.extend(guarded(statement, &rest)?);
        }
        body.statements = statements;
    }
    Ok(part)
}

/// A member's part of a merged trigger, with what of its `WHEN` its
/// statements test, as the member sorts in the trigger's firing order.
struct MergedPart<'t> {
    sort: String,
    member: &'t CreateTrigger,
    part: CreateTrigger,
    rest: Option<Expr>,
}

/// Takes the conjuncts every one of `parts`, in firing order, tests out of
/// their `rest` and answers them, for the merged trigger to test once in its
/// `WHEN`.
///
/// A conjunct reading a table moves only when every part before the last
/// only raises, since a write of an earlier part may change it for a later
/// one.
fn shared_conjuncts(parts: &mut [MergedPart<'_>]) -> Option<Expr> {
    let quiet = parts
        .split_last()
        .is_some_and(|(_, earlier)| earlier.iter().all(|earlier| only_raises(&earlier.part)));
    let (first, others) = parts.split_first_mut()?;
    let lists: Vec<Vec<&Expr>> =
        others.iter().map(|part| part.rest.iter().flat_map(conjuncts).collect()).collect();
    let moves = |conjunct: &Expr| {
        lists.iter().all(|list| list.contains(&conjunct))
            && (quiet || walk_relations(conjunct, |_| ControlFlow::Break(())).is_continue())
    };
    if !first.rest.iter().flat_map(conjuncts).any(moves) {
        return None;
    }
    let (shared, kept): (Vec<Expr>, Vec<Expr>) = first
        .rest
        .take()
        .into_iter()
        .flat_map(into_conjuncts)
        .partition(|conjunct| moves(conjunct));
    first.rest = all_of(kept);
    for part in others {
        part.rest = all_of(
            part.rest
                .take()
                .into_iter()
                .flat_map(into_conjuncts)
                .filter(|conjunct| !shared.contains(conjunct))
                .collect(),
        );
    }
    all_of(shared)
}

/// The operands of the `AND`s `condition` chains.
fn conjuncts(condition: &Expr) -> Vec<&Expr> {
    match condition {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            let mut operands = conjuncts(left);
            operands.extend(conjuncts(right));
            operands
        }
        conjunct => vec![conjunct],
    }
}

/// [`conjuncts`], taking `condition` apart.
fn into_conjuncts(condition: Expr) -> Vec<Expr> {
    match condition {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            let mut operands = into_conjuncts(*left);
            operands.extend(into_conjuncts(*right));
            operands
        }
        conjunct => vec![conjunct],
    }
}

/// `conjuncts` joined by `AND`, none for no conjunct.
fn all_of(conjuncts: Vec<Expr>) -> Option<Expr> {
    conjuncts.into_iter().reduce(|left, right| {
        Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
    })
}

/// Whether every statement of `part` is a `SELECT RAISE(...)`, which writes
/// nothing.
fn only_raises(part: &CreateTrigger) -> bool {
    part.statements.iter().flat_map(ConditionalStatements::statements).all(|statement| {
        let Statement::Query(query) = statement else { return false };
        let SetExpr::Select(select) = query.body.as_ref() else { return false };
        select.from.is_empty()
            && select.projection.iter().all(|item| {
                matches!(
                    item,
                    SelectItem::UnnamedExpr(Expr::Function(function))
                        if last_ident(&function.name)
                            .is_some_and(|name| name.value.eq_ignore_ascii_case("RAISE"))
                )
            })
    })
}

/// Drops the `UPDATE OF` columns of `part`, a key trigger, whose `WHEN`
/// already tests the key it keeps.
fn without_update_columns(part: &mut CreateTrigger) {
    for event in &mut part.events {
        if let TriggerEvent::Update(columns) = event {
            columns.clear();
        }
    }
}

/// `trigger` as a `CREATE TRIGGER` built from what [`TriggerLike`] answers,
/// leaving out the function's arguments, the referenced table of a
/// constraint trigger and `ENFORCED`, which it does not answer.
fn stored_declaration<T: TriggerLike>(trigger: &T, schema: &T::DB) -> CreateTrigger {
    use sqlparser::ast::{
        ConstraintCharacteristics, DeferrableInitial, FunctionDesc, TriggerExecBody,
        TriggerExecBodyType, TriggerReferencing, TriggerReferencingType,
    };
    let deferral = trigger.deferral();
    let function = trigger
        .function(schema)
        .map(|function| target_object_name(&function.target_name()))
        .or_else(|| {
            trigger
                .function_name_ident()
                .map(|(name, quoted)| ObjectName::from(vec![written_ident(name, quoted)]))
        });
    CreateTrigger {
        or_alter: false,
        temporary: false,
        or_replace: false,
        is_constraint: deferral.is_some(),
        name: trigger_name(trigger),
        period: trigger.timing(),
        period_before_table: true,
        events: trigger.events().to_vec(),
        table_name: trigger_relation_name(trigger),
        referenced_table_name: None,
        referencing: trigger
            .transition_tables()
            .map(|table| {
                TriggerReferencing {
                    refer_type: match table.rows() {
                        TriggerRow::Old => TriggerReferencingType::OldTable,
                        TriggerRow::New => TriggerReferencingType::NewTable,
                    },
                    is_as: true,
                    transition_relation_name: ObjectName::from(vec![written_ident(
                        table.name(),
                        table.name_is_quoted(),
                    )]),
                }
            })
            .collect(),
        trigger_object: trigger.orientation(),
        condition: trigger.condition().cloned(),
        exec_body: function.map(|name| {
            TriggerExecBody {
                exec_type: TriggerExecBodyType::Function,
                func_desc: FunctionDesc { name, args: Some(Vec::new()) },
            }
        }),
        statements_as: false,
        statements: (!trigger.statements().is_empty()).then(|| {
            ConditionalStatements::BeginEnd(BeginEndStatements {
                statements: trigger.statements().to_vec(),
                begin_token: crate::impls::ast_builder::keyword_token(
                    "BEGIN",
                    sqlparser::keywords::Keyword::BEGIN,
                ),
                end_token: crate::impls::ast_builder::keyword_token(
                    "END",
                    sqlparser::keywords::Keyword::END,
                ),
            })
        }),
        characteristics: deferral.map(|deferral| {
            ConstraintCharacteristics {
                deferrable: Some(deferral != ConstraintDeferral::NotDeferrable),
                initially: match deferral {
                    ConstraintDeferral::NotDeferrable => None,
                    ConstraintDeferral::InitiallyImmediate => Some(DeferrableInitial::Immediate),
                    ConstraintDeferral::InitiallyDeferred => Some(DeferrableInitial::Deferred),
                },
                enforced: None,
            }
        }),
    }
}

impl TriggerSlots {
    /// The slots of the plain row triggers `initial` holds, named as their
    /// translation emitted them.
    ///
    /// Each stored trigger is rebuilt as a `CREATE TRIGGER` from what
    /// [`TriggerLike`] answers, so a slot rebuilt later translates it without
    /// its function's arguments, the referenced table of a constraint trigger
    /// or `ENFORCED`.
    ///
    /// # Errors
    ///
    /// Returns an error when a trigger's table does not resolve.
    pub(crate) fn seeded<DB: sql_traits::traits::DatabaseLike>(
        initial: Option<&DB>,
    ) -> Result<Self, Error> {
        let mut slots = Self::default();
        let Some(schema) = initial else { return Ok(slots) };
        for trigger in schema.triggers() {
            if super::create_trigger::is_stored_plain_row_trigger(trigger, schema)? {
                slots
                    .roster
                    .triggers
                    .insert(trigger_key(trigger), stored_declaration(trigger, schema));
            } else if is_slotted(trigger) {
                slots
                    .assigning
                    .triggers
                    .insert(trigger_key(trigger), stored_declaration(trigger, schema));
            } else if is_constraint_row(trigger) {
                slots
                    .constraints
                    .triggers
                    .insert(trigger_key(trigger), stored_declaration(trigger, schema));
            }
        }
        let occupied: BTreeSet<SlotKey> = slots
            .roster
            .triggers
            .values()
            .flat_map(slots_of)
            .chain(slots.constraints.triggers.values().flat_map(frame_slots))
            .collect();
        for slot in occupied {
            slots.name_slot(slot, schema)?;
        }
        Ok(slots)
    }

    /// Records the SQLite names a stored trigger's `slot` is emitted under,
    /// with the twins of a framed one.
    fn name_slot<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        slot: SlotKey,
        schema: &DB,
    ) -> Result<(), Error> {
        let framed = self.is_framed(&slot);
        let members = if framed { self.frame_members(&slot) } else { self.roster.members(&slot) };
        let name = match members.as_slice() {
            [] => return Ok(()),
            [member] if !framed => {
                let event =
                    member.events().iter().find(|event| Event::of(event) == Some(slot.event));
                let name =
                    event.map_or_else(|| trigger_name(*member), |event| part_name(*member, event));
                owned_name(&name, &trigger_relation_name(*member), schema)?
            }
            [first, ..] => owned_name(&merged_name(&slot), &trigger_relation_name(*first), schema)?,
        };
        if framed {
            let mut twins = Vec::new();
            for member in members.into_iter().filter(|member| !update_columns(*member).is_empty()) {
                twins.push(owned_name(&twin_name(member), &trigger_relation_name(member), schema)?);
            }
            self.frames.insert(slot.clone(), twins);
        }
        self.names.insert(slot, name);
        Ok(())
    }

    /// The key triggers of `slot`, in the order PostgreSQL runs their keys.
    fn key_parts(&self, slot: &SlotKey) -> Vec<&KeyPart> {
        let mut keys: Vec<&KeyPart> = self.keys.values().filter(|key| key.slot == *slot).collect();
        keys.sort_by(|first, second| first.sort.cmp(&second.sort));
        keys
    }

    /// How many plain and key triggers `slot` runs.
    fn member_count(&self, slot: &SlotKey) -> usize {
        self.roster.members(slot).len() + self.key_parts(slot).len()
    }

    /// The trigger running the key triggers of `slot` that fire on the rows
    /// the server delivers, which `delivery` keeps the slot's merged trigger
    /// from.
    fn delivered_twin<DB: sql_traits::traits::DatabaseLike>(
        &self,
        slot: &SlotKey,
        delivery: &Expr,
        schema: &DB,
    ) -> Result<Option<CreateTrigger>, Error> {
        let merged = self.is_framed(slot)
            || (self.member_count(slot) >= 2 && self.merged_when(slot, Some(delivery)).is_some());
        if !merged {
            return Ok(None);
        }
        let delivered = Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr: Box::new(Expr::Nested(Box::new(delivery.clone()))),
        };
        let mut parts = Vec::new();
        for key in self.key_parts(slot) {
            if !skips_deliveries(&key.part, delivery) {
                let mut inlined = inlined(
                    key.part.clone(),
                    condition_past(&key.part, Some(delivery)),
                    Some(delivered.clone()),
                )?;
                without_update_columns(&mut inlined);
                parts.push((&key.part, inlined));
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let mut twin = merge(slot, Vec::new(), parts, schema)?;
        twin.name = append_suffix(&twin.name, "_delivered");
        Ok(Some(twin))
    }

    /// Whether `trigger` is one of the plain row triggers these slots hold.
    pub(crate) fn holds(&self, trigger: &impl TriggerLike) -> bool {
        self.roster.triggers.contains_key(&trigger_key(trigger))
    }

    /// The SQLite names the slots of `trigger` are emitted under, with the
    /// twins of a framed one.
    pub(crate) fn names_of<'a, T: TriggerLike>(
        &'a self,
        trigger: &'a T,
    ) -> impl Iterator<Item = &'a ObjectName> + 'a {
        slots_of(trigger).flat_map(|slot| {
            self.names.get(&slot).into_iter().chain(self.frames.get(&slot).into_iter().flatten())
        })
    }

    /// The framed slots whose trigger runs `trigger`.
    fn frames_of<'a, T: TriggerLike>(
        &'a self,
        trigger: &'a T,
    ) -> impl Iterator<Item = SlotKey> + 'a {
        let key = trigger_key(trigger);
        frame_slots(trigger).filter(move |slot| {
            self.is_framed(slot)
                && self.frame_members(slot).into_iter().any(|member| trigger_key(member) == key)
        })
    }

    /// The SQLite names of the framed triggers `trigger` runs from and of
    /// their twins.
    pub(crate) fn frame_names_of<'a, T: TriggerLike>(
        &'a self,
        trigger: &'a T,
    ) -> impl Iterator<Item = &'a ObjectName> + 'a {
        self.frames_of(trigger).flat_map(|slot| {
            self.names.get(&slot).into_iter().chain(self.frames.get(&slot).into_iter().flatten())
        })
    }

    /// The `BEFORE` triggers assigning `NEW` whose writes `slot` runs first,
    /// when it is a table's `AFTER INSERT` or `AFTER UPDATE` slot.
    fn maintainers(&self, slot: &SlotKey) -> Vec<&CreateTrigger> {
        if !is_frame_slot(slot) {
            return Vec::new();
        }
        self.assigning.members(&SlotKey { timing: Timing::Before, ..slot.clone() })
    }

    /// The `AFTER` triggers of `slot`, plain and constraint, in name order.
    fn after_members(&self, slot: &SlotKey) -> Vec<&CreateTrigger> {
        let mut members = self.roster.members(slot);
        members.extend(self.constraints.members(slot));
        members.sort_by_key(trigger_key);
        members
    }

    /// Every trigger a framed `slot` runs.
    fn frame_members(&self, slot: &SlotKey) -> Vec<&CreateTrigger> {
        let mut members = self.maintainers(slot);
        members.extend(self.after_members(slot));
        members
    }

    /// Whether `slot` runs from one trigger after the writes of its
    /// maintainers, or because its members name different `UPDATE OF`
    /// columns, a key trigger naming none once it shares the slot.
    fn is_framed(&self, slot: &SlotKey) -> bool {
        if !is_frame_slot(slot) {
            return false;
        }
        let mut columns: Vec<Vec<String>> =
            self.roster.members(slot).into_iter().map(update_columns).collect();
        if !self.key_parts(slot).is_empty() {
            columns.push(Vec::new());
        }
        let differ = columns.windows(2).any(|pair| pair[0] != pair[1]);
        differ || (!self.maintainers(slot).is_empty() && !self.after_members(slot).is_empty())
    }

    /// Brings the slots `source` changes up to date, rewriting `emitted`,
    /// its translation, when a slot's form depends on more than `source`.
    /// Answers whether it did.
    ///
    /// # Errors
    ///
    /// Returns an error when a member does not translate, or when a slot's
    /// members cannot share one SQLite trigger.
    pub(crate) fn apply<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        source: &Statement,
        index: usize,
        emitted: &mut Vec<Statement>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<bool, Error> {
        let keyed = self.follow_keys(emitted, schema, context)?;
        let rebuilt = self.apply_triggers(source, emitted, schema, context)?;
        if keyed.is_empty() {
            return Ok(rebuilt);
        }
        if matches!(source, Statement::CreateTable(table) if table.query.is_none()) {
            self.pending.extend(keyed.into_iter().map(|slot| (slot, index)));
        } else {
            emitted.extend(self.rebuild_keys(keyed, schema, context)?);
        }
        Ok(true)
    }

    /// Groups pending slots by the declaration that installs them.
    pub(crate) fn take_pending(&mut self) -> BTreeMap<usize, BTreeSet<SlotKey>> {
        let mut declarations = BTreeMap::<usize, BTreeSet<SlotKey>>::new();
        for (slot, index) in core::mem::take(&mut self.pending) {
            declarations.entry(index).or_default().insert(slot);
        }
        declarations
    }

    /// Rebuilds the slots changed by foreign keys.
    pub(crate) fn rebuild_keys<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        slots: BTreeSet<SlotKey>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Statement>, Error> {
        self.rebuild(slots, None, &mut Vec::new(), schema, context)
    }

    /// Follows the key triggers `emitted`, statements no one PostgreSQL
    /// statement emitted, creates and drops, merging those sharing a slot.
    ///
    /// # Errors
    ///
    /// Returns an error when a slot's member does not translate.
    pub(crate) fn follow_emitted<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        emitted: &mut Vec<Statement>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<(), Error> {
        let keyed = self.follow_keys(emitted, schema, context)?;
        if !keyed.is_empty() {
            emitted.extend(self.rebuild_keys(keyed, schema, context)?);
        }
        Ok(())
    }

    /// Whether `slot` runs from a trigger merging several members.
    fn is_merged(&self, slot: &SlotKey) -> bool {
        self.member_count(slot) >= 2
            || self.frames.contains_key(slot)
            || self.delivered.contains_key(slot)
            || self.is_framed(slot)
    }

    fn needs_rebuild(&self, slot: &SlotKey) -> bool {
        self.pending.contains_key(slot) || self.is_merged(slot)
    }

    /// Follows the key triggers `emitted` creates and drops, taking out of
    /// `emitted` those of a slot they share with another member, and answers
    /// the slots to rebuild.
    fn follow_keys<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        emitted: &mut Vec<Statement>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<BTreeSet<SlotKey>, Error> {
        let mut merged_before = BTreeMap::new();
        let mut followed = Vec::new();
        for (index, statement) in emitted.iter().enumerate() {
            let slot = match statement {
                Statement::CreateTrigger(part)
                    if part.period == Some(TriggerPeriod::After) && is_key_trigger(&part.name) =>
                {
                    let Some((parent, update, sort)) = key_member(&part.name, schema, context)?
                    else {
                        continue;
                    };
                    let event = if update { Event::Update } else { Event::Delete };
                    let slot = SlotKey { table: table_key(&parent), timing: Timing::After, event };
                    merged_before.entry(slot.clone()).or_insert_with(|| self.needs_rebuild(&slot));
                    self.keys.insert(
                        folded(&part.name),
                        KeyPart { slot: slot.clone(), sort, part: part.clone() },
                    );
                    slot
                }
                Statement::DropTrigger(drop) if is_key_trigger(&drop.trigger_name) => {
                    let name = folded(&drop.trigger_name);
                    let Some(slot) = self.keys.get(&name).map(|key| key.slot.clone()) else {
                        continue;
                    };
                    merged_before.entry(slot.clone()).or_insert_with(|| self.needs_rebuild(&slot));
                    self.keys.remove(&name);
                    slot
                }
                _ => continue,
            };
            followed.push((index, slot));
        }
        let rebuilt: BTreeSet<SlotKey> = merged_before
            .into_iter()
            .filter(|(slot, before)| *before || self.is_merged(slot))
            .map(|(slot, _)| slot)
            .collect();
        for (_, slot) in &followed {
            if rebuilt.contains(slot) || !self.roster.members(slot).is_empty() {
                continue;
            }
            match self.key_parts(slot).first().map(|key| key.part.name.clone()) {
                Some(name) => self.names.insert(slot.clone(), name),
                None => self.names.remove(slot),
            };
        }
        let taken: BTreeSet<usize> = followed
            .into_iter()
            .filter(|(_, slot)| rebuilt.contains(slot))
            .map(|(index, _)| index)
            .collect();
        if !taken.is_empty() {
            let mut index = 0;
            emitted.retain(|_| {
                index += 1;
                !taken.contains(&(index - 1))
            });
        }
        Ok(rebuilt)
    }

    fn apply_triggers<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        source: &Statement,
        emitted: &mut Vec<Statement>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<bool, Error> {
        match source {
            Statement::CreateTrigger(trigger) => self.create(trigger, emitted, schema, context),
            Statement::DropTrigger(drop) => {
                // A framed member's own part on the frame's event went when its
                // table was framed, so only the framed trigger still runs it.
                let mut gone = Vec::new();
                for roster in [&self.assigning, &self.constraints] {
                    let Some(previous) =
                        roster.dropped_key(drop).and_then(|key| roster.triggers.get(&key))
                    else {
                        continue;
                    };
                    for slot in self.frames_of(previous) {
                        if let Some(part) = after_part(
                            previous,
                            slot.event,
                            None,
                            &mut Vec::new(),
                            schema,
                            context,
                        )? {
                            gone.push(folded(&part.name));
                        }
                    }
                }
                emitted.retain(|statement| {
                    !matches!(statement, Statement::DropTrigger(dropped)
                        if gone.contains(&folded(&dropped.trigger_name)))
                });
                let mut affected = BTreeSet::new();
                for roster in [&mut self.assigning, &mut self.constraints] {
                    if let Some(key) = roster.dropped_key(drop)
                        && let Some(previous) = roster.triggers.remove(&key)
                    {
                        affected.extend(frame_slots(&previous));
                    }
                }
                affected.retain(|slot| self.frames.contains_key(slot));
                let dropped_plain =
                    self.roster.dropped_key(drop).and_then(|key| self.roster.triggers.remove(&key));
                let Some(previous) = dropped_plain else {
                    if affected.is_empty() {
                        return Ok(false);
                    }
                    emitted.extend(self.rebuild(
                        affected,
                        None,
                        &mut Vec::new(),
                        schema,
                        context,
                    )?);
                    return Ok(true);
                };
                affected.extend(slots_of(&previous));
                *emitted = self.rebuild(affected, None, &mut Vec::new(), schema, context)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn create<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        trigger: &CreateTrigger,
        emitted: &mut Vec<Statement>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<bool, Error> {
        let key = trigger_key(trigger);
        let creates =
            emitted.iter().any(|statement| matches!(statement, Statement::CreateTrigger(_)));
        let plain = creates
            && super::create_trigger::is_plain_row_trigger(
                trigger,
                super::create_trigger::body_schema(schema, context),
            )?;
        let assigns = creates && !plain && is_slotted(trigger);
        let constraint = creates && is_constraint_row(trigger);
        let mut affected: BTreeSet<SlotKey> = [&mut self.assigning, &mut self.constraints]
            .into_iter()
            .filter_map(|roster| roster.triggers.remove(&key))
            .flat_map(|previous| frame_slots(&previous).collect::<Vec<_>>())
            .collect();
        if plain || assigns {
            self.check_order(
                trigger,
                assigns,
                super::create_trigger::body_schema(schema, context),
                context,
            )?;
        }
        if assigns {
            self.assigning.triggers.insert(key.clone(), trigger.clone());
        }
        if constraint {
            self.constraints.triggers.insert(key.clone(), trigger.clone());
        }
        if assigns || constraint {
            affected.extend(frame_slots(trigger));
        }
        affected.retain(|slot| self.is_framed(slot) || self.frames.contains_key(slot));
        let previous = self.roster.triggers.remove(&key);
        affected.extend(previous.iter().flat_map(slots_of));
        if plain {
            affected.extend(slots_of(trigger));
            self.roster.triggers.insert(key.clone(), trigger.clone());
        }
        let reshaped = affected.iter().any(|slot| self.is_merged(slot));
        if previous.is_none() && !reshaped {
            for statement in emitted.iter_mut() {
                if let Statement::CreateTrigger(part) = statement {
                    capture_keys(part, schema, context)?;
                }
            }
            if plain {
                for slot in affected {
                    if let Some(part) = own_part(emitted, slot.event) {
                        let name = owned_name(&part.name, &trigger.table_name, schema)?;
                        self.names.insert(slot, name);
                    }
                }
            }
            return Ok(false);
        }
        let mut own_parts = Vec::new();
        let mut other = Vec::new();
        for statement in core::mem::take(emitted) {
            match statement {
                Statement::CreateTrigger(part) => own_parts.push(part),
                statement => other.push(statement),
            }
        }
        // The rebuilt slots may name a deferred check's queue `other` creates.
        other.extend(self.rebuild(affected, Some(&key), &mut own_parts, schema, context)?);
        if !plain {
            other.extend(own_parts.into_iter().map(Statement::CreateTrigger));
        }
        *emitted = other;
        Ok(true)
    }

    /// Refuses `trigger`, which assigns `NEW` when `assigns` holds, when the
    /// replica cannot keep PostgreSQL's order between it and a trigger in
    /// force sharing a slot with it, one of the two assigning `NEW`.
    ///
    /// The replica runs the members of a slot that assign no field of `NEW`
    /// before the write, in name order, and each one assigning `NEW` after
    /// the write, computing what it assigns from the row the write gives.
    /// That is PostgreSQL's outcome when every trigger PostgreSQL runs after
    /// one assigning `NEW` neither reads a field it assigns nor assigns one
    /// too, when the trigger assigning `NEW` writes no table and reads none
    /// the later one may write, and when it raises for no undeclared field
    /// before the later one could skip the row.
    ///
    /// A pair is checked when the batch creates the second of the two,
    /// against the functions in force then, and again whenever either is
    /// retranslated.
    ///
    /// # Errors
    ///
    /// Refuses a pair whose order the replica cannot keep, and fails when a
    /// member's table or function does not resolve or its function cannot be
    /// read.
    fn check_order<DB: sql_traits::traits::DatabaseLike>(
        &self,
        trigger: &CreateTrigger,
        assigns: bool,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<(), Error> {
        let key = trigger_key(trigger);
        let own =
            if assigns { Member::assigning(trigger, schema)? } else { Member::plain(trigger) };
        let mut checked = BTreeSet::new();
        for slot in slots_of(trigger) {
            // Two members assigning no field of NEW keep their order.
            let plain = if assigns { self.roster.members(&slot) } else { Vec::new() };
            let assigning = self.assigning.members(&slot);
            let candidates = plain.into_iter().map(|other| (other, false));
            for (other, other_assigns) in
                candidates.chain(assigning.into_iter().map(|other| (other, true)))
            {
                let other_key = trigger_key(other);
                if other_key == key || !checked.insert(other_key) {
                    continue;
                }
                let other = if other_assigns {
                    Member::assigning(other, schema)?
                } else {
                    Member::plain(other)
                };
                let (earlier, later) =
                    if own.name < other.name { (&own, &other) } else { (&other, &own) };
                if let Some(dependence) = pair_dependence(earlier, later, schema, context)? {
                    return Err(Error::forward_refusal(format!(
                        "row trigger `{}` shares its event and timing on table `{}` with another \
                         row trigger, and {dependence}. pg2sqlite runs a trigger assigning NEW as \
                         an AFTER trigger that updates the row, after the other triggers on its \
                         event, which there gives another outcome than PostgreSQL's name order.",
                        trigger.name, trigger.table_name
                    )));
                }
            }
        }
        Ok(())
    }

    /// Drops the SQLite triggers `affected` carries and creates the ones its
    /// members now give it. `own` names the trigger whose statement this is,
    /// whose parts `own_parts` already holds.
    fn rebuild<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        affected: BTreeSet<SlotKey>,
        own: Option<&(TableKey, String)>,
        own_parts: &mut Vec<CreateTrigger>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Statement>, Error> {
        let mut statements = Vec::new();
        let mut unframed = BTreeSet::new();
        for slot in &affected {
            self.pending.remove(slot);
            statements.extend(self.names.remove(slot).map(drop_trigger));
            statements.extend(self.delivered.remove(slot).map(drop_trigger));
            if let Some(twins) = self.frames.remove(slot) {
                statements.extend(twins.into_iter().map(drop_trigger));
                unframed.insert(slot.clone());
            }
        }
        let delivery = delivery_guard(context);
        for slot in affected {
            if self.is_framed(&slot) {
                let (created, twins) = self.frame(&slot, own, own_parts, schema, context)?;
                if let Some(Statement::CreateTrigger(trigger)) = created.last() {
                    self.names.insert(slot.clone(), trigger.name.clone());
                }
                statements.extend(created);
                self.frames.insert(slot.clone(), twins);
            } else {
                if unframed.contains(&slot) {
                    // What the frame ran of the maintainers and constraint
                    // triggers stands alone again.
                    let standalone: Vec<&CreateTrigger> = self
                        .maintainers(&slot)
                        .into_iter()
                        .chain(self.constraints.members(&slot))
                        .collect();
                    for member in standalone {
                        if own != Some(&trigger_key(member))
                            && let Some(part) =
                                after_part(member, slot.event, None, own_parts, schema, context)?
                        {
                            statements.push(drop_trigger(part.name.clone()));
                            statements.push(Statement::CreateTrigger(part));
                        }
                    }
                }
                if let Some(created) = self.unframed_trigger(
                    &slot,
                    own,
                    own_parts,
                    delivery.as_ref(),
                    schema,
                    context,
                )? {
                    self.names.insert(slot.clone(), created.name.clone());
                    statements.push(Statement::CreateTrigger(created));
                }
            }
            if let Some(delivery) = &delivery
                && let Some(twin) = self.delivered_twin(&slot, delivery, schema)?
            {
                self.delivered.insert(slot, twin.name.clone());
                statements.push(Statement::CreateTrigger(twin));
            }
        }
        Ok(statements)
    }

    /// The one SQLite trigger running the plain and key triggers of `slot`,
    /// an unframed slot, in PostgreSQL's order.
    fn unframed_trigger<DB: sql_traits::traits::DatabaseLike>(
        &self,
        slot: &SlotKey,
        own: Option<&(TableKey, String)>,
        own_parts: &mut Vec<CreateTrigger>,
        delivery: Option<&Expr>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<Option<CreateTrigger>, Error> {
        let mut parts = Vec::new();
        for member in self.roster.members(slot) {
            let part = if own == Some(&trigger_key(member)) {
                take_part(own_parts, slot.event)
            } else {
                let mut translated: Vec<CreateTrigger> = member
                    .translate_with_warnings(schema, context, &mut |_| {})?
                    .into_iter()
                    .map(|(_, part)| part)
                    .collect();
                take_part(&mut translated, slot.event)
            };
            parts.extend(part.map(|part| (trigger_key(member).1, member, part)));
        }
        let keys = self.key_parts(slot);
        match (parts.len(), keys.as_slice()) {
            (0, []) => return Ok(None),
            (0, [key]) => return Ok(Some(key.part.clone())),
            (1, []) => {
                let (_, member, mut part) = parts.remove(0);
                part.name = owned_name(&part.name, &trigger_relation_name(member), schema)?;
                capture_keys(&mut part, schema, context)?;
                return Ok(Some(part));
            }
            _ => {}
        }
        let when = self.merged_when(slot, delivery);
        let mut members: Vec<MergedPart<'_>> = parts
            .into_iter()
            .map(|(sort, member, part)| {
                let rest =
                    if part.condition == when { None } else { condition_past(&part, delivery) };
                MergedPart { sort, member, part, rest }
            })
            .collect();
        for key in keys {
            let mut part = key.part.clone();
            without_update_columns(&mut part);
            let rest = condition_past(&key.part, delivery);
            members.push(MergedPart { sort: key.sort.clone(), member: &key.part, part, rest });
        }
        members.sort_by(|first, second| first.sort.cmp(&second.sort));
        // A capture records every write the trigger fires on, so the trigger
        // keeps firing where its parts do nothing.
        let captures = key_captures(&members[0].part, schema, context)?;
        let shared = if captures.is_empty() { shared_conjuncts(&mut members) } else { None };
        let when = merge_conditions(when, shared);
        let mut parts = Vec::with_capacity(members.len());
        for MergedPart { member, part, rest, .. } in members {
            parts.push((member, inlined(part, rest, when.clone())?));
        }
        merge(slot, captures, parts, schema).map(Some)
    }

    /// The `WHEN` the merged trigger of `slot`, unframed, fires under, the
    /// `delivery` guard when a member skips the rows the server delivers.
    fn merged_when(&self, slot: &SlotKey, delivery: Option<&Expr>) -> Option<Expr> {
        delivery
            .filter(|delivery| {
                !self.roster.members(slot).is_empty()
                    || self.key_parts(slot).iter().any(|key| skips_deliveries(&key.part, delivery))
            })
            .cloned()
    }

    /// The twins and the framed trigger of `slot`, after dropping what its
    /// maintainers and constraint triggers would run alone, and the twins'
    /// names.
    fn frame<DB: sql_traits::traits::DatabaseLike>(
        &self,
        slot: &SlotKey,
        own: Option<&(TableKey, String)>,
        own_parts: &mut Vec<CreateTrigger>,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
    ) -> Result<(Vec<Statement>, Vec<ObjectName>), Error> {
        let written = super::create_trigger::body_schema(schema, context);
        let mut statements = Vec::new();
        let mut assigned: Vec<String> = Vec::new();
        let mut maintainers = Vec::new();
        for member in self.maintainers(slot) {
            let Some(part) = after_part(member, slot.event, own, own_parts, schema, context)?
            else {
                continue;
            };
            statements.push(drop_trigger(part.name.clone()));
            for column in Member::assigning(member, written)?.assigned.into_iter().flatten() {
                if !assigned.contains(&column) {
                    assigned.push(column);
                }
            }
            maintainers.push(FrameMember {
                twin: owned_name(&twin_name(member), &trigger_relation_name(member), schema)?,
                part,
            });
        }
        let mut members = Vec::new();
        for member in self.after_members(slot) {
            let Some(part) = after_part(member, slot.event, own, own_parts, schema, context)?
            else {
                continue;
            };
            if !self.holds(member) {
                statements.push(drop_trigger(part.name.clone()));
            }
            members.push((
                trigger_key(member).1,
                FrameMember {
                    twin: owned_name(&twin_name(member), &trigger_relation_name(member), schema)?,
                    part,
                },
            ));
        }
        for key in self.key_parts(slot) {
            let mut part = key.part.clone();
            without_update_columns(&mut part);
            let twin = twin_name(&part);
            members.push((key.sort.clone(), FrameMember { twin, part }));
        }
        members.sort_by(|first, second| first.0.cmp(&second.0));
        let members = members.into_iter().map(|(_, member)| member).collect();
        let Some(table) =
            self.frame_members(slot).first().map(|member| trigger_relation_name(*member))
        else {
            return Ok((statements, Vec::new()));
        };
        // PostgreSQL stores a generated column from the row its BEFORE
        // triggers return.
        if !assigned.is_empty()
            && let Some(created) = resolve_translation_table(schema, &table)?
        {
            assigned.extend(super::generated_update::generated_from(&assigned, created, schema)?);
        }
        let name = owned_name(&merged_name(slot), &table, schema)?;
        let created = Frame {
            table,
            maintainers,
            assigned,
            members,
            delivery: super::create_trigger::delivery_guard(context),
        }
        .emit(
            name,
            match slot.event {
                Event::Insert => TriggerEvent::Insert,
                _ => TriggerEvent::Update(Vec::new()),
            },
            schema,
            context,
        )?;
        let twins = created
            .iter()
            .filter_map(|statement| {
                match statement {
                    Statement::CreateTrigger(twin)
                        if twin.period == Some(TriggerPeriod::Before) =>
                    {
                        Some(twin.name.clone())
                    }
                    _ => None,
                }
            })
            .collect();
        statements.extend(created);
        Ok((statements, twins))
    }
}

/// Records a written row before an unframed body can change its identity.
fn capture_keys<DB: sql_traits::traits::DatabaseLike>(
    trigger: &mut CreateTrigger,
    schema: &DB,
    context: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let captures = key_captures(trigger, schema, context)?;
    if !captures.is_empty()
        && let Some(ConditionalStatements::BeginEnd(body)) = &mut trigger.statements
    {
        body.statements.splice(0..0, captures);
    }
    Ok(())
}

/// The statements recording the row `trigger` fires on, for an `AFTER`
/// trigger, before an unframed body can change its identity.
fn key_captures<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &DB,
    context: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    match trigger.events.first() {
        Some(event) if trigger.period == Some(TriggerPeriod::After) => {
            super::hidden_referenced_rows::body_statement_keys::record(
                &trigger.table_name,
                event,
                schema,
                context,
            )
        }
        _ => Ok(Vec::new()),
    }
}

fn drop_trigger(name: ObjectName) -> Statement {
    Statement::DropTrigger(DropTrigger {
        if_exists: true,
        trigger_name: name,
        table_name: None,
        option: None,
    })
}

/// The SQLite trigger `member` runs alone after `event`, taken from
/// `own_parts` when `own` names it.
fn after_part<DB: sql_traits::traits::DatabaseLike>(
    member: &CreateTrigger,
    event: Event,
    own: Option<&(TableKey, String)>,
    own_parts: &mut Vec<CreateTrigger>,
    schema: &DB,
    context: &TranslationContext<'_, DB>,
) -> Result<Option<CreateTrigger>, Error> {
    if own == Some(&trigger_key(member)) {
        return Ok(take_part(own_parts, event));
    }
    let translated = Statement::CreateTrigger(member.clone()).translate_with_warnings(
        schema,
        context,
        &mut |_| {},
    )?;
    Ok(translated.into_iter().find_map(|statement| {
        match statement {
            Statement::CreateTrigger(part)
                if fires_on(&part, event) && part.period == Some(TriggerPeriod::After) =>
            {
                Some(part)
            }
            _ => None,
        }
    }))
}

/// The SQLite name of the twin recording that an `UPDATE` named the columns
/// of `member`'s `UPDATE OF` clause.
fn twin_name(member: &impl TriggerLike) -> ObjectName {
    append_suffix(&trigger_name(member), "_pg2sqlite_of")
}

/// The `AFTER` slots of the table of `trigger` for each event it fires on that
/// a frame runs, `INSERT` and `UPDATE`, which frame it beside the table's
/// maintainers on that event.
fn frame_slots<T: TriggerLike>(trigger: &T) -> impl Iterator<Item = SlotKey> + '_ {
    let table = trigger_table_key(trigger);
    trigger
        .events()
        .iter()
        .filter_map(Event::of)
        .filter(|event| matches!(event, Event::Insert | Event::Update))
        .map(move |event| SlotKey { table: table.clone(), timing: Timing::After, event })
}

/// Whether `slot` is an `AFTER INSERT` or `AFTER UPDATE` slot, which a frame
/// may run.
fn is_frame_slot(slot: &SlotKey) -> bool {
    slot.timing == Timing::After && matches!(slot.event, Event::Insert | Event::Update)
}

/// Whether `trigger` is a constraint row trigger, which fires after the write.
fn is_constraint_row(trigger: &impl TriggerLike) -> bool {
    trigger.deferral().is_some()
        && matches!(
            trigger.orientation(),
            Some(
                TriggerObjectKind::For(TriggerObject::Row)
                    | TriggerObjectKind::ForEach(TriggerObject::Row)
            )
        )
}

/// The trigger among `statements` firing on `event`.
fn own_part(statements: &[Statement], event: Event) -> Option<&CreateTrigger> {
    statements.iter().find_map(|statement| {
        match statement {
            Statement::CreateTrigger(part) if fires_on(part, event) => Some(part),
            _ => None,
        }
    })
}

/// Removes and answers the part among `parts` firing on `event`.
fn take_part(parts: &mut Vec<CreateTrigger>, event: Event) -> Option<CreateTrigger> {
    let index = parts.iter().position(|part| fires_on(part, event))?;
    Some(parts.swap_remove(index))
}

fn fires_on(part: &CreateTrigger, event: Event) -> bool {
    part.events.first().and_then(Event::of) == Some(event)
}

/// The columns an `UPDATE OF` part names, folded and sorted, empty for every
/// column.
fn update_columns(part: &impl TriggerLike) -> Vec<String> {
    let mut columns: Vec<String> = part
        .events()
        .iter()
        .flat_map(|event| {
            match event {
                TriggerEvent::Update(columns) => columns.as_slice(),
                _ => &[],
            }
        })
        .map(folded_ident)
        .collect();
    columns.sort_unstable();
    columns.dedup();
    columns
}

/// One SQLite trigger running `leading` and then the parts of a slot's
/// members in name order, under the delivery guard every part carries as its
/// `WHEN`.
fn merge<DB: sql_traits::traits::DatabaseLike>(
    slot: &SlotKey,
    leading: Vec<Statement>,
    parts: Vec<(&CreateTrigger, CreateTrigger)>,
    schema: &DB,
) -> Result<CreateTrigger, Error> {
    let name = owned_name(&merged_name(slot), &trigger_relation_name(parts[0].0), schema)?;
    let columns = update_columns(&parts[0].1);
    if let Some((member, _)) = parts.iter().find(|(_, part)| update_columns(part) != columns) {
        return Err(Error::forward_refusal(format!(
            "row triggers `{}` and `{}` both fire {} UPDATE on table `{}` but name different \
             UPDATE OF columns. PostgreSQL fires them in name order, which needs one SQLite \
             trigger, and a SQLite trigger cannot tell which columns an UPDATE named.",
            trigger_name(parts[0].0),
            trigger_name(*member),
            slot.timing.word().to_ascii_uppercase(),
            slot.table.name
        )));
    }
    let mut first = None;
    let mut statements = leading;
    for (member, part) in parts {
        debug_assert!(
            first.as_ref().is_none_or(|first: &CreateTrigger| first.condition == part.condition),
            "shared member `{}` keeps its WHEN inside its body",
            member.name()
        );
        let mut part = part;
        if let Some(ConditionalStatements::BeginEnd(body)) = part.statements.take() {
            statements.extend(body.statements);
        }
        first.get_or_insert(part);
    }
    let first = first.expect("a merged slot has members");
    Ok(CreateTrigger {
        name,
        statements: Some(ConditionalStatements::BeginEnd(BeginEndStatements {
            begin_token: crate::impls::ast_builder::keyword_token(
                "BEGIN",
                sqlparser::keywords::Keyword::BEGIN,
            ),
            statements,
            end_token: crate::impls::ast_builder::keyword_token(
                "END",
                sqlparser::keywords::Keyword::END,
            ),
        })),
        ..first
    })
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{ast::Statement, dialect::PostgreSqlDialect, parser::Parser};

    use super::stored_declaration;

    fn rebuild_trigger(declaration: &str) -> String {
        let schema = ParserDB::from_statements(
            Parser::parse_sql(
                &PostgreSqlDialect {},
                "CREATE TABLE documents (identifier INTEGER PRIMARY KEY)",
            )
            .expect("table should parse"),
            "test".to_string(),
        )
        .expect("schema should build");
        let Statement::CreateTrigger(trigger) =
            Parser::parse_sql(&PostgreSqlDialect {}, declaration)
                .expect("trigger should parse")
                .remove(0)
        else {
            panic!("expected trigger");
        };
        Statement::CreateTrigger(stored_declaration(&trigger, &schema)).to_string()
    }

    #[test]
    fn stored_declaration_keeps_unresolved_quoted_function_name() {
        assert_eq!(
            rebuild_trigger(
                r#"CREATE TRIGGER document_insert AFTER INSERT ON documents FOR EACH ROW EXECUTE FUNCTION "Record Insert"()"#,
            ),
            r#"CREATE TRIGGER document_insert AFTER INSERT ON documents FOR EACH ROW EXECUTE FUNCTION "Record Insert"()"#,
        );
    }

    #[test]
    fn stored_declaration_keeps_quoted_old_and_new_transition_tables() {
        assert_eq!(
            rebuild_trigger(
                r#"CREATE TRIGGER document_update AFTER UPDATE ON documents REFERENCING OLD TABLE AS "Old Documents" NEW TABLE AS "New Documents" FOR EACH STATEMENT EXECUTE FUNCTION record_update()"#,
            ),
            r#"CREATE TRIGGER document_update AFTER UPDATE ON documents REFERENCING OLD TABLE AS "Old Documents" NEW TABLE AS "New Documents" FOR EACH STATEMENT EXECUTE FUNCTION record_update()"#,
        );
    }

    #[test]
    fn stored_declaration_keeps_not_deferrable_constraint() {
        assert_eq!(
            rebuild_trigger(
                "CREATE CONSTRAINT TRIGGER document_check AFTER INSERT ON documents NOT DEFERRABLE FOR EACH ROW EXECUTE FUNCTION check_document()",
            ),
            "CREATE CONSTRAINT TRIGGER document_check AFTER INSERT ON documents NOT DEFERRABLE FOR EACH ROW EXECUTE FUNCTION check_document()",
        );
    }

    #[test]
    fn stored_declaration_keeps_initially_immediate_constraint() {
        assert_eq!(
            rebuild_trigger(
                "CREATE CONSTRAINT TRIGGER document_check AFTER UPDATE ON documents DEFERRABLE INITIALLY IMMEDIATE FOR EACH ROW EXECUTE FUNCTION check_document()",
            ),
            "CREATE CONSTRAINT TRIGGER document_check AFTER UPDATE ON documents DEFERRABLE INITIALLY IMMEDIATE FOR EACH ROW EXECUTE FUNCTION check_document()",
        );
    }
}
