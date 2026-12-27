//! The one SQLite trigger running a table's `AFTER INSERT` or `AFTER UPDATE`
//! triggers once per row, after the writes of its `BEFORE` triggers on that
//! event assigning `NEW`, with those writes read as `NEW`.
//!
//! Each run opens a frame, a record-table row whose `id` its records carry, so
//! a member updating its own row nests a frame and finds its records after.

use sql_traits::utils::walk::{WalkMut, walk_expressions_mut};
use sqlparser::ast::{
    Assignment, AssignmentTarget, BinaryOperator, ConditionalStatements, CreateTrigger, Expr,
    Ident, LimitClause, ObjectName, ObjectNamePart, OrderBy, OrderByExpr, OrderByKind,
    OrderByOptions, OrderBySort, SetExpr, Statement, TriggerEvent, TriggerPeriod,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        derived_writes::reopens,
        expr_helpers::is_null,
        query_builder::{from_relation, make_query, make_simple_select, plain_table_factor},
        translator_impls::{
            condition_injection::inject_condition_into_dml_statement,
            create_trigger::{merge_conditions, without_delivery_guard},
            definer::{as_key_action, key_action_statements},
            reentry::{FRAME, MEMBER, ROW, VALUE, marker_table, marks_row, record_table, unmarked},
            trigger_steps,
        },
    },
};

/// A member of a frame, the SQLite trigger it would be alone on `UPDATE`.
pub(crate) struct FrameMember {
    /// The name of its `BEFORE UPDATE OF` twin.
    pub(crate) twin: ObjectName,
    pub(crate) part: CreateTrigger,
    /// Whether it keeps the referenced side of a foreign key, whose condition
    /// answers alike however often it is read.
    pub(crate) keeps_key: bool,
}

/// A trigger's statements with the condition they run under, none when they
/// always run.
type GuardedBody = (Vec<Statement>, Option<Expr>);

/// A table's framed `AFTER UPDATE` slot.
pub(crate) struct Frame {
    /// The table as PostgreSQL names it, which names its marker tables.
    pub(crate) table: ObjectName,
    /// The `BEFORE UPDATE` triggers assigning `NEW`, in name order.
    pub(crate) maintainers: Vec<FrameMember>,
    /// The columns they assign, as SQLite stores them.
    pub(crate) assigned: Vec<String>,
    /// The `AFTER UPDATE` triggers, in name order.
    pub(crate) members: Vec<FrameMember>,
    /// The delivery guard the members' `WHEN` starts with, which the frame and
    /// its twins fire under instead.
    pub(crate) delivery: Option<Expr>,
}

/// What a record-table row is about, held in its `member` as a code no other
/// member of the frame shares.
#[derive(Clone, Copy)]
enum Member {
    /// The row opening a frame.
    Frame,
    /// The `UPDATE` named a column the trigger at this position fires on.
    Named(usize),
    /// Whether the trigger at this position runs in the frame.
    Run(usize),
    /// The value the assigned column at this position holds after the
    /// maintainers' writes.
    Written(usize),
}

impl Member {
    fn code(self) -> Expr {
        let code = match self {
            Self::Frame => 0,
            Self::Named(position) => 3 * position + 1,
            Self::Run(position) => 3 * position + 2,
            Self::Written(position) => 3 * position + 3,
        };
        Expr::Value(sqlparser::ast::Value::Number(code.to_string(), false).into())
    }
}

fn identifier(name: &str) -> Expr {
    Expr::Identifier(Ident::new(name))
}

fn columns(names: &[&str]) -> Vec<ObjectName> {
    names
        .iter()
        .map(|name| ObjectName(vec![ObjectNamePart::Identifier(Ident::new(*name))]))
        .collect()
}

fn new_rowid(identity: &str) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new("NEW"), Ident::new(identity)])
}

fn equals(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::Eq, right: Box::new(right) }
}

fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(Expr::Nested(Box::new(left))),
        op: BinaryOperator::And,
        right: Box::new(Expr::Nested(Box::new(right))),
    }
}

fn subquery(projection: Expr, records: &ObjectName, selection: Expr) -> Expr {
    Expr::Subquery(Box::new(crate::impls::query_builder::single_expr_query(
        projection,
        from_relation(plain_table_factor(records.clone())),
        Some(selection),
    )))
}

/// The `id` of the innermost frame open on the row.
fn frame_id(records: &ObjectName, identity: &str) -> Expr {
    subquery(
        crate::impls::function_helpers::simple_function_expr("max", vec![identifier("id")], None),
        records,
        and(marks_row("NEW", identity), equals(identifier(MEMBER), Member::Frame.code())),
    )
}

