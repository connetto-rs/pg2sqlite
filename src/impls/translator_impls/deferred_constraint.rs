//! `DEFERRABLE INITIALLY DEFERRED` constraint triggers, whose bodies
//! PostgreSQL runs at commit against the rows as they stand then.
//!
//! SQLite has no commit-time hook in SQL, and the one check it defers is the
//! foreign key counter. So each firing is queued with the `OLD` and `NEW`
//! values its body reads. A queued row's key is a deferred foreign key into
//! [`BARRIERS`], which never holds a row, so a `COMMIT` fails with `FOREIGN
//! KEY constraint failed` while any firing is still queued, and so does an
//! autocommit write that queues one. [`drain`] runs the queue: the `AFTER
//! DELETE` triggers of [`CHECKS`] are the translated bodies, each held to the
//! rows its check queued, so a violation aborts the drain with the body's own
//! message and a passing body clears the row. Firings drain in the order they
//! were queued, and a rollback takes its queued rows with it.
//!
//! Every check shares [`CHECKS`], since SQLite compiles a scan of every table
//! referencing the queue into each write that queues a firing.

use core::ops::ControlFlow;

use sql_traits::{structs::ConstraintDeferral, traits::TriggerLike, utils::walk::walk_mut};
use sqlparser::ast::{
    BinaryOperator, ColumnDef, ColumnOption, ColumnOptionDef, ConditionalStatements,
    ConstraintCharacteristics, CreateTrigger, DataType, DeferrableInitial, DropTrigger, Expr,
    ForeignKeyConstraint, Ident, LimitClause, ObjectName, ObjectNamePart, ReferentialAction,
    Statement, TableObject, TriggerEvent, TriggerPeriod, VisitorMut,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        function_helpers::{integer_literal, string_literal},
        object_name::{append_suffix, last_ident, last_ident_value_or_display, quoted_ident},
        query_builder::{from_relation, plain_table_factor, single_expr_query},
        translator_impls::rls::{
            generated_key_column, generated_table_column, generated_text_column, one_of,
        },
    },
    manifest::HelperKind,
    traits::translator::TranslatorWithContext,
};

/// The queue of firings not yet checked, in firing order.
pub(crate) const CHECKS: &str = "pg2sqlite_deferred_checks";

/// The always-empty table a queued firing's deferred foreign key names.
const BARRIERS: &str = "pg2sqlite_deferred_barriers";

/// The kind of queue table `name` names, `None` for any other name.
pub(crate) fn helper_kind(name: &str) -> Option<HelperKind> {
    if name.eq_ignore_ascii_case(CHECKS) {
        Some(HelperKind::DeferredChecks)
    } else if name.eq_ignore_ascii_case(BARRIERS) {
        Some(HelperKind::DeferredBarriers)
    } else {
        None
    }
}

/// The key of [`BARRIERS`] and of [`CHECKS`], which orders the firings.
const ID: &str = "id";

/// The column of [`CHECKS`] naming the check that queued the firing.
const SOURCE: &str = "source";

/// The column of [`CHECKS`] naming the event that queued the firing.
const EVENT: &str = "event";

/// The columns of [`CHECKS`] a firing fills before the values its body reads.
const FIRING: [&str; 2] = [SOURCE, EVENT];

/// A row event a deferred constraint trigger fires on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredEvent {
    Insert,
    Update,
    Delete,
}

impl DeferredEvent {
    const ALL: [Self; 3] = [Self::Insert, Self::Update, Self::Delete];

    fn keyword(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }

    /// Whether the event gives the body an `OLD` row and a `NEW` row.
    fn rows(self) -> (bool, bool) {
        match self {
            Self::Insert => (false, true),
            Self::Update => (true, true),
            Self::Delete => (true, false),
        }
    }

    fn of(event: &TriggerEvent) -> Option<Self> {
        match event {
            TriggerEvent::Insert => Some(Self::Insert),
            TriggerEvent::Update(_) => Some(Self::Update),
            TriggerEvent::Delete => Some(Self::Delete),
            TriggerEvent::Truncate => None,
        }
    }
}

