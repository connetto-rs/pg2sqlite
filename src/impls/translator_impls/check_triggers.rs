//! Constraints the replica enforces with row triggers created with their
//! table, in place of the table's own `CHECK` or `NOT NULL`.
//!
//! A constraint leaves the table when SQLite cannot hold it there, as a check
//! reading the clock ([`clock_check`](super::clock_check)), when the replica
//! can judge it on some writes only, as a constraint reading a column that a
//! trigger left to the server fills on others ([`server_filled`]), or when
//! SQLite would judge it before a `BEFORE` trigger the replica runs after the
//! write fills a column it reads ([`replica_filled`](super::replica_filled)).
//! Each kind of write the constraint is enforced on gets a trigger aborting
//! with PostgreSQL's message, which yields to the delivery function when one
//! is configured, since PostgreSQL already judged a row the server wrote.
//! SQLite fires the most recently created trigger first, as
//! [`trigger_slots`](super::trigger_slots) measured, so triggers created with
//! the table run after every row trigger created later, as PostgreSQL checks
//! constraints after its `BEFORE` triggers.
//!
//! A constraint is judged by a `BEFORE` trigger on the row the statement
//! writes, and by an `AFTER` trigger on the row the table then holds when it
//! reads a filled column. The `AFTER` trigger skips the filling triggers' own
//! writes, which [`reentry`](super::reentry) marks, so it judges each row
//! once, after the last of them.

use alloc::borrow::Cow;
use core::ops::ControlFlow;

use sql_traits::{structs::ParserDB, traits::TableLike, utils::walk::walk_expressions_mut};
use sqlparser::ast::{
    BinaryOperator, CreateTable, DropTrigger, Expr, Ident, ObjectName, Statement, TriggerEvent,
    TriggerPeriod,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        object_name::{
            last_ident_value_or_display, quoted_ident, resolve_declared_table,
            resolve_translation_table,
        },
        query_builder::{from_relation, plain_table_factor, single_expr_query},
        translator_impls::{
            clock_check::split_clock_checks,
            reentry::{marker_table, unmarked},
            replica_filled::Filled,
            rls::delivery_condition_expr,
            server_filled,
        },
    },
    options::TranslationContext,
};

const VERB_INSERT: &str = "insert";
const VERB_UPDATE: &str = "update";

/// The writes of one kind a constraint is enforced on.
pub(crate) enum Enforced {
    /// None of them.
    Never,
    /// Every one.
    Always,
    /// Those meeting the condition, which reads the written row through `NEW`
    /// and `OLD`.
    Where(Box<Expr>),
}

/// The row a constraint is judged on.
#[derive(Clone, Copy)]
pub(crate) enum Judged {
    /// The row the statement writes, before it is stored.
    Written,
    /// The row the table holds once the `BEFORE` triggers the replica runs
    /// after the write have filled it.
    Stored,
}

/// A constraint of the table enforced by triggers.
pub(crate) struct TriggerConstraint {
    /// The constraint's name as PostgreSQL names it, which names its
    /// triggers.
    pub(crate) name: String,
    /// PostgreSQL's refusal of a row breaking the constraint.
    pub(crate) message: String,
    /// The condition a row breaking the constraint meets, reading it through
    /// `NEW`.
    pub(crate) broken: Expr,
    /// The columns the constraint reads.
    pub(crate) reads: Vec<Ident>,
    pub(crate) insert: Enforced,
    pub(crate) update: Enforced,
    pub(crate) judged: Judged,
}

impl TriggerConstraint {
    /// The verbs naming the triggers the constraint gets, with their events
    /// and the conditions besides the broken row they fire under.
    fn triggers(&self) -> impl Iterator<Item = (&'static str, TriggerEvent, Option<&Expr>)> {
        triggers(&self.insert, &self.update)
    }
}

