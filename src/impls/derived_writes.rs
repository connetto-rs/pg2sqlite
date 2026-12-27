//! The writes the server derives, which a replica syncing its writes to it
//! marks under
//! [`Pg2SqliteOptions::with_server_derived_write_function`](crate::options::Pg2SqliteOptions::with_server_derived_write_function),
//! and the foreign key actions it leaves to the server there.
//!
//! Every reader works on the PostgreSQL source, so a body SQLite could not
//! run never stops the reading.

mod chain;
mod columns;
mod firing;
mod readers;
mod values;

use alloc::{borrow::Cow, collections::BTreeSet, rc::Rc};

pub(crate) use chain::Chains;
use columns::Columns;
pub(crate) use readers::reads_left_to_server;
use sql_traits::{
    structs::{ActingRole, DefinerReading, Deployment, UnconfinedRead, Unconfinement},
    traits::{ColumnLike, FunctionLike, PolicyLike, TableLike, TriggerLike},
};
use sqlparser::{
    ast::{
        ColumnDef, ColumnOption, CreateTable, CreateTrigger, Expr, ForeignKeyConstraint,
        FunctionSecurity, ObjectName, ReferentialAction, SelectItem, SetExpr, Statement,
        TriggerEvent, TriggerPeriod,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
};
use sqlparser_plpgsql::embedded::Block;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache,
        object_name::{last_ident_value_or_display, resolve_key_parent, resolve_translation_table},
        privileges::RoleTable,
        role_set::RoleSet,
        session_variable::{acting_role_and_deployment, first_served},
        translator_impls::{
            hidden_referenced_rows::runs_actions, off_replica::OffReplica, overlay,
            rls::hiding_policies, trigger_slots::TableKey, withheld::Withheld,
        },
        trigger_function::trigger_function,
        unlabelled_body::{signature, unlabelled_body},
    },
    options::{LeftOut, TableTrigger, TranslationContext},
    warnings::{TranslationWarning, WarningSink},
};

/// What a write does to a table, as a trigger's events name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Event {
    Insert,
    Update,
    Delete,
    Truncate,
}

impl Event {
    pub(crate) fn of(event: &TriggerEvent) -> Self {
        match event {
            TriggerEvent::Insert => Self::Insert,
            TriggerEvent::Update(_) => Self::Update,
            TriggerEvent::Delete => Self::Delete,
            TriggerEvent::Truncate => Self::Truncate,
        }
    }
}

/// Whether PostgreSQL provides `function` itself, which writes no row of the
/// schema's tables.
fn is_builtin<F: FunctionLike>(function: &F) -> bool {
    function.target_name().schema().is_some_and(|schema| {
        schema.eq_ignore_ascii_case("pg_catalog")
            || schema.eq_ignore_ascii_case("information_schema")
    })
}

/// A function body, parsed.
pub(crate) enum Body<'f> {
    PlPgSql(Block),
    Sql(Cow<'f, [Statement]>),
}

/// `function`'s own body, parsed.
///
/// # Errors
///
/// Refuses a body that does not parse, and one in a language other than SQL
/// and PL/pgSQL.
pub(crate) fn parsed_body<'f, DB: sql_traits::traits::DatabaseLike>(
    function: &'f DB::Function,
    schema: &'f DB,
) -> Result<Body<'f>, Error> {
    let unparsed = |error: &dyn core::fmt::Display| {
        Error::forward_refusal(format!(
            "the body of {}() does not parse, so whether it writes rows the server derives \
             cannot be read: {error}",
            function.name()
        ))
    };
    let language = function.language().map(str::to_ascii_lowercase);
    match language.as_deref() {
        Some("plpgsql") => {
            let Some(text) = function.body() else { return Ok(Body::Sql(Cow::Borrowed(&[]))) };
            unlabelled_body(&signature(function, schema), text, |error| unparsed(&error))
                .map(Body::PlPgSql)
        }
        None | Some("sql") => {
            if let Some(statements) = function.atomic_statements(schema)? {
                return Ok(Body::Sql(statements));
            }
            // A `RETURN <expression>` body holds no statement, and the calls
            // in it are read with the rest of the function's calls.
            let Some(text) = function.body() else { return Ok(Body::Sql(Cow::Borrowed(&[]))) };
            Parser::parse_sql(&PostgreSqlDialect {}, text)
                .map(|statements| Body::Sql(Cow::Owned(statements)))
                .map_err(|error| unparsed(&error))
        }
        Some(other) => {
            Err(Error::forward_refusal(format!(
                "{}() is written in {other}, so whether it writes rows the server derives cannot \
                 be read. Rewrite it in SQL or PL/pgSQL.",
                function.name()
            )))
        }
    }
}

