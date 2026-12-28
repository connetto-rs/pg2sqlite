//! The source batch as a history, and the connection program derived from it.
//!
//! A database file keeps what the batch committed to it, while `TEMP` objects
//! and their rows end with the connection. Reconnecting therefore replays the
//! committed history of the connection objects that survive the batch, and
//! refuses when that history would write the database file again.

mod effects;
pub(crate) mod placement;
pub(crate) mod transactions;
pub(crate) mod undone;

use sqlparser::ast::{ObjectName, ObjectType, Statement};

use self::{
    effects::{Catalog, Effects},
    placement::{Files, Homes, Placed},
    transactions::{Outcome, Outline, TransactionId},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::{RefusalCategory, TranslationDirection, TranslationRefusal},
    impls::transaction_blocks::Disposition,
    initialization::{Forms, InitializationError},
    options::TranslationContext,
    script::ConnectionError,
};

/// The position of a statement in the source batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct StatementId(usize);

impl StatementId {
    pub(crate) fn index(self) -> usize {
        self.0
    }
}

/// One source statement and its translation.
pub(crate) struct Unit<'a> {
    /// The source statement.
    pub(crate) source: &'a Statement,
    /// The emitted statements, in order.
    pub(crate) emitted: &'a [Statement],
    /// How PostgreSQL's transaction nesting rules classify the statement.
    pub(crate) disposition: &'a Disposition,
}

/// The statements a connection to an existing database file runs, the
/// committed history of the batch's `TEMP` objects that survive it.
///
/// The error says why the connection part cannot be produced, which leaves
/// initialization usable.
pub(crate) fn connection_program<DB: sql_traits::traits::DatabaseLike>(
    units: &[Unit<'_>],
    context: &TranslationContext<'_, DB>,
    placed: &Placed,
) -> Result<Vec<Statement>, ConnectionError> {
    let sources: Vec<Statement> = units.iter().map(|unit| unit.source.clone()).collect();
    let dispositions: Vec<Disposition> = units.iter().map(|unit| *unit.disposition).collect();
    let outline = Outline::new(&sources, &dispositions);
    let mut catalog = Catalog::default();
    let effects: Vec<Effects> = units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            match outline.outcome(StatementId(index)) {
                Outcome::Committed => {
                    catalog.apply(unit.emitted, |statement| placed.is_connection_local(statement))
                }
                Outcome::Undone | Outcome::Control => Effects::default(),
            }
        })
        .collect();
    let retained = retention(&catalog, &effects);
    if !retained.iter().any(|kept| *kept) {
        return Ok(Vec::new());
    }
    for (index, kept) in retained.iter().enumerate() {
        if *kept && effects[index].persistent_write {
            return Err(refusal(format!(
                "statement {index} of the batch writes rows a surviving TEMP object needs, and \
                 it also writes a table stored in the database file. Replaying it on a new \
                 connection would write that table a second time. Keep TEMP history free of \
                 writes to stored tables."
            )));
        }
    }
    Ok(replay(units, &retained, &outline, context, placed))
}

/// Which units the surviving connection objects need.
///
/// A unit is needed when it changes a needed object, and everything it
/// touches or reads becomes needed in turn. A historical object becomes needed
/// through a unit that runs before its drop, so the search repeats until no
/// unit is added, which keeps that drop in the program too.
fn retention(catalog: &Catalog, effects: &[Effects]) -> Vec<bool> {
    let mut needed = vec![false; catalog.len()];
    for id in catalog.alive() {
        needed[id.index()] = true;
    }
    let mut retained = vec![false; effects.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for (index, effect) in effects.iter().enumerate().rev() {
            if retained[index] || !effect.touches.iter().any(|id| needed[id.index()]) {
                continue;
            }
            retained[index] = true;
            changed = true;
            for id in effect.touches.iter().chain(&effect.reads) {
                needed[id.index()] = true;
            }
        }
    }
    retained
}

