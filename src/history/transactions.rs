//! Which source statements survive the batch's transaction control.
//!
//! The outline needs no catalog. A statement is undone by the rollback that
//! covers it or by a transaction still open at the end of the batch, and the
//! statements that survive are exactly the ones the batch commits.

use alloc::collections::BTreeMap;

use sqlparser::ast::{Ident, Statement};

use super::StatementId;
use crate::impls::transaction_blocks::Disposition;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The explicit transaction a statement ran inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransactionId(usize);

/// What the batch's transaction control leaves of one statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The statement's effects persist.
    Committed,
    /// A rollback, or a transaction left open, discards the effects.
    Undone,
    /// A transaction control statement, which has no effects of its own.
    Control,
}

/// Per-statement outcomes and enclosing transactions.
pub(crate) struct Outline {
    outcomes: Vec<Outcome>,
    transactions: Vec<Option<TransactionId>>,
    /// Whether an explicit transaction is open as each statement starts.
    open_before: Vec<bool>,
    /// The statement whose end each rollback returns the batch to.
    returns_to: BTreeMap<usize, usize>,
    /// The rollback undoing each statement and each earlier rollback one
    /// undoes.
    undone_by: BTreeMap<usize, usize>,
    /// The statement opening the transaction the batch leaves open.
    left_open_at: Option<usize>,
}

struct Frame {
    name: Option<Ident>,
    /// The statement opening the transaction or declaring the savepoint.
    opened_at: usize,
    start: usize,
}

impl Outline {
    /// Reads the outline of `statements`, which `dispositions` has already
    /// validated for PostgreSQL's transaction nesting rules.
    pub(crate) fn new(statements: &[Statement], dispositions: &[Disposition]) -> Self {
        let mut outcomes = vec![Outcome::Committed; statements.len()];
        let mut transactions = vec![None; statements.len()];
        let mut open_before = Vec::with_capacity(statements.len());
        let mut frames: Vec<Frame> = Vec::new();
        let mut pending: Vec<usize> = Vec::new();
        let mut open: Option<TransactionId> = None;
        let mut next = 0;
        let mut returns_to = BTreeMap::new();
        let mut undone_by = BTreeMap::new();

        for (index, statement) in statements.iter().enumerate() {
            open_before.push(open.is_some());
            if matches!(dispositions[index], Disposition::DropNoOp { .. }) {
                outcomes[index] = Outcome::Control;
                continue;
            }
            match statement {
                Statement::StartTransaction { .. } => {
                    outcomes[index] = Outcome::Control;
                    open = Some(TransactionId(next));
                    next += 1;
                    frames.push(Frame { name: None, opened_at: index, start: 0 });
                }
                Statement::Savepoint { name } => {
                    outcomes[index] = Outcome::Control;
                    frames.push(Frame {
                        name: Some(name.clone()),
                        opened_at: index,
                        start: pending.len(),
                    });
                }
                Statement::ReleaseSavepoint { name } => {
                    outcomes[index] = Outcome::Control;
                    if let Some(position) = innermost(&frames, name) {
                        frames.truncate(position);
                    }
                }
                Statement::Rollback { savepoint: Some(name), .. } => {
                    outcomes[index] = Outcome::Control;
                    if let Some(position) = innermost(&frames, name) {
                        let start = frames[position].start;
                        for undone in pending.drain(start..) {
                            settle(&mut outcomes[undone], Outcome::Undone);
                            undone_by.insert(undone, index);
                        }
                        pending.push(index);
                        returns_to.insert(index, frames[position].opened_at);
                        frames.truncate(position + 1);
                    }
                }
                Statement::Commit { chain, .. } | Statement::Rollback { chain, .. } => {
                    outcomes[index] = Outcome::Control;
                    let outcome = if matches!(statement, Statement::Commit { .. }) {
                        Outcome::Committed
                    } else {
                        if let Some(transaction) = frames.first() {
                            returns_to.insert(index, transaction.opened_at);
                        }
                        Outcome::Undone
                    };
                    for finished in pending.drain(..) {
                        settle(&mut outcomes[finished], outcome);
                        if outcome == Outcome::Undone {
                            undone_by.insert(finished, index);
                        }
                    }
                    frames.clear();
                    open = None;
                    if *chain {
                        open = Some(TransactionId(next));
                        next += 1;
                        frames.push(Frame { name: None, opened_at: index, start: 0 });
                    }
                }
                _ => {
                    if open.is_some() {
                        pending.push(index);
                        transactions[index] = open;
                    }
                }
            }
        }
        for unfinished in pending {
            settle(&mut outcomes[unfinished], Outcome::Undone);
        }
        let left_open_at = frames.first().map(|transaction| transaction.opened_at);
        Self { outcomes, transactions, open_before, returns_to, undone_by, left_open_at }
    }