/// The function the written `trigger` runs, its name resolved as PostgreSQL
/// resolves it on `CREATE TRIGGER`, or `None` when the schema does not hold
/// it.
///
/// # Errors
///
/// Fails as [`trigger_function`] does.
pub(crate) fn written_trigger_function<'s, DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &'s DB,
) -> Result<Option<&'s DB::Function>, Error> {
    let Some(exec_body) = &trigger.exec_body else { return Ok(None) };
    trigger_function(schema, &exec_body.func_desc.name)
}

/// A trigger's function with the chain of what it writes.
type FunctionChain<'s, DB> =
    (&'s <DB as sql_traits::traits::DatabaseLike>::Function, Rc<chain::Chain>);

/// The trigger function `function` with what it does, `None` when the
/// schema holds no function the trigger runs.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
fn trigger_chain<'s, DB: sql_traits::traits::DatabaseLike>(
    function: Option<&'s DB::Function>,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<FunctionChain<'s, DB>>, Error> {
    function.map(|function| Ok((function, chain::read(function, schema, options)?))).transpose()
}

/// The tables the derived regions of `triggers` write, folded, read through
/// every helper their functions call, or `None` when a chain cannot be read
/// and so may write any table. Each trigger comes with the function it runs
/// and the schema it was declared against, and an `INSTEAD OF` trigger
/// derives nothing.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
pub(crate) fn derived_targets<'t, T: TriggerLike + 't, DB: sql_traits::traits::DatabaseLike>(
    triggers: impl IntoIterator<Item = (&'t T, Option<&'t DB::Function>, &'t DB)>,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<BTreeSet<String>>, Error> {
    let mut written = BTreeSet::new();
    for (trigger, function, schema) in triggers {
        if matches!(trigger.timing(), Some(TriggerPeriod::InsteadOf)) {
            continue;
        }
        let Some((_, chain)) = trigger_chain(function, schema, options)? else { continue };
        if chain.unreadable.is_some() {
            return Ok(None);
        }
        written.extend(chain.written.iter().cloned());
    }
    Ok(Some(written))
}

/// The tables the trigger function `function` writes, folded, read through
/// every helper it calls, or `None` when the schema does not hold it or a
/// chain cannot be read and so may write any table.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
pub(crate) fn trigger_writes<DB: sql_traits::traits::DatabaseLike>(
    function: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<BTreeSet<String>>, Error> {
    let Some(function) = trigger_function(schema, function)? else { return Ok(None) };
    function_writes(function, schema, options)
}

/// The tables `function` writes, folded, read through every helper it calls,
/// or `None` when a chain cannot be read and so may write any table.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
pub(crate) fn function_writes<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<BTreeSet<String>>, Error> {
    let chain = chain::read(function, schema, options)?;
    Ok(chain.unreadable.is_none().then(|| chain.written.clone()))
}

/// The roles the replica leaves a trigger to the server for.
pub(crate) struct LeftToServer {
    pub(crate) roles: RoleSet,
    /// Why, naming the roles where the replica runs the trigger for others or
    /// leaves it for several reasons.
    pub(crate) reason: String,
}

/// The roles served the replica leaves `trigger` to the server for, as
/// [`definer_hidden_read`] answers for each, or `None` when it runs it for
/// all of them.
///
/// # Errors
///
/// Fails as [`definer_hidden_read`] does.
pub(crate) fn left_to_server<'s, DB: sql_traits::traits::DatabaseLike>(
    trigger: batch_cache::HeldTrigger<'s, DB>,
    function: impl FnOnce() -> Result<Option<&'s DB::Function>, Error>,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<LeftToServer>, Error> {
    let timing = match trigger {
        batch_cache::HeldTrigger::Written(trigger) => trigger.timing(),
        batch_cache::HeldTrigger::Stored(trigger) => trigger.timing(),
    };
    if matches!(timing, Some(TriggerPeriod::InsteadOf))
        || !schema.functions().any(|function| function.security_mode() == FunctionSecurity::Definer)
    {
        return Ok(None);
    }
    if first_served(schema, options)?.is_none() {
        return Ok(None);
    }
    let Some(run) = trigger_chain(function()?, schema, options)? else { return Ok(None) };
    if options.get_runtime_role_function().is_none() {
        let reason = definer_hidden_read(trigger, &run, schema, options)?;
        return Ok(reason.map(|reason| LeftToServer { roles: RoleSet::single(true), reason }));
    }
    let Some(deployment) = options.get_deployment() else { return Ok(None) };
    let mut roles = RoleSet::empty(deployment.acting_roles().count());
    let mut reasons: Vec<(String, Vec<&str>)> = Vec::new();
    for (position, role) in deployment.acting_roles().enumerate() {
        let acting = options.with_role_in_force(Some(role));
        let Some(reason) = definer_hidden_read(trigger, &run, schema, &acting)? else { continue };
        roles.insert(position);
        match reasons.iter_mut().find(|(known, _)| *known == reason) {
            Some((_, named)) => named.push(role),
            None => reasons.push((reason, vec![role])),
        }
    }
    let reason = match reasons.as_slice() {
        [] => return Ok(None),
        [(reason, _)] if roles.is_every() => reason.clone(),
        reasons => {
            reasons
                .iter()
                .map(|(reason, named)| {
                    format!("for the acting role '{}', {reason}", named.join("', '"))
                })
                .collect::<Vec<_>>()
                .join(", and ")
        }
    };
    Ok(Some(LeftToServer { roles, reason }))
}

/// Why the replica leaves `trigger`, whose function runs `chain`, to the
/// server for the role in force, or `None` when it keeps it: what a
/// statement its function chain runs finds decides a branch, a raise, an
/// assigned or returned value, `FOUND`, or a value written to a table the
/// acting role reads, and the statement
/// reads, as the owner of a `SECURITY DEFINER` function in the chain, a
/// table the replica leaves off, or a table the replica holds whose policies
/// may hide rows from the acting role, reaching rows those policies may
/// hide. The owner reads past those policies on the server, while the
/// replica holds only the rows the acting role reads, so the trigger would
/// judge the write on a partial copy. A read that only picks the rows a
/// write changes or inserts runs on the rows the replica holds, and the rows
/// the server writes besides arrive with the sync. Where the replica has no
/// such table at all, no statement naming it runs, so any read of one leaves
/// the trigger to the server.
///
/// Whether such a read reaches only rows the acting role reads is
/// [`TriggerLike::unconfined_definer_read`]'s answer for the whole chain
/// under [`DefinerReading::Refusal`], which knows what the trigger's `WHEN`,
/// the write policies of its events, the trigger table's foreign keys and
/// the deployment's set declarations hold of `NEW` and `OLD`. A read whose
/// rows can only add refusals counts only for the columns it reads, such as
/// an ancestor walk raising when it finds the written row, or a lock helper
/// whose value the trigger discards. On fewer rows it only misses refusals,
/// which the server makes at upload. The proof stops at the first read it
/// cannot confine, which the reason names, so a trigger is kept only when
/// every definer read the proof counts is confined. The answer is kept in
/// the batch cache, since the trigger follower translates a trigger again
/// against the same schema.
///
/// An `INSTEAD OF` trigger is kept, since its writes are the view's own and
/// the server applying them never fires it, and so is every trigger when no
/// acting role is named. A read under the trigger's `WHEN` or by an invoker
/// body sees what PostgreSQL shows the acting role.
///
/// # Errors
///
/// Fails as [`OffReplica::of`], [`hiding_policies`] and
/// [`TriggerLike::unconfined_definer_read`] do.
fn definer_hidden_read<'s, DB: sql_traits::traits::DatabaseLike>(
    trigger: batch_cache::HeldTrigger<'s, DB>,
    (function, chain): &(&'s DB::Function, Rc<chain::Chain>),
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    let Some((role, deployment)) = acting_role_and_deployment(schema, options)? else {
        return Ok(None);
    };
    if let Some(reason) = reads_off_replica(chain, schema, role, options)? {
        return Ok(Some(reason));
    }
    if !decides_on_hidden_rows(chain, schema, role, options)? {
        return Ok(None);
    }
    let address = batch_cache::address(schema);
    let named = options.role_in_force().unwrap_or_default();
    if let Some(kept) =
        options.batch_cache().borrow().unconfined_definer_reads.of(address, named, trigger)
    {
        return Ok(kept.clone());
    }
    let facts = match trigger {
        batch_cache::HeldTrigger::Written(trigger) => {
            crate::impls::written_trigger::written_facts(trigger, Some(*function), schema)
        }
        batch_cache::HeldTrigger::Stored(trigger) => trigger.facts(schema),
    };
    let deployment = declaring_destination_functions(deployment, schema, options);
    let unconfined = facts
        .unconfined_definer_read(
            schema,
            &deployment,
            ActingRole::Declared(role),
            DefinerReading::Refusal,
        )?
        .as_ref()
        .map(unconfined_reason);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(address) {
        cache.unconfined_definer_reads.keep(address, named, trigger, unconfined.clone());
    }
    Ok(unconfined)
}

/// `deployment` declaring that the functions of `schema` the destination
/// registers touch no table, by the names PostgreSQL stores.
fn declaring_destination_functions<'d, DB: sql_traits::traits::DatabaseLike>(
    deployment: &'d Deployment,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Cow<'d, Deployment> {
    let mut names = schema
        .functions()
        .map(FunctionLike::stored_name)
        .filter(|name| options.declares_user_defined_function(name))
        .peekable();
    if names.peek().is_none() {
        return Cow::Borrowed(deployment);
    }
    Cow::Owned(deployment.clone().with_functions_touching_no_table(names))
}

/// Whether what `read` finds decides an outcome for `role`, or a value
/// written to a table `role` receives rows of. The replica makes no other
/// write for it.
///
/// # Errors
///
/// Propagates a lookup failure.
fn settles<DB: sql_traits::traits::DatabaseLike>(
    read: &chain::Read,
    schema: &DB,
    role: &DB::Role,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if read.decides || !read.valued {
        return Ok(read.decides);
    }
    let chain::Emitted::WithTarget(target) = &read.emitted else { return Ok(true) };
    let Some(target) = schema.tables().find(|table| table.stored_table_name() == *target) else {
        return Ok(true);
    };
    Ok(RoleTable::in_batch(target, Some(role), schema, options)?.reads_any())
}

/// Whether the replica's trigger holds a statement making `read` of a table
/// the replica has none of, which SQLite refuses to run. A script serving
/// every acting role holds a table none of them reads as an empty one.
///
/// # Errors
///
/// Propagates a lookup failure.
fn names_missing_table<DB: sql_traits::traits::DatabaseLike>(
    read: &chain::Read,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    if options.get_runtime_role_function().is_some() {
        return Ok(false);
    }
    let target = match &read.emitted {
        chain::Emitted::Always => return Ok(true),
        chain::Emitted::Never => return Ok(false),
        chain::Emitted::WithTarget(target) => target,
    };
    let Some(target) = schema.tables().find(|table| table.stored_table_name() == *target) else {
        return Ok(true);
    };
    Ok(OffReplica::of_table(target, schema, options)?.is_none())
}

/// Why the replica leaves a trigger running `chain` to the server when a read
/// of it, made as the owner of a `SECURITY DEFINER` function, reads a table
/// the role in force reads no row of, and either [`settles`] an
/// outcome or a value, or
/// [names a table the replica has none of](names_missing_table).
///
/// # Errors
///
/// Propagates a lookup failure.
fn reads_off_replica<DB: sql_traits::traits::DatabaseLike>(
    chain: &chain::Chain,
    schema: &DB,
    role: &DB::Role,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    for read in &chain.reads {
        let Some(definer) = read.definer.and_then(|position| read.through.get(position)) else {
            continue;
        };
        let Some(table) = schema.tables().find(|table| table.stored_table_name() == read.relation)
        else {
            continue;
        };
        if RoleTable::in_batch(table, Some(role), schema, options)?.reads_any()
            || !(settles(read, schema, role, options)?
                || names_missing_table(read, schema, options)?)
        {
            continue;
        }
        let through: Vec<&str> = read.through.iter().map(String::as_str).collect();
        let reads = if read.decides { "decides on what it reads of" } else { "reads" };
        let held = if OffReplica::of_table(table, schema, options)?.is_some() {
            "the replica leaves off"
        } else {
            "the replica holds for other roles"
        };
        let table = table.table_name();
        return Ok(Some(format!(
            "{} {reads} {table} as the owner of SECURITY DEFINER {definer}(), while the acting \
             role reads no row of {table}, which {held}",
            called_through(&through)
        )));
    }
    Ok(None)
}

/// The innermost of the functions `through`, the trigger's own first, named
/// with the functions calling it.
fn called_through(through: &[&str]) -> String {
    let reader = through.last().copied().unwrap_or_default();
    let callers: Vec<String> =
        through.iter().rev().skip(1).map(|name| format!("{name}()")).collect();
    if callers.is_empty() {
        format!("{reader}()")
    } else {
        format!("{reader}(), called through {},", callers.join(", "))
    }
}

/// Whether a read of `chain` that [`settles`] an outcome or a value
/// for `role`, made as the owner of a `SECURITY DEFINER` function, reads a
/// table the replica holds whose policies may hide rows from the acting role.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] and [`hiding_policies`] do.
fn decides_on_hidden_rows<DB: sql_traits::traits::DatabaseLike>(
    chain: &chain::Chain,
    schema: &DB,
    role: &DB::Role,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    for read in chain.reads.iter().filter(|read| read.definer.is_some()) {
        let Some(table) = schema.tables().find(|table| table.stored_table_name() == read.relation)
        else {
            continue;
        };
        if OffReplica::of_table(table, schema, options)?.is_none()
            && hiding_policies(table, schema, options)?.is_some()
            && settles(read, schema, role, options)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Why `read`, made as the owner of a `SECURITY DEFINER` function, may reach
/// rows the replica does not hold: the policy no fact the read rests on
/// implies, the column the acting role may not select, or a read the proof
/// cannot follow.
fn unconfined_reason<DB: sql_traits::traits::DatabaseLike>(
    read: &UnconfinedRead<'_, DB>,
) -> String {
    let through = read.through();
    let names: Vec<&str> = through.iter().map(|function| function.name()).collect();
    let reader = names.last().copied().unwrap_or_default();
    let definer = through
        .iter()
        .rev()
        .find(|function| function.security_mode() == FunctionSecurity::Definer)
        .map_or(reader, |function| function.name());
    let table = read.table().map_or("a table", TableLike::table_name);
    let statement =
        read.statement().map_or_else(String::new, |statement| format!(" in `{statement}`,"));
    let unconfined = match read.reason() {
        Unconfinement::Restrictive(policy) => {
            format!("no fact the read rests on implies the restrictive policy {}", policy.name())
        }
        Unconfinement::Permissive(policies) if policies.is_empty() => {
            format!("no policy lets the acting role read a row of {table}")
        }
        Unconfinement::Permissive(policies) => {
            let names: Vec<&str> = policies.iter().map(|policy| policy.name()).collect();
            format!("no fact the read rests on implies {}", names.join(" or "))
        }
        Unconfinement::HiddenColumn(column) => {
            format!("the acting role may not select its column {}", column.column_name())
        }
        Unconfinement::Unfollowed => {
            "whether the read reaches only rows the acting role reads cannot be followed".to_owned()
        }
    };
    format!(
        "{} reads {table} as the owner of SECURITY DEFINER {definer}(), past \
         row-level security,{statement} and {unconfined}, while the replica holds only the rows \
         the acting role reads",
        called_through(&names)
    )
}

/// The warning for `trigger`, which the replica leaves to the server for
/// `reason`.
pub(crate) fn trigger_left_to_server(
    trigger: &CreateTrigger,
    reason: String,
) -> TranslationWarning {
    TranslationWarning::LeftToServer {
        construct: "TRIGGER".to_owned(),
        name: last_ident_value_or_display(&trigger.name),
        table: last_ident_value_or_display(&trigger.table_name),
        reason,
    }
}

/// One `BEFORE` row trigger assigning fields of `NEW`, with the fields its
/// own function assigns.
pub(crate) struct Filler<'t> {
    trigger: &'t TableTrigger,
    fields: Columns,
}

impl Filler<'_> {
    /// The trigger's name as written.
    pub(crate) fn trigger(&self) -> &str {
        &self.trigger.name
    }

    /// The events the trigger fires on.
    pub(crate) fn events(&self) -> &[TriggerEvent] {
        &self.trigger.events
    }

    /// The trigger's `WHEN` condition as written.
    pub(crate) fn condition(&self) -> Option<&Expr> {
        self.trigger.condition.as_ref()
    }

    /// Whether the trigger may assign `column`, folded.
    pub(crate) fn fills(&self, column: &str) -> bool {
        self.fields.contains(column)
    }

    /// Whether the trigger fires on `INSERT` and may assign `column`, folded.
    pub(crate) fn fills_on_insert(&self, column: &str) -> bool {
        self.events().contains(&TriggerEvent::Insert) && self.fills(column)
    }
}

/// The `BEFORE` row triggers the batch leaves on `table` that the replica
/// leaves to the server and that assign fields of `NEW`, each with the fields
/// its own function assigns.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
pub(crate) fn server_filled<'o, DB: sql_traits::traits::DatabaseLike>(
    table: &CreateTable,
    schema: &DB,
    options: &'o TranslationContext<'_, DB>,
) -> Result<Vec<Filler<'o>>, Error> {
    fillers(&TableKey::from(table), schema, options, true)
}

