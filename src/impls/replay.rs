//! Whether an expression may be written into more than one output position.
//!
//! Several lowerings name an operand twice: a guard plus a body, a sign test
//! plus a length, a prefix plus a suffix. PostgreSQL evaluates the operand
//! once, so the copies agree only while the operand answers the same value
//! every time it runs. A `random()`, a UUID call or a function this crate
//! cannot identify breaks that, and the emitted SQL then answers from a draw
//! PostgreSQL never made.

use core::ops::ControlFlow;

use sql_traits::{
    traits::FunctionLike,
    utils::walk::{Walk, walk},
};
use sqlparser::ast::{
    Expr, Function, FunctionBehavior, InTarget, ObjectName, Query, SetExpr, TableFactor, Visitor,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::last_ident, session_variable, sqlite_functions::classify,
        translator_impls::sql_helper::declared_helper,
    },
    options::TranslationContext,
    prelude::Pg2SqliteOptions,
};

/// The calls that answer a different value each time they run.
///
/// Sorted, and searched rather than matched. A clock function is absent on
/// purpose: `now()` and `current_timestamp` are fixed for the whole statement
/// in both engines, so naming one twice reads the same value twice.
/// `clock_timestamp` and `timeofday` are the two PostgreSQL spellings that
/// are not, and the sequence functions move a counter on every call.
const VOLATILE: &[&str] = &[
    "clock_timestamp",
    "currval",
    "gen_random_bytes",
    "gen_random_uuid",
    "lastval",
    "nextval",
    "pg_backend_pid",
    "random",
    "random_bytes",
    "random_normal",
    "randomblob",
    "setval",
    "statement_timestamp",
    "timeofday",
    "txid_current",
    "uuid_generate_v1",
    "uuid_generate_v4",
    "uuid_generate_v7",
    "uuidv4",
    "uuidv7",
];

/// Whether a built-in or configured function can change between calls.
pub(crate) fn is_volatile_call<DB: sql_traits::traits::DatabaseLike>(
    name: &str,
    options: &TranslationContext<'_, DB>,
) -> bool {
    VOLATILE.binary_search(&name).is_ok()
        || options
            .get_uuid_function_name()
            .is_some_and(|name_v4| name.eq_ignore_ascii_case(name_v4))
        || options
            .get_uuid_v7_function_name()
            .is_some_and(|name_v7| name.eq_ignore_ascii_case(name_v7))
        || options.declares_user_defined_function(name)
}

/// True when evaluating `expr` a second time must answer what the first
/// evaluation answered.
///
/// Columns, literals and the operators over them replay; a call replays only
/// when this crate can name the function and knows it is not volatile, since
/// a function it cannot name may be anything the caller defined. A subquery
/// that reads a relation never replays: it may read rows another copy of the
/// same statement has already changed. One that reads none, a select over
/// derived tables, a JSON document or no source at all, replays when what it
/// evaluates does.
pub(crate) fn is_replayable<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    options: &TranslationContext<'_, DB>,
) -> bool {
    let mut check = ReplayCheck { options, replayable: true };
    let _: ControlFlow<()> = walk(expr, &mut check);
    check.replayable
}

/// True when every call `node` makes answers what it answered the first
/// time, the relations it reads aside, so reading it again in the same
/// statement reads the same rows wherever the relations it reads do.
pub(crate) fn calls_replay<DB: sql_traits::traits::DatabaseLike>(
    node: &impl Walk,
    options: &TranslationContext<'_, DB>,
) -> bool {
    let mut check = CallCheck { check: ReplayCheck { options, replayable: true } };
    let _: ControlFlow<()> = walk(node, &mut check);
    check.check.replayable
}

/// Refuses a lowering that would name `operand` in more than one output
/// position.
pub(crate) fn reject_duplicated_operand(construct: &str, operand: &Expr) -> Error {
    Error::forward_refusal(format!(
        "{construct} has no SQLite form that reads {operand} once: the emitted expression names \
         it in more than one place, and this operand may answer a different value on each \
         evaluation, so the copies would disagree where PostgreSQL evaluates it once. Read the \
         value into a column or a variable first and name that, or compute {construct} in the \
         application."
    ))
}

struct ReplayCheck<'a, 'o, DB: sql_traits::traits::DatabaseLike> {
    options: &'a TranslationContext<'o, DB>,
    replayable: bool,
}