/// The verbs naming the triggers a constraint enforced on `insert` and on
/// `update` gets, with their events and the conditions besides the broken row
/// they fire under.
fn triggers<'e>(
    insert: &'e Enforced,
    update: &'e Enforced,
) -> impl Iterator<Item = (&'static str, TriggerEvent, Option<&'e Expr>)> {
    [
        (VERB_INSERT, TriggerEvent::Insert, insert),
        (VERB_UPDATE, TriggerEvent::Update(Vec::new()), update),
    ]
    .into_iter()
    .filter_map(|(verb, event, enforced)| {
        match enforced {
            Enforced::Never => None,
            Enforced::Always => Some((verb, event, None)),
            Enforced::Where(condition) => Some((verb, event, Some(condition.as_ref()))),
        }
    })
}

/// The constraints of one table enforced by triggers.
pub(crate) struct TriggerConstraints {
    /// The table's name as PostgreSQL reports it.
    relation: String,
    /// The table's marker table, holding the rows its filling triggers write.
    marker: ObjectName,
    constraints: Vec<TriggerConstraint>,
}

/// Takes out of `create_table` the constraints the replica enforces with
/// triggers or leaves to the server, answering the definition the table is
/// created from and those constraints.
///
/// `schema`, the epoch's, holds the functions of the triggers on the table,
/// and `written`, the schema the statement was written against, the table's
/// checks with the names PostgreSQL gives them. `options` is the table's
/// scope, which every check reads its columns from.
///
/// # Errors
///
/// Propagates a failed schema lookup, a trigger function whose body cannot be
/// read, a check that does not translate, and a check the schema holds no
/// name for that triggers enforce.
pub(crate) fn split<'t>(
    create_table: &'t CreateTable,
    (schema, written): (&ParserDB, &ParserDB),
    options: &TranslationContext<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, TriggerConstraints), Error> {
    let stored = resolve_declared_table(written, create_table)?;
    let relation = stored.map_or_else(
        || last_ident_value_or_display(&create_table.name),
        |stored| stored.stored_table_name().into_owned(),
    );
    let (table, mut constraints) =
        server_filled::split(create_table, (stored, &relation), (schema, written), options, emit)?;
    let (table, clock) =
        then(table, |table| split_clock_checks(table, stored, written, options, emit))?;
    constraints.extend(clock);
    let filled = Filled::of(create_table, schema, options)?;
    for constraint in &mut constraints {
        if filled.reads_any(&constraint.reads) {
            constraint.judged = Judged::Stored;
        }
    }
    let (table, stored_checks) =
        then(table, |table| filled.split(table, (stored, &relation), written, options, emit))?;
    constraints.extend(stored_checks);
    let marker = marker_table(&create_table.name);
    Ok((table, TriggerConstraints { relation, marker, constraints }))
}

/// What `split` answers for `table`, the table still borrowed when `split`
/// takes nothing out of it.
fn then<'t>(
    table: Cow<'t, CreateTable>,
    split: impl for<'a> FnOnce(
        &'a CreateTable,
    ) -> Result<(Cow<'a, CreateTable>, Vec<TriggerConstraint>), Error>,
) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
    match table {
        Cow::Borrowed(table) => split(table),
        Cow::Owned(table) => {
            let (split_table, constraints) = split(&table)?;
            let split_table = match split_table {
                Cow::Borrowed(_) => table,
                Cow::Owned(split_table) => split_table,
            };
            Ok((Cow::Owned(split_table), constraints))
        }
    }
}