/// The `BEFORE` row triggers the batch leaves on `table` that the replica
/// runs and that assign fields of `NEW`, each with the fields its own
/// function assigns.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
pub(crate) fn replica_filled<'o, DB: sql_traits::traits::DatabaseLike>(
    table: &CreateTable,
    schema: &DB,
    options: &'o TranslationContext<'_, DB>,
) -> Result<Vec<Filler<'o>>, Error> {
    fillers(&TableKey::from(table), schema, options, false)
}

/// The `BEFORE` row triggers the batch leaves on the table `key` names that
/// assign fields of `NEW`, those the replica leaves to the server when
/// `left_out` and those it runs otherwise, for the role in force. One the
/// acting role never fires is neither.
///
/// # Errors
///
/// Fails as [`chain::read`] does.
pub(crate) fn fillers<'o, DB: sql_traits::traits::DatabaseLike>(
    key: &TableKey,
    schema: &DB,
    options: &'o TranslationContext<'_, DB>,
    left_out: bool,
) -> Result<Vec<Filler<'o>>, Error> {
    let mut filled = Vec::new();
    for trigger in options.batch_triggers() {
        let writes_row = trigger
            .events
            .iter()
            .any(|event| matches!(event, TriggerEvent::Insert | TriggerEvent::Update(_)));
        if trigger.table != *key
            || trigger.period != Some(TriggerPeriod::Before)
            || !trigger.row_level
            || !writes_row
            || options.left_out_trigger(&trigger.name, &trigger.table, &trigger.folded_name)
                == Some(LeftOut::Unfired)
            || options.leaves_to_server_in_force(&trigger.name) != left_out
        {
            continue;
        }
        let Some(function) = trigger.function.as_ref() else { continue };
        let Some(function) = trigger_function(schema, function)? else { continue };
        let fields = chain::read(function, schema, options)?.assigned.clone();
        if !fields.is_empty() {
            filled.push(Filler { trigger, fields });
        }
    }
    Ok(filled)
}