impl<DB: sql_traits::traits::DatabaseLike> ReplayCheck<'_, '_, DB> {
    /// True when the call names a function this crate knows and knows to be
    /// deterministic.
    ///
    /// A reading of the session counts, a role keyword, the selected role, a
    /// mapped setting under either of its names and a server setting the
    /// replica answers, ahead of the name inventories. A role and a server
    /// setting are literals once translated, and `current_setting` is STABLE
    /// in PostgreSQL, and row level security already reads the function the
    /// mapping names once per row, so a host whose function answered
    /// differently per call would already have an incoherent replica. A
    /// `current_setting` no mapping pairs stays unknown.
    fn call_replays(&self, function: &Function) -> bool {
        let Some(name) = last_ident(&function.name) else {
            return false;
        };
        let name = name.value.to_ascii_lowercase();
        let session = session_variable::session_read_of_function(function).is_some_and(|read| {
            match read {
                session_variable::SessionRead::Setting(setting) => {
                    self.options.find_session_variable(&setting).is_some()
                }
                session_variable::SessionRead::ServerSetting(setting) => {
                    session_variable::server_setting_answer(&setting).is_some()
                }
                session_variable::SessionRead::ActingRole(_)
                | session_variable::SessionRead::SelectedRole
                | session_variable::SessionRead::LoginRole => true,
            }
        });
        if session
            || session_variable::mapping_for_function(&name, self.options).is_some()
            || self
                .options
                .get_runtime_role_function()
                .is_some_and(|role| role.eq_ignore_ascii_case(&name))
        {
            return true;
        }
        if is_volatile_call(&name, self.options) {
            return false;
        }
        if let Some(schema) = self.options.written_schema()
            && let Ok(Some(helper)) = declared_helper(function, schema, self.options)
        {
            return helper.volatility() == FunctionBehavior::Immutable;
        }
        is_configured_pure_function(&name, self.options) || classify(&name).is_known()
    }
}

/// Whether `name` is a function the options name whose answer depends on its
/// arguments alone, the case folds, the regex match and the `jsonb` readings.
fn is_configured_pure_function(name: &str, options: &Pg2SqliteOptions) -> bool {
    let folds = options
        .get_case_fold_functions()
        .map(|functions| [functions.lower.as_str(), functions.upper.as_str()]);
    let documents = options
        .get_jsonb_functions()
        .map(|functions| [functions.canonical.as_str(), functions.text.as_str()]);
    let matches = options.get_regex_functions().map(|functions| functions.matches.as_str());
    folds
        .into_iter()
        .chain(documents)
        .flatten()
        .chain(matches)
        .any(|configured| configured.eq_ignore_ascii_case(name))
}

impl<DB: sql_traits::traits::DatabaseLike> Visitor for ReplayCheck<'_, '_, DB> {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        let replays = match expr {
            Expr::Function(function) => self.call_replays(function),
            Expr::Subquery(query)
            | Expr::Exists { subquery: query, .. }
            | Expr::In { target: InTarget::Subquery(query), .. } => reads_no_relation(query),
            _ => true,
        };
        if replays {
            ControlFlow::Continue(())
        } else {
            self.replayable = false;
            ControlFlow::Break(())
        }
    }
}

struct CallCheck<'a, 'o, DB: sql_traits::traits::DatabaseLike> {
    check: ReplayCheck<'a, 'o, DB>,
}

impl<DB: sql_traits::traits::DatabaseLike> CallCheck<'_, '_, DB> {
    fn found(&mut self, replays: bool) -> ControlFlow<()> {
        if replays {
            ControlFlow::Continue(())
        } else {
            self.check.replayable = false;
            ControlFlow::Break(())
        }
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Visitor for CallCheck<'_, '_, DB> {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        let replays = !matches!(
            factor,
            TableFactor::Table { args: Some(_), .. }
                | TableFactor::Function { .. }
                | TableFactor::TableFunction { .. }
        );
        self.found(replays)
    }

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        let replays = match expr {
            Expr::Function(function) => self.check.call_replays(function),
            _ => true,
        };
        self.found(replays)
    }
}

/// Whether `query` reads no relation: it has no `WITH`, and every source of
/// every select is a derived table that reads none or a walk over a JSON
/// document, or there is no source.
fn reads_no_relation(query: &Query) -> bool {
    query.with.is_none() && body_reads_no_relation(&query.body)
}

/// Whether `name` is a table function listing the elements of the document it
/// is passed.
fn is_json_walk(name: &ObjectName) -> bool {
    last_ident(name).is_some_and(|name| {
        ["json_each", "json_tree"].iter().any(|walk| name.value.eq_ignore_ascii_case(walk))
    })
}

/// [`reads_no_relation`] for a query body.
fn body_reads_no_relation(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => {
            select.from.iter().all(|source| {
                source.joins.is_empty()
                    && match &source.relation {
                        TableFactor::Derived { subquery, .. } => reads_no_relation(subquery),
                        TableFactor::Table { name, args: Some(_), .. } => is_json_walk(name),
                        _ => false,
                    }
            })
        }
        SetExpr::Query(query) => reads_no_relation(query),
        SetExpr::Values(_) => true,
        SetExpr::SetOperation { left, right, .. } => {
            body_reads_no_relation(left) && body_reads_no_relation(right)
        }
        _ => false,
    }
}