    /// Whether statement `index` of the batch controls its transactions.
    pub(crate) fn controls(&self, index: usize) -> bool {
        self.outcomes[index] == Outcome::Control
    }

    /// Whether statement `index` of the batch rolls back earlier ones.
    pub(crate) fn rolls_back(&self, index: usize) -> bool {
        self.returns_to.contains_key(&index)
    }

    /// The rollback undoing statement `index`.
    pub(crate) fn undone_by(&self, index: usize) -> Option<usize> {
        self.undone_by.get(&index).copied()
    }

    /// Each statement a rollback undoes, with that rollback.
    pub(crate) fn undone(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.undone_by.iter().map(|(undone, rollback)| (*undone, *rollback))
    }

    /// `rollback` and the rollbacks around it, the innermost first.
    pub(crate) fn enclosing(&self, rollback: usize) -> impl Iterator<Item = usize> + '_ {
        core::iter::successors(Some(rollback), |rollback| self.undone_by(*rollback))
    }

    /// Whether what statement `later` does holds for as long as what the
    /// earlier statement `index` does.
    pub(crate) fn lasts(&self, later: usize, index: usize) -> bool {
        let around = self.undone_by(index);
        around.is_none_or(|rollback| later < rollback)
            && self.undone_by(later).is_none_or(|undoing| {
                around.is_some_and(|rollback| self.enclosing(rollback).any(|by| by == undoing))
            })
    }

    /// Whether statement `index` never commits.
    pub(crate) fn undoes(&self, index: usize) -> bool {
        self.outcomes[index] == Outcome::Undone
    }

    /// Whether the batch returns to the end of statement `index`.
    fn is_returned_to(&self, index: usize) -> bool {
        self.left_open_at == Some(index)
            || self.returns_to.values().any(|returned_to| *returned_to == index)
    }

    /// What the batch leaves of `statement`.
    pub(crate) fn outcome(&self, statement: StatementId) -> Outcome {
        self.outcomes[statement.index()]
    }

    /// The explicit transaction `statement` ran inside, if any.
    pub(crate) fn transaction(&self, statement: StatementId) -> Option<TransactionId> {
        self.transactions[statement.index()]
    }

    /// Whether an explicit transaction is open when statement `index` of the
    /// batch starts.
    pub(crate) fn open_before(&self, index: usize) -> bool {
        self.open_before[index]
    }
}

/// What a walk over a batch holds at each statement a rollback returns to.
pub(crate) struct Checkpoints<'o, T> {
    outline: &'o Outline,
    kept: BTreeMap<usize, T>,
}

impl<'o, T: Clone> Checkpoints<'o, T> {
    pub(crate) fn new(outline: &'o Outline) -> Self {
        Self { outline, kept: BTreeMap::new() }
    }

    /// Brings `state`, which holds statement `index`, to where it leaves it.
    pub(crate) fn follow(&mut self, index: usize, state: &mut T) {
        if let Some(kept) = self.returned(index) {
            *state = kept;
        }
        self.keep(index, || state.clone());
    }

    /// The state a rollback at `index` returns to.
    pub(crate) fn returned(&self, index: usize) -> Option<T> {
        self.outline.returns_to.get(&index).map(|start| self.kept[start].clone())
    }

    /// Keeps the `state` after statement `index` if the batch returns to it.
    pub(crate) fn keep(&mut self, index: usize, state: impl FnOnce() -> T) {
        if self.outline.is_returned_to(index) {
            self.kept.insert(index, state());
        }
    }

    /// The state the batch leaves, `state` following its last statement.
    pub(crate) fn finish(mut self, state: T) -> T {
        self.outline.left_open_at.and_then(|start| self.kept.remove(&start)).unwrap_or(state)
    }
}

/// Settles the outcome of a statement its transaction decides.
fn settle(outcome: &mut Outcome, settled: Outcome) {
    if *outcome != Outcome::Control {
        *outcome = settled;
    }
}

/// The most recent frame named `name`, compared as PostgreSQL compares
/// identifiers.
fn innermost(frames: &[Frame], name: &Ident) -> Option<usize> {
    frames.iter().rposition(|frame| frame.name.as_ref().is_some_and(|frame| same_name(frame, name)))
}

fn same_name(left: &Ident, right: &Ident) -> bool {
    match (left.quote_style, right.quote_style) {
        (None, None) => left.value.eq_ignore_ascii_case(&right.value),
        (None, Some(_)) => left.value.to_ascii_lowercase() == right.value,
        (Some(_), None) => left.value == right.value.to_ascii_lowercase(),
        (Some(_), Some(_)) => left.value == right.value,
    }
}