/// The connection-local statements of the `retained` units in source order,
/// grouping the ones a source transaction committed together.
fn replay<DB: sql_traits::traits::DatabaseLike>(
    units: &[Unit<'_>],
    retained: &[bool],
    outline: &Outline,
    context: &TranslationContext<'_, DB>,
    placed: &Placed,
) -> Vec<Statement> {
    let mut program = Vec::new();
    let mut open: Option<TransactionId> = None;
    for (index, unit) in units.iter().enumerate() {
        if !retained[index] {
            continue;
        }
        let transaction = outline.transaction(StatementId(index));
        if transaction != open {
            if open.is_some() {
                program.extend(commit(context));
            }
            if transaction.is_some() {
                program.push(begin());
            }
            open = transaction;
        }
        program.extend(
            unit.emitted.iter().filter(|statement| placed.is_connection_local(statement)).cloned(),
        );
    }
    if open.is_some() {
        program.extend(commit(context));
    }
    program
}

/// The fresh-main and fresh-attached forms of every unit, both refused for a
/// `migration`, a batch translated against an earlier schema.
pub(crate) fn fresh_forms(
    units: &[Unit<'_>],
    placed: &Placed,
    migration: bool,
) -> (Forms<Statement>, Forms<Statement>) {
    let fresh = |file| {
        if migration {
            Err(InitializationError::Migration)
        } else {
            Ok(replay_fresh(units, file, placed))
        }
    };
    let main = fresh(Files::MAIN);
    let attached = if placed.attached_configured {
        fresh(Files::ATTACHED)
    } else {
        Err(InitializationError::NoAttachedDatabase)
    };
    (main, attached)
}

/// The units a fresh `file` runs, in source order, each `None` when it runs
/// its emitted form or does not run.
///
/// A unit of the existing file runs only its connection-local statements,
/// since the new connection needs its `TEMP` objects while the file already
/// holds the rest. A unit with objects in both files also runs the ones homed
/// in `file`.
fn replay_fresh(units: &[Unit<'_>], file: Files, placed: &Placed) -> Vec<Option<Vec<Statement>>> {
    let replay_homes = file | Files::CONNECTION;
    units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            let owned = placed.unit_files[index].contains(file);
            if owned {
                return None;
            }
            let spans_both = placed.unit_files[index] == Files::default();
            let runs = |statement: &&Statement| {
                placed.is_connection_local(statement)
                    || (spans_both && file.contains_placement(placed.statement_home(statement)))
            };
            if !replays(replay_homes, unit.source, &placed.homes)
                && !unit.emitted.iter().any(|statement| runs(&statement))
            {
                return None;
            }
            Some(unit.emitted.iter().filter(runs).cloned().collect())
        })
        .collect()
}

/// Whether `statement`, of a unit its target files do not run in full,
/// changes a relation homed in `replay_homes`. Functions, roles, schemas,
/// types and domains belong to no file.
fn replays(replay_homes: Files, statement: &Statement, homes: &Homes) -> bool {
    let recreated =
        |name: &ObjectName| replay_homes.contains_placement(placement::home_of(homes, name));
    match statement {
        Statement::CreateTable(create) => recreated(&create.name),
        Statement::CreateView(view) => recreated(&view.name),
        Statement::CreateIndex(index) => recreated(&index.table_name),
        Statement::AlterTable(alter) => recreated(&alter.name),
        Statement::CreateTrigger(trigger) => recreated(&trigger.table_name),
        Statement::DropTrigger(drop) => drop.table_name.as_ref().is_some_and(recreated),
        Statement::Drop { object_type: ObjectType::Index, names, .. } => {
            names.first().is_some_and(|name| {
                replay_homes.contains_placement(placement::index_home(homes, name))
            })
        }
        _ => false,
    }
}

fn begin() -> Statement {
    Statement::StartTransaction {
        modes: Vec::new(),
        begin: true,
        transaction: None,
        modifier: None,
        statements: Vec::new(),
        exception: None,
        has_end_keyword: false,
    }
}

/// The `COMMIT` of a replayed transaction, running the deferred constraint
/// checks it queued first as a translated `COMMIT` does.
fn commit<DB: sql_traits::traits::DatabaseLike>(
    context: &TranslationContext<'_, DB>,
) -> Vec<Statement> {
    let mut statements: Vec<Statement> = (!context.deferred_triggers().is_empty())
        .then(crate::impls::translator_impls::deferred_constraint::drain)
        .into_iter()
        .collect();
    statements.push(Statement::Commit { chain: false, end: false, modifier: None });
    statements
}

pub(super) fn refusal(detail: String) -> ConnectionError {
    ConnectionError::Translation(TranslationRefusal::new(
        TranslationDirection::PostgreSqlToSqlite,
        RefusalCategory::UnrepresentableSemantics,
        detail,
    ))
}