/// Drops of the triggers enforcing the constraints of `table` that read one of
/// `columns`, which PostgreSQL drops along with the column.
///
/// `written` is the schema before the drop, still holding the constraints.
///
/// # Errors
///
/// Fails as [`split`] does.
pub(crate) fn dropped_triggers(
    table: &ObjectName,
    columns: &[Ident],
    written: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Vec<Statement>, Error> {
    let Some(stored) = resolve_translation_table(written, table)? else {
        return Ok(Vec::new());
    };
    let scope = crate::options::table_column_scope(Some(stored), written);
    let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
    // Their warnings reached the caller when the table was created.
    let (_, enforced) =
        split(stored, (written, written), scoped.as_ref().unwrap_or(options), &mut |_| {})?;
    let TriggerConstraints { relation, constraints, .. } = enforced;
    let dropped = |constraint: &TriggerConstraint| {
        constraint
            .reads
            .iter()
            .any(|read| columns.iter().any(|column| column.value.eq_ignore_ascii_case(&read.value)))
    };
    Ok(constraints
        .iter()
        .filter(|constraint| dropped(constraint))
        .flat_map(|constraint| {
            constraint.triggers().map(|(verb, ..)| {
                Statement::DropTrigger(DropTrigger {
                    if_exists: false,
                    trigger_name: ObjectName::from(vec![quoted_ident(&trigger_name(
                        &relation,
                        &constraint.name,
                        verb,
                    ))]),
                    table_name: None,
                    option: None,
                })
            })
        })
        .collect())
}

/// The name of the trigger enforcing `constraint` of `relation` on `verb`.
fn trigger_name(relation: &str, constraint: &str, verb: &str) -> String {
    format!("{relation}_{constraint}_{verb}")
}

/// `left` and `right`, each nested.
pub(crate) fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(Expr::Nested(Box::new(left))),
        op: BinaryOperator::And,
        right: Box::new(Expr::Nested(Box::new(right))),
    }
}

/// `broken`, which reads the written row through `NEW`, read from the row
/// `table` holds at the written row's `rowid`.
fn breaks_stored(table: &ObjectName, mut broken: Expr) -> Expr {
    let _: ControlFlow<()> = walk_expressions_mut(&mut broken, |node| {
        if let Expr::CompoundIdentifier(parts) = node
            && let [row, column] = parts.as_mut_slice()
            && row.value.eq_ignore_ascii_case("NEW")
        {
            *node = Expr::Identifier(core::mem::replace(column, Ident::new("")));
        }
        ControlFlow::Continue(())
    });
    let at_row = Expr::BinaryOp {
        left: Box::new(Expr::Identifier(Ident::new("rowid"))),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::CompoundIdentifier(vec![Ident::new("NEW"), Ident::new("rowid")])),
    };
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            Expr::Value(sqlparser::ast::Value::Number("1".to_owned(), false).into()),
            from_relation(plain_table_factor(table.clone())),
            Some(and(at_row, broken)),
        )),
        negated: false,
    }
}

impl TriggerConstraints {
    /// The name of a constraint judged on the stored row, `None` when every
    /// constraint is judged on the written one.
    pub(crate) fn judged_stored(&self) -> Option<&str> {
        self.constraints
            .iter()
            .find(|constraint| matches!(constraint.judged, Judged::Stored))
            .map(|constraint| constraint.name.as_str())
    }

    /// The triggers enforcing each constraint on the emitted `table`.
    pub(crate) fn into_triggers(
        self,
        table: &ObjectName,
        options: &TranslationContext<'_>,
    ) -> Vec<Statement> {
        let Self { relation, marker, constraints } = self;
        constraints
            .into_iter()
            .flat_map(|constraint| {
                let TriggerConstraint { name, message, broken, insert, update, judged, .. } =
                    constraint;
                let (period, broken) = match judged {
                    Judged::Written => (TriggerPeriod::Before, broken),
                    Judged::Stored => {
                        (
                            TriggerPeriod::After,
                            and(unmarked(&marker, "NEW"), breaks_stored(table, broken)),
                        )
                    }
                };
                triggers(&insert, &update)
                    .map(|(verb, event, condition)| {
                        let broken = condition.map_or_else(
                            || broken.clone(),
                            |condition| and(broken.clone(), condition.clone()),
                        );
                        ast_builder::trigger(
                            ObjectName::from(vec![quoted_ident(&trigger_name(
                                &relation, &name, verb,
                            ))]),
                            table.clone(),
                            period,
                            event,
                            true,
                            delivery_condition_expr(Some(broken), options),
                            vec![ast_builder::raise_statement("ABORT", Some(&message), None)],
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}