/// A deferred constraint trigger the translation unit creates, kept so that
/// dropping it or its table drops the objects it translates into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeferredTrigger {
    name: ObjectName,
    table: String,
    events: Vec<DeferredEvent>,
}

impl DeferredTrigger {
    /// The record of `trigger`, `None` unless it is a deferred constraint
    /// trigger.
    pub(crate) fn of(trigger: &impl TriggerLike) -> Option<Self> {
        is_deferred(trigger).then(|| {
            Self {
                name: super::trigger_slots::trigger_name(trigger),
                table: trigger.target_relation_name().name().to_ascii_lowercase(),
                events: trigger.events().iter().filter_map(DeferredEvent::of).collect(),
            }
        })
    }

    /// The record of the check [`queued`] builds as `name`, firing on
    /// `events` of the table PostgreSQL names `table`.
    pub(crate) fn of_queued(name: ObjectName, table: &str, events: Vec<DeferredEvent>) -> Self {
        Self { name, table: table.to_ascii_lowercase(), events }
    }

    /// Whether the trigger is named `name`, as SQLite compares names.
    pub(crate) fn is_named(&self, name: &ObjectName) -> bool {
        match (last_ident(&self.name), last_ident(name)) {
            (Some(own), Some(other)) => own.value.eq_ignore_ascii_case(&other.value),
            _ => false,
        }
    }

    /// Whether the trigger is attached to `table`, as SQLite compares names.
    pub(crate) fn is_on(&self, table: &ObjectName) -> bool {
        last_ident(table).is_some_and(|ident| ident.value.eq_ignore_ascii_case(&self.table))
    }

    /// The statements dropping every object the trigger translates into,
    /// `if_exists` as the source `DROP TRIGGER` says.
    pub(crate) fn drop_statements(&self, if_exists: bool) -> Vec<Statement> {
        self.events
            .iter()
            .flat_map(|event| {
                [queue_trigger_name(&self.name, *event), check_trigger_name(&self.name, *event)]
            })
            .map(|trigger_name| {
                Statement::DropTrigger(DropTrigger {
                    if_exists,
                    trigger_name,
                    table_name: None,
                    option: None,
                })
            })
            .collect()
    }
}

/// Whether `trigger` is a constraint trigger PostgreSQL runs at commit.
///
/// `INITIALLY DEFERRED` without `DEFERRABLE` is deferrable in PostgreSQL, and
/// `NOT DEFERRABLE INITIALLY DEFERRED` is refused by [`check_clauses`].
#[must_use]
pub(crate) fn is_deferred(trigger: &impl TriggerLike) -> bool {
    trigger.deferral() == Some(ConstraintDeferral::InitiallyDeferred)
}

/// Refuses the clauses PostgreSQL refuses on a constraint trigger, and the
/// `FROM` clause, which only PostgreSQL's own foreign keys use.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] for each such clause.
pub(crate) fn check_clauses(trigger: &CreateTrigger) -> Result<(), Error> {
    if trigger.or_replace {
        return Err(Error::forward_refusal(
            "CREATE OR REPLACE CONSTRAINT TRIGGER is refused by PostgreSQL. Drop the trigger and \
             create it again.",
        ));
    }
    if !matches!(trigger.period, Some(TriggerPeriod::After)) {
        return Err(Error::forward_refusal(
            "a constraint trigger must be an AFTER trigger, as PostgreSQL requires.",
        ));
    }
    if let Some(table) = &trigger.referenced_table_name {
        return Err(Error::forward_refusal(format!(
            "the FROM {table} clause of a constraint trigger serves PostgreSQL's own foreign keys, \
             and SQLite enforces foreign keys without it. Declare the foreign key instead."
        )));
    }
    if let Some(ConstraintCharacteristics { deferrable, initially, enforced }) =
        &trigger.characteristics
    {
        if let Some(enforced) = enforced {
            let clause = if *enforced { "ENFORCED" } else { "NOT ENFORCED" };
            return Err(Error::Postgres {
                sqlstate: sqlstate::pg::FEATURE_NOT_SUPPORTED,
                message: format!("TRIGGER constraints cannot be marked {clause}"),
            });
        }
        if *deferrable == Some(false) && *initially == Some(DeferrableInitial::Deferred) {
            return Err(Error::forward_refusal(
                "a constraint trigger declared INITIALLY DEFERRED must be DEFERRABLE, as \
                 PostgreSQL requires.",
            ));
        }
    }
    Ok(())
}