/// Whether the current frame holds a record of `member`.
fn recorded(records: &ObjectName, member: Member, identity: &str) -> Expr {
    Expr::Exists {
        subquery: Box::new(crate::impls::query_builder::single_expr_query(
            Expr::Value(sqlparser::ast::Value::Number("1".to_string(), false).into()),
            from_relation(plain_table_factor(records.clone())),
            Some(and(
                equals(identifier(FRAME), frame_id(records, identity)),
                equals(identifier(MEMBER), member.code()),
            )),
        )),
        negated: false,
    }
}

/// What the current frame recorded for `member`, a value every frame records
/// before reading it. A frame nested on the row has deleted its records by the
/// time the one around it reads its own, so the latest record is the current
/// frame's.
fn latest(records: &ObjectName, member: Member, identity: &str) -> Expr {
    let mut query = crate::impls::query_builder::single_expr_query(
        identifier(VALUE),
        from_relation(plain_table_factor(records.clone())),
        Some(and(marks_row("NEW", identity), equals(identifier(MEMBER), member.code()))),
    );
    query.order_by = Some(OrderBy {
        kind: OrderByKind::Expressions(vec![OrderByExpr {
            expr: identifier("id"),
            options: OrderByOptions { sort: Some(OrderBySort::Desc), nulls_first: None },
            with_fill: None,
        }]),
        interpolate: None,
        siblings: false,
    });
    query.limit_clause = Some(LimitClause::LimitOffset {
        limit: Some(Expr::Value(sqlparser::ast::Value::Number("1".to_string(), false).into())),
        offset: None,
        limit_by: Vec::new(),
    });
    Expr::Subquery(Box::new(query))
}

/// Records `member` for the row, with the `value` the current frame holds for
/// it, or for a frame to claim when there is none.
fn record(records: &ObjectName, member: Member, value: Option<Expr>, identity: &str) -> Statement {
    let mut values = vec![new_rowid(identity), member.code()];
    let mut targets = vec![ROW, MEMBER];
    if let Some(value) = value {
        values.extend([value, frame_id(records, identity)]);
        targets.extend([VALUE, FRAME]);
    }
    ast_builder::insert(
        records.clone(),
        columns(&targets),
        make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                ast_builder::select_items(values),
                Vec::new(),
                None,
            ))),
        ),
    )
}

/// Records the value `column`, assigned at `position`, holds after the
/// maintainers' writes.
fn snapshot(
    records: &ObjectName,
    table: &ObjectName,
    column: &str,
    position: usize,
    identity: &str,
) -> Statement {
    ast_builder::insert(
        records.clone(),
        columns(&[ROW, MEMBER, VALUE, FRAME]),
        make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                ast_builder::select_items(vec![
                    new_rowid(identity),
                    Member::Written(position).code(),
                    Expr::Identifier(Ident::with_quote('"', column)),
                    frame_id(records, identity),
                ]),
                from_relation(plain_table_factor(table.clone())),
                Some(equals(identifier(identity), new_rowid(identity))),
            ))),
        ),
    )
}

/// Reads each `NEW.<column>` of `assigned` as the maintainers wrote it.
fn read_written<V: WalkMut>(
    node: &mut V,
    records: &ObjectName,
    assigned: &[String],
    identity: &str,
) {
    let _ = walk_expressions_mut(node, |expr| {
        if let Expr::CompoundIdentifier(parts) = expr
            && let [row, column] = parts.as_slice()
            && row.value.eq_ignore_ascii_case("NEW")
            && let Some(position) =
                assigned.iter().position(|assigned| assigned.eq_ignore_ascii_case(&column.value))
        {
            *expr = latest(records, Member::Written(position), identity);
        }
        core::ops::ControlFlow::<()>::Continue(())
    });
}

/// `statement` run only where `condition` holds, an `INSERT ... VALUES` split
/// into one `INSERT ... SELECT` per row.
fn guarded(statement: Statement, condition: &Expr) -> Result<Vec<Statement>, Error> {
    let rows = match &statement {
        Statement::Insert(insert) => {
            match insert.source.as_deref().map(|source| source.body.as_ref()) {
                Some(SetExpr::Values(values)) => Some(values.rows.clone()),
                _ => None,
            }
        }
        _ => None,
    };
    let Some(rows) = rows else {
        let mut statement = statement;
        inject_condition_into_dml_statement(&mut statement, condition.clone())?;
        return Ok(vec![statement]);
    };
    let Statement::Insert(insert) = statement else { unreachable!("only an INSERT has rows") };
    Ok(rows
        .into_iter()
        .map(|row| {
            let mut insert = insert.clone();
            insert.source = Some(Box::new(make_query(
                None,
                SetExpr::Select(Box::new(make_simple_select(
                    ast_builder::select_items(row.content),
                    Vec::new(),
                    Some(condition.clone()),
                ))),
            )));
            Statement::Insert(insert)
        })
        .collect())
}