/// What a row trigger does that another trigger firing on the same write can
/// see, or can change under it, read through every helper its function
/// calls.
pub(crate) struct Footprint {
    /// The fields of `NEW` the function and the trigger's `WHEN` read.
    new: Columns,
    /// Whether the function may write a table, which a call it cannot read
    /// counts as.
    writes: bool,
    /// Whether the function reads a table.
    reads: bool,
}

impl Footprint {
    /// The footprint of a function that cannot be read, every field read and
    /// every table written and read.
    const fn unread() -> Self {
        Self { new: Columns::Row, writes: true, reads: true }
    }

    /// What `trigger`, running `function`, does, every field read, every
    /// table written and read when the schema does not hold its function.
    ///
    /// # Errors
    ///
    /// Fails as [`chain::read`] does.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        trigger: &impl TriggerLike,
        function: Option<&DB::Function>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        // Translation refuses a trigger whose function the schema lacks first.
        let Some(function) = function else { return Ok(Self::unread()) };
        let chain = chain::read(function, schema, options)?;
        let mut new = chain.new.clone();
        if let Some(condition) = trigger.condition() {
            chain::record_reads(condition, &mut Columns::none(), &mut new);
        }
        Ok(Self {
            new,
            writes: chain.writes || chain.unreadable.is_some(),
            reads: !chain.reads.is_empty(),
        })
    }

    /// Whether the trigger reads the field `column`, folded, of `NEW`.
    pub(crate) fn reads_new(&self, column: &str) -> bool {
        self.new.contains(column)
    }

    /// Whether the trigger may write a table.
    pub(crate) const fn writes(&self) -> bool {
        self.writes
    }

    /// Whether the trigger reads a table.
    pub(crate) const fn reads(&self) -> bool {
        self.reads
    }
}

