//! `PERFORM pg_advisory_xact_lock(...)`, a transaction-scoped advisory lock a
//! trigger body takes for its effect.
//!
//! PostgreSQL waits until no other transaction holds the lock on the key, then
//! holds it until the transaction ends. A SQLite trigger fires inside a write
//! statement, and SQLite admits one writer per database from the start of
//! that statement until its transaction ends, so the connection firing the
//! trigger already keeps every other writer out for as long as the lock would.
//! The call translates to no statement, and its key goes with it.
//!
//! A session lock outlives the transaction, a `try` form answers whether
//! another session holds the lock, and an unlock releases one early. The
//! single writer stands for none of those, so they stay refused as functions
//! SQLite does not have.

use core::ops::ControlFlow;

use sql_traits::utils::walk::{walk_expressions, walk_relations};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, Statement, Value,
};
use sqlparser_plpgsql::embedded;

use super::{
    PlPgSqlTranslator,
    scope::{Binding, BodyScope, BoundValue, fold},
    translator::FOUND,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error, impls::translator_impls::sql_helper::schema_helper, options::TranslationContext,
};

impl PlPgSqlTranslator {
    /// Whether `statement`, the query of a `PERFORM`, takes a lock the writer
    /// firing the trigger already holds, setting `FOUND` as the one row the
    /// call answers does when it does.
    ///
    /// # Errors
    ///
    /// Refuses what [`held_by_the_writer`] refuses.
    pub(super) fn perform_advisory_lock<DB: sql_traits::traits::DatabaseLike>(
        statement: &Statement,
        scope: &mut BodyScope,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<bool, Error> {
        if !held_by_the_writer(statement, schema, options)? {
            return Ok(false);
        }
        if scope.tracks_found {
            scope.bind(Binding {
                name: FOUND.to_string(),
                value: BoundValue::Expr(Expr::Value(Value::Boolean(true).with_empty_span())),
            });
        }
        Ok(true)
    }
}

/// Whether `statement`, the query of a `PERFORM`, is PostgreSQL's
/// `pg_advisory_xact_lock` called alone with one key or two, and not a
/// function of that name the destination registers.
///
/// # Errors
///
/// Refuses a key that reads a relation or calls a function the schema
/// declares, which PostgreSQL computes before it takes the lock, raising
/// whatever they raise.
fn held_by_the_writer<DB: sql_traits::traits::DatabaseLike>(
    statement: &Statement,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let Statement::Query(query) = statement else { return Ok(false) };
    let expression = embedded::expression(query);
    let Expr::Function(call) = expression.as_ref() else { return Ok(false) };
    let names_the_lock = match call.name.0.as_slice() {
        [ObjectNamePart::Identifier(name)] => {
            fold(name) == "pg_advisory_xact_lock"
                && !options.declares_user_defined_function("pg_advisory_xact_lock")
        }
        [ObjectNamePart::Identifier(qualifier), ObjectNamePart::Identifier(name)] => {
            fold(qualifier) == "pg_catalog" && fold(name) == "pg_advisory_xact_lock"
        }
        _ => false,
    };
    if !names_the_lock
        || call.filter.is_some()
        || call.over.is_some()
        || !call.within_group.is_empty()
        || call.keep.is_some()
        || schema_helper(call, schema, options)?.is_some()
    {
        return Ok(false);
    }
    let FunctionArguments::List(list) = &call.args else { return Ok(false) };
    if list.duplicate_treatment.is_some()
        || !list.clauses.is_empty()
        || !matches!(list.args.len(), 1 | 2)
    {
        return Ok(false);
    }
    let keys = list.args.iter().map(|argument| {
        match argument {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(key)) => Some(key),
            _ => None,
        }
    });
    if keys.clone().any(|key| key.is_none()) {
        return Ok(false);
    }
    for key in keys.flatten() {
        if walk_relations(key, |_| ControlFlow::Break(())).is_break()
            || calls_declared_function(key, schema, options)?
        {
            return Err(Error::forward_refusal(format!(
                "pg_advisory_xact_lock() computes its key `{key}` by reading a relation or \
                 calling a function the schema declares. The lock translates to nothing, since \
                 the SQLite writer firing the trigger already excludes every other writer, and \
                 the key goes with it, so whatever computing it raises would be lost. Compute \
                 the key from the row and builtins."
            )));
        }
    }
    Ok(true)
}

/// Whether `key` calls a function the schema declares.
fn calls_declared_function<DB: sql_traits::traits::DatabaseLike>(
    key: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let flow = walk_expressions(key, |expr| {
        let Expr::Function(called) = expr else { return ControlFlow::Continue(()) };
        match schema_helper(called, schema, options) {
            Ok(None) => ControlFlow::Continue(()),
            Ok(Some(_)) => ControlFlow::Break(Ok(())),
            Err(error) => ControlFlow::Break(Err(error)),
        }
    });
    match flow {
        ControlFlow::Break(found) => found.map(|()| true),
        ControlFlow::Continue(()) => Ok(false),
    }
}