/// `CREATE TABLE IF NOT EXISTS` for [`BARRIERS`] and [`CHECKS`], which a
/// translation creating a deferred constraint trigger needs.
///
/// The key of [`CHECKS`] references the key of [`BARRIERS`], so a queued row
/// extends a barrier row that never exists. The `ON DELETE CASCADE` such an
/// extension carries never fires. [`CHECKS`] has as many value columns as the
/// widest firing `statements` queue.
pub(crate) fn queue_tables<'s>(statements: impl Iterator<Item = &'s Statement>) -> [Statement; 2] {
    let barriers = ast_builder::create_table(plain_name(BARRIERS), vec![generated_key_column()]);
    let mut key = generated_key_column();
    key.options.push(barrier_key());
    let mut columns = vec![
        key,
        generated_table_column(SOURCE, DataType::Text, true),
        generated_text_column(
            EVENT,
            one_of(EVENT, &DeferredEvent::ALL.map(DeferredEvent::keyword)),
        ),
    ];
    let width = statements.filter_map(queued_values).max().unwrap_or_default();
    columns.extend((0..width).map(|position| {
        ColumnDef {
            name: value_column(position),
            data_type: DataType::Custom(plain_name("ANY"), Vec::new()),
            options: Vec::new(),
        }
    }));
    [barriers, ast_builder::create_table(plain_name(CHECKS), columns)]
}

/// How many values the trigger `statement` creates queues with a firing,
/// `None` for a statement creating no queueing trigger.
fn queued_values(statement: &Statement) -> Option<usize> {
    let Statement::CreateTrigger(CreateTrigger {
        statements: Some(ConditionalStatements::BeginEnd(body)),
        ..
    }) = statement
    else {
        return None;
    };
    body.statements.iter().find_map(|statement| {
        let Statement::Insert(insert) = statement else { return None };
        let TableObject::TableName(table) = &insert.table else { return None };
        last_ident(table)
            .is_some_and(|table| table.value == CHECKS)
            .then(|| insert.columns.len().saturating_sub(FIRING.len()))
    })
}

/// `DELETE FROM` [`CHECKS`], which runs every queued body and fails on the
/// first violation with that body's message.
#[must_use]
pub(crate) fn drain() -> Statement {
    ast_builder::delete(plain_name(CHECKS), None)
}

/// `SELECT 1 FROM` [`CHECKS`] `LIMIT 1`, which answers a row while a firing is
/// queued and compiles none of the queued bodies.
#[must_use]
pub(crate) fn pending() -> Statement {
    let mut query = single_expr_query(
        integer_literal(1),
        from_relation(plain_table_factor(plain_name(CHECKS))),
        None,
    );
    query.limit_clause = Some(LimitClause::LimitOffset {
        limit: Some(integer_literal(1)),
        offset: None,
        limit_by: Vec::new(),
    });
    ast_builder::select_statement(query)
}

/// Translates a deferred constraint trigger into one trigger per event queueing
/// the firing, and one per event running the body when the drain deletes the
/// firing.
///
/// Each event is first translated as the immediate trigger it would be, so
/// the `WHEN` clause, the delivery guard and the body read as they do there.
/// The `WHEN` clause stays on the queueing trigger, since PostgreSQL evaluates
/// it when the event happens. The body moves to the queue, its `NEW` and `OLD`
/// columns read from the values queued with the firing, `NULL` where
/// the event has no such row as in PostgreSQL.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] when the trigger's clauses or body
/// are refused, or when the body reads `NEW` or `OLD` other than one column at
/// a time.
pub(crate) fn translate<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    check_clauses(trigger)?;
    let mut events = Vec::with_capacity(trigger.events.len());
    for event in &trigger.events {
        let CreateTrigger { table_name, condition, statements: body, events: mut fired, .. } =
            immediate(trigger, event, schema, options, emit)?;
        let Some(kind) = DeferredEvent::of(event) else {
            unreachable!("the immediate translation refuses a TRUNCATE trigger")
        };
        let (Some(ConditionalStatements::BeginEnd(body)), Some(event)) = (body, fired.pop()) else {
            return Err(Error::forward_refusal(format!(
                "constraint trigger `{}` translated without a body",
                trigger.name
            )));
        };
        events.push(QueuedEvent {
            table: table_name,
            kind,
            event,
            condition,
            body: body.statements,
        });
    }
    queued(&trigger.name, events)
}