fn action_writes_rows(action: Option<ReferentialAction>) -> Option<ReferentialAction> {
    action.filter(|action| {
        matches!(
            action,
            ReferentialAction::Cascade | ReferentialAction::SetNull | ReferentialAction::SetDefault
        )
    })
}

/// Reports and answers `true` when the replica leaves out a key referencing
/// `target`, declared on `table` over `columns` and named `name`: every
/// key under
/// [`Pg2SqliteOptions::with_foreign_keys_omitted`](crate::options::Pg2SqliteOptions::with_foreign_keys_omitted),
/// one joining a table that keeps an overlay, and one referencing a column
/// the acting role cannot read, which the replica holds as NULL in every row
/// the server sends. A key into a table left off the replica answers `false`,
/// since it leaves with that table unreported.
///
/// The key goes whole, with its actions.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] does.
pub(crate) fn foreign_key_left_to_server<'name, DB: sql_traits::traits::DatabaseLike>(
    target: &ObjectName,
    referenced: impl Iterator<Item = (&'name str, bool)>,
    (name, columns): (Option<&str>, impl Iterator<Item = &'name str>),
    table: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<bool, Error> {
    let reason = match reason_left_to_server(options) {
        Some(reason) => reason,
        None if overlay::names_overlaid_table(schema, table, options)?
            || resolve_key_parent(schema, target)?
                .is_some_and(|parent| overlay::is_overlaid(parent, options)) =>
        {
            "it joins a table whose server-derived rows each connection keeps in its own \
             overlay, where SQLite cannot check a key across the merged rows"
                .to_owned()
        }
        None => {
            let withheld = Withheld::referenced_by(target, referenced, schema, options)?;
            if withheld.is_empty() {
                return Ok(false);
            }
            let columns: Vec<&str> = withheld.iter().map(|column| column.value.as_str()).collect();
            format!(
                "it references {} of {}, which the acting role cannot read and the replica holds \
                 as NULL",
                columns.join(", "),
                last_ident_value_or_display(target)
            )
        }
    };
    if OffReplica::referenced_by(target, schema, options)?.is_some() {
        return Ok(false);
    }
    let name = key_name(target, name, columns);
    emit(TranslationWarning::LeftToServer {
        construct: "FOREIGN KEY".to_owned(),
        name,
        table: last_ident_value_or_display(table),
        reason,
    });
    Ok(true)
}

/// Reports and answers `true` when the replica runs the actions writing rows
/// of `key`, which `ALTER TABLE` adds to `table`, as triggers marking the
/// writes the server derives, and leaves its referencing check to the server,
/// since SQLite adds no foreign key to a table it already created.
///
/// # Errors
///
/// Fails as [`runs_actions`] does.
pub(crate) fn added_key_check_left_to_server<DB: sql_traits::traits::DatabaseLike>(
    key: &ForeignKeyConstraint,
    table: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<bool, Error> {
    if options.get_server_derived_write_function().is_none() {
        return Ok(false);
    }
    let Some(child) = resolve_translation_table(schema, table)? else { return Ok(false) };
    if !runs_actions(
        child,
        &key.foreign_table,
        [
            key.on_delete.unwrap_or(ReferentialAction::NoAction),
            key.on_update.unwrap_or(ReferentialAction::NoAction),
        ],
        key.columns.iter().cloned(),
        key.referred_columns
            .iter()
            .map(|column| (column.value.as_str(), column.quote_style.is_some())),
        schema,
        options,
    )? {
        return Ok(false);
    }
    emit(TranslationWarning::LeftToServer {
        construct: "FOREIGN KEY".to_owned(),
        name: key_name(
            &key.foreign_table,
            key.name.as_ref().map(|name| name.value.as_str()),
            key.columns.iter().map(|column| column.value.as_str()),
        ),
        table: last_ident_value_or_display(table),
        reason: "SQLite adds no foreign key to a table it already created, so the server checks \
                 the rows referencing it, and the replica runs its actions writing rows as \
                 triggers"
            .to_owned(),
    });
    Ok(true)
}

/// The name a key referencing `target`, declared over `columns` and named
/// `name` where the declaration names it, carries in a report: its own, or else
/// its columns and the table it references, as `(org, member) REFERENCES
/// memberships`.
fn key_name<'name>(
    target: &ObjectName,
    name: Option<&str>,
    columns: impl Iterator<Item = &'name str>,
) -> String {
    name.map_or_else(
        || {
            let columns: Vec<&str> = columns.collect();
            format!("({}) REFERENCES {}", columns.join(", "), last_ident_value_or_display(target))
        },
        str::to_owned,
    )
}

/// Why the replica leaves every key to the server, or `None` when it keeps
/// them.
fn reason_left_to_server<DB: sql_traits::traits::DatabaseLike>(
    options: &TranslationContext<'_, DB>,
) -> Option<String> {
    options.is_foreign_keys_omitted().then(|| {
        "the replica holds a partial copy of the rows, so the server checks every foreign key \
         and runs its actions when it applies the upload"
            .to_owned()
    })
}

/// `column` without the `REFERENCES` options the replica leaves to the
/// server, or `None` when it leaves out none of them.
///
/// # Errors
///
/// Fails as [`foreign_key_left_to_server`] does.
pub(crate) fn column_without_keys_left_to_server<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    table: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<ColumnDef>, Error> {
    let mut kept: Option<Vec<_>> = None;
    for (index, option) in column.options.iter().enumerate() {
        if let ColumnOption::ForeignKey(key) = &option.option
            && foreign_key_left_to_server(
                &key.foreign_table,
                key.referred_columns
                    .iter()
                    .map(|column| (column.value.as_str(), column.quote_style.is_some())),
                (
                    option.name.as_ref().or(key.name.as_ref()).map(|name| name.value.as_str()),
                    core::iter::once(column.name.value.as_str()),
                ),
                table,
                schema,
                options,
                emit,
            )?
        {
            kept.get_or_insert_with(|| column.options[..index].to_vec());
        } else if let Some(kept) = &mut kept {
            kept.push(option.clone());
        }
    }
    Ok(kept.map(|options| {
        ColumnDef { name: column.name.clone(), data_type: column.data_type.clone(), options }
    }))
}

/// `statements`, a trigger body, with each run of consecutive statements
/// writing rows between `SELECT function(1)` and `SELECT function(-1)`.
pub(crate) fn marked<DB: sql_traits::traits::DatabaseLike>(
    statements: Vec<Statement>,
    function: &str,
    options: &TranslationContext<'_, DB>,
) -> Vec<Statement> {
    let mut marked = Vec::with_capacity(statements.len() + 2);
    let mut open = false;
    for statement in statements {
        let writes =
            matches!(statement, Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_))
                && !super::translator_impls::body_storage::is_internal_write(&statement, options);
        if writes != open {
            marked.push(mark(function, if writes { 1 } else { -1 }));
            open = writes;
        }
        marked.push(statement);
    }
    if open {
        marked.push(mark(function, -1));
    }
    marked
}

/// `SELECT function(step)`.
fn mark(function: &str, step: i64) -> Statement {
    crate::impls::ast_builder::select_expression_statement(
        crate::impls::function_helpers::simple_function_expr(
            function,
            vec![crate::impls::function_helpers::integer_literal(step)],
            None,
        ),
        None,
    )
}

/// Whether `closing` ends a run of writes [`marked`] put between calls and
/// `opening` begins another under the same function.
pub(crate) fn reopens(closing: &Statement, opening: &Statement) -> bool {
    let Statement::Query(query) = opening else { return false };
    let SetExpr::Select(select) = query.body.as_ref() else { return false };
    let [SelectItem::UnnamedExpr(Expr::Function(call))] = select.projection.as_slice() else {
        return false;
    };
    let function = crate::impls::object_name::last_ident_value_or_display(&call.name);
    *opening == mark(&function, 1) && *closing == mark(&function, -1)
}