/// The columns the `UPDATE OF` clause of `part` names, none for every column.
fn named_columns(part: &CreateTrigger) -> &[Ident] {
    part.events
        .iter()
        .find_map(|event| {
            match event {
                TriggerEvent::Update(columns) => Some(columns.as_slice()),
                _ => None,
            }
        })
        .unwrap_or_default()
}

fn body(part: CreateTrigger) -> Vec<Statement> {
    match part.statements {
        Some(ConditionalStatements::BeginEnd(body)) => body.statements,
        Some(ConditionalStatements::Sequence { statements }) => statements,
        None => Vec::new(),
    }
}

impl Frame {
    /// The twins recording the members' `UPDATE OF` columns and the framed
    /// trigger, named `name`, firing after `event`, last, after the steps it
    /// runs when it is oversized.
    ///
    /// # Errors
    ///
    /// Refuses a member whose body holds a statement no condition reaches.
    pub(crate) fn emit<DB: sql_traits::traits::DatabaseLike>(
        self,
        name: ObjectName,
        event: TriggerEvent,
        schema: &DB,
        context: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Vec<Statement>, Error> {
        let Self { table, mut maintainers, assigned, mut members, delivery } = self;
        let identity = super::reentry::row_identity(&table, schema)?;
        if let Some(delivery) = &delivery {
            for member in maintainers.iter_mut().chain(&mut members) {
                member.part.condition =
                    without_delivery_guard(member.part.condition.take(), delivery);
            }
        }
        let marker = marker_table(&table);
        let records = record_table(&table);
        let Some(target) =
            maintainers.iter().chain(&members).map(|member| member.part.table_name.clone()).next()
        else {
            return Ok(Vec::new());
        };
        // A trigger's position among the maintainers followed by the members
        // numbers its records.
        let first_member = maintainers.len();
        let mut twins = Vec::new();
        for (position, member) in maintainers.iter().chain(&members).enumerate() {
            let named_columns = named_columns(&member.part);
            if named_columns.is_empty() {
                continue;
            }
            twins.push(ast_builder::trigger(
                member.twin.clone(),
                target.clone(),
                TriggerPeriod::Before,
                TriggerEvent::Update(named_columns.to_vec()),
                true,
                merge_conditions(delivery.clone(), Some(unmarked(&marker, "OLD", identity))),
                vec![record(&records, Member::Named(position), None, identity)],
            ));
        }

        let mut units = vec![vec![record(&records, Member::Frame, None, identity)]];
        if !twins.is_empty() {
            units.push(vec![ast_builder::update(
                records.clone(),
                vec![Assignment {
                    target: AssignmentTarget::ColumnName(columns(&[FRAME]).remove(0)),
                    value: frame_id(&records, identity),
                }],
                Some(and(
                    and(marks_row("NEW", identity), is_null(identifier(FRAME))),
                    Expr::BinaryOp {
                        left: Box::new(identifier(MEMBER)),
                        op: BinaryOperator::NotEq,
                        right: Box::new(Member::Frame.code()),
                    },
                )),
            )]);
        }
        // PostgreSQL runs each BEFORE trigger on the row the previous one
        // returned.
        for (position, member) in maintainers.into_iter().enumerate() {
            let run = run_condition(&records, position, &member, identity).map(|condition| {
                units.push(vec![record(
                    &records,
                    Member::Run(position),
                    Some(condition),
                    identity,
                )]);
                latest(&records, Member::Run(position), identity)
            });
            units.extend(in_order(vec![(body(member.part), run)])?);
        }
        units.extend(assigned.iter().enumerate().map(|(position, column)| {
            vec![snapshot(&records, &target, column, position, identity)]
        }));
        let mut key_events = super::hidden_referenced_rows::body_statement_keys::record(
            &target, &event, schema, context,
        )?;
        read_written(&mut key_events, &records, &assigned, identity);
        units.push(key_events);
        for member in &mut members {
            read_written(&mut member.part.condition, &records, &assigned, identity);
            read_written(&mut member.part.statements, &records, &assigned, identity);
        }
        // PostgreSQL decides every AFTER trigger at the write, before any runs.
        let (decisions, runs) = decide(&records, first_member, members, identity);
        units.extend(decisions.into_iter().map(|decision| vec![decision]));
        units.extend(in_order(runs)?);
        for column in [FRAME, "id"] {
            units.push(vec![ast_builder::delete(
                records.clone(),
                Some(equals(identifier(column), frame_id(&records, identity))),
            )]);
        }

        // A maintenance write is an UPDATE, so only an UPDATE frame skips one.
        let skip_maintained = matches!(event, TriggerEvent::Update(_));
        let framed = ast_builder::trigger_definition(
            name,
            target,
            TriggerPeriod::After,
            event,
            true,
            merge_conditions(delivery, skip_maintained.then(|| unmarked(&marker, "OLD", identity))),
            Vec::new(),
        );
        twins.extend(trigger_steps::create(framed, units));
        Ok(twins)
    }
}

/// The statements recording whether each of `members`, the first at position
/// `first`, runs in the current frame, and each member's body with the
/// condition it runs under. The keys firing under one condition share a record.
fn decide(
    records: &ObjectName,
    first: usize,
    members: Vec<FrameMember>,
    identity: &str,
) -> (Vec<Statement>, Vec<GuardedBody>) {
    let mut decisions = Vec::new();
    let mut runs = Vec::with_capacity(members.len());
    let mut shared: Vec<(Expr, Member)> = Vec::new();
    for (position, member) in (first..).zip(members) {
        let run = run_condition(records, position, &member, identity).map(|condition| {
            let held = shared
                .iter()
                .find(|(decided, _)| member.keeps_key && *decided == condition)
                .map(|(_, held)| *held);
            let decision = held.unwrap_or_else(|| {
                let own = Member::Run(position);
                decisions.push(record(records, own, Some(condition.clone()), identity));
                if member.keeps_key {
                    shared.push((condition, own));
                }
                own
            });
            latest(records, decision, identity)
        });
        runs.push((body(member.part), run));
    }
    (decisions, runs)
}

/// The condition the statements of the trigger `member`, at `position`, run
/// under, none when they always run.
fn run_condition(
    records: &ObjectName,
    position: usize,
    member: &FrameMember,
    identity: &str,
) -> Option<Expr> {
    let claimed = (!named_columns(&member.part).is_empty())
        .then(|| recorded(records, Member::Named(position), identity));
    match (member.part.condition.clone(), claimed) {
        (Some(condition), Some(claimed)) => Some(and(condition, claimed)),
        (condition, claimed) => condition.or(claimed),
    }
}

/// The statements of `bodies` in order, each body run only where its condition
/// holds, grouped into the units one program runs whole. Key actions following
/// one another run under one frame of the definer stack, since nothing runs
/// between them, and those running under one condition share the calls marking
/// their writes as the server's.
pub(crate) fn in_order(bodies: Vec<GuardedBody>) -> Result<Vec<Vec<Statement>>, Error> {
    let mut units = Vec::new();
    let mut bodies = bodies.into_iter().peekable();
    while let Some((body, condition)) = bodies.next() {
        let Some(action) = key_action_statements(&body) else {
            units.push(run_guarded(body, condition.as_ref())?);
            continue;
        };
        let mut actions = vec![(action.to_vec(), condition.clone())];
        let mut framing = condition;
        while let Some((next, next_condition)) =
            bodies.next_if(|(next, _)| key_action_statements(next).is_some())
        {
            let mut action = key_action_statements(&next).unwrap_or_default();
            if let Some((previous, previous_condition)) = actions.last_mut()
                && *previous_condition == next_condition
                && let (Some(closing), [opening, rest @ ..]) = (previous.last(), action)
                && reopens(closing, opening)
            {
                previous.pop();
                action = rest;
            }
            // Actions running under different conditions share a frame pushed
            // whether or not one of them runs.
            if next_condition != framing {
                framing = None;
            }
            actions.push((action.to_vec(), next_condition));
        }
        let mut framed = as_key_action(Vec::new()).into_iter();
        let push = framed.next().into_iter().collect();
        units.push(run_guarded(push, framing.as_ref())?);
        for (action, condition) in actions {
            units.push(run_guarded(action, condition.as_ref())?);
        }
        units.push(run_guarded(framed.collect(), framing.as_ref())?);
    }
    Ok(units)
}

fn run_guarded(statements: Vec<Statement>, run: Option<&Expr>) -> Result<Vec<Statement>, Error> {
    let Some(run) = run else { return Ok(statements) };
    let mut guarded_statements = Vec::with_capacity(statements.len());
    for statement in statements {
        guarded_statements.extend(guarded(statement, run)?);
    }
    Ok(guarded_statements)
}