/// One event whose firings a deferred check queues.
pub(crate) struct QueuedEvent {
    /// The table the event happens on.
    pub(crate) table: ObjectName,
    /// What the event is to the check.
    pub(crate) kind: DeferredEvent,
    /// The event as the queueing trigger fires on it.
    pub(crate) event: TriggerEvent,
    /// Whether the event queues a firing, read when it happens.
    pub(crate) condition: Option<Expr>,
    /// What the drain runs, reading `NEW` and `OLD` one column at a time.
    pub(crate) body: Vec<Statement>,
}

/// One trigger per event queueing the firings of the check `name`, and one per
/// event running its body when the drain deletes the firing.
///
/// The body moves to [`CHECKS`], its `NEW` and `OLD` columns read from the
/// values queued with the firing, `NULL` where the event has no such row as in
/// PostgreSQL.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] when a body reads `NEW` or `OLD`
/// other than one column at a time.
pub(crate) fn queued(
    name: &ObjectName,
    mut events: Vec<QueuedEvent>,
) -> Result<Vec<Statement>, Error> {
    let mut values = QueuedValues::default();
    for event in &mut events {
        for statement in &mut event.body {
            values.read_from(statement)?;
        }
    }

    let source = last_ident_value_or_display(name);
    let equals = |column: &str, value: &str| {
        Expr::BinaryOp {
            left: Box::new(pseudo_column("OLD", quoted_ident(column))),
            op: BinaryOperator::Eq,
            right: Box::new(string_literal(value)),
        }
    };
    let mut statements = Vec::with_capacity(2 * events.len());
    for QueuedEvent { table, kind, event, condition, body } in events {
        statements.push(ast_builder::trigger(
            queue_trigger_name(name, kind),
            table,
            TriggerPeriod::After,
            event,
            true,
            condition,
            vec![values.queue(&source, kind)],
        ));
        statements.push(ast_builder::trigger(
            check_trigger_name(name, kind),
            plain_name(CHECKS),
            TriggerPeriod::After,
            TriggerEvent::Delete,
            true,
            Some(Expr::BinaryOp {
                left: Box::new(equals(SOURCE, &source)),
                op: BinaryOperator::And,
                right: Box::new(equals(EVENT, kind.keyword())),
            }),
            body,
        ));
    }
    Ok(statements)
}

/// The trigger as PostgreSQL would fire it immediately on `event` alone,
/// translated as such.
fn immediate<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    event: &TriggerEvent,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<CreateTrigger, Error> {
    let mut single = trigger.clone();
    single.events = vec![event.clone()];
    single.characteristics = None;
    let mut translated = single.translate_with_warnings(schema, options, emit)?;
    match (translated.pop(), translated.is_empty()) {
        (Some((None, translated)), true) => Ok(translated),
        _ => {
            Err(Error::forward_refusal(format!(
                "constraint trigger `{}` translates into more than one SQLite trigger per event, \
                 which a deferred check cannot queue as one firing",
                trigger.name
            )))
        }
    }
}

/// The name of the trigger queueing the firings of `event`.
fn queue_trigger_name(name: &ObjectName, event: DeferredEvent) -> ObjectName {
    append_suffix(name, &format!("_pg2sqlite_{}", event.suffix()))
}

/// The name of the trigger running the body for the firings of `event`.
fn check_trigger_name(name: &ObjectName, event: DeferredEvent) -> ObjectName {
    append_suffix(name, &format!("_pg2sqlite_check_{}", event.suffix()))
}

/// The column of [`CHECKS`] holding the value a firing queues at `position`.
fn value_column(position: usize) -> Ident {
    quoted_ident(&format!("value_{}", position + 1))
}

fn plain_name(name: &str) -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))])
}

/// The deferred foreign key a queued firing breaks until it drains.
fn barrier_key() -> ColumnOptionDef {
    ColumnOptionDef {
        name: None,
        option: ColumnOption::ForeignKey(ForeignKeyConstraint {
            name: None,
            index_name: None,
            columns: Vec::new(),
            foreign_table: plain_name(BARRIERS),
            referred_columns: vec![quoted_ident(ID)],
            on_delete: Some(ReferentialAction::Cascade),
            on_update: None,
            match_kind: None,
            characteristics: Some(ConstraintCharacteristics {
                deferrable: Some(true),
                initially: Some(DeferrableInitial::Deferred),
                enforced: None,
            }),
        }),
    }
}

fn pseudo_column(row: &str, column: Ident) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(row), column])
}

/// Which pseudo-row a body column read names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PseudoRow {
    Old,
    New,
}

impl PseudoRow {
    fn of(ident: &Ident) -> Option<Self> {
        if ident.value.eq_ignore_ascii_case("OLD") {
            Some(Self::Old)
        } else if ident.value.eq_ignore_ascii_case("NEW") {
            Some(Self::New)
        } else {
            None
        }
    }

    fn keyword(self) -> &'static str {
        match self {
            Self::Old => "OLD",
            Self::New => "NEW",
        }
    }
}

/// The `OLD` and `NEW` columns a check's bodies read, each queued in the value
/// column at its position.
#[derive(Default)]
struct QueuedValues {
    read: Vec<(PseudoRow, Ident)>,
}

impl QueuedValues {
    /// The position of `column` of `row`, as SQLite compares column names.
    fn position(&mut self, row: PseudoRow, column: &Ident) -> usize {
        let held = self
            .read
            .iter()
            .position(|(own, read)| *own == row && read.value.eq_ignore_ascii_case(&column.value));
        held.unwrap_or_else(|| {
            self.read.push((row, column.clone()));
            self.read.len() - 1
        })
    }

    /// Records the pseudo-row columns `statement` reads and rewrites each
    /// read to the value column of the deleted queue row.
    fn read_from(&mut self, statement: &mut Statement) -> Result<(), Error> {
        match walk_mut(statement, &mut Rewriter { values: self }) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(error) => Err(error),
        }
    }

    /// The statement queueing one firing of `event` for the check `source`.
    fn queue(&self, source: &str, event: DeferredEvent) -> Statement {
        let (has_old, has_new) = event.rows();
        let columns = FIRING
            .into_iter()
            .map(quoted_ident)
            .chain((0..self.read.len()).map(value_column))
            .map(|column| ObjectName(vec![ObjectNamePart::Identifier(column)]))
            .collect();
        let values = [string_literal(source), string_literal(event.keyword())]
            .into_iter()
            .chain(self.read.iter().map(|(row, column)| {
                let present = match row {
                    PseudoRow::Old => has_old,
                    PseudoRow::New => has_new,
                };
                if present {
                    pseudo_column(row.keyword(), column.clone())
                } else {
                    Expr::Value(sqlparser::ast::Value::Null.into())
                }
            }))
            .collect();
        ast_builder::insert(plain_name(CHECKS), columns, ast_builder::values(vec![values]))
    }
}

struct Rewriter<'a> {
    values: &'a mut QueuedValues,
}

impl VisitorMut for Rewriter<'_> {
    type Break = Error;

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::CompoundIdentifier(parts) => {
                let Some(row) = parts.first().and_then(PseudoRow::of) else {
                    return ControlFlow::Continue(());
                };
                let [_, column] = parts.as_slice() else {
                    return ControlFlow::Break(whole_row_refusal(row));
                };
                let position = self.values.position(row, column);
                *expr = pseudo_column("OLD", value_column(position));
            }
            Expr::Identifier(ident) => {
                if let Some(row) = PseudoRow::of(ident) {
                    return ControlFlow::Break(whole_row_refusal(row));
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

fn whole_row_refusal(row: PseudoRow) -> Error {
    Error::forward_refusal(format!(
        "a deferred constraint trigger body reads {} other than one column at a time, and its \
         firing is queued as the columns the body reads.",
        row.keyword()
    ))
}
