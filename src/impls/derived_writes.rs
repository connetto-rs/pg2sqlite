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

use alloc::{borrow::Cow, collections::BTreeSet};

use columns::Columns;
pub(crate) use firing::FiringTrigger;
pub(crate) use readers::reads_left_to_server;
use sql_traits::{
    structs::{ActingRole, DefinerReading, ParserDB, UnconfinedRead, Unconfinement},
    traits::{
        ColumnLike, DatabaseLike, ForeignKeyLike, FunctionLike, PolicyLike, TableIndexLike,
        TableLike, TriggerLike,
    },
};
use sqlparser::{
    ast::{
        ColumnDef, ColumnOption, CreateFunction, CreateTable, CreateTrigger, DeferrableInitial,
        Expr, ForeignKeyConstraint, FunctionSecurity, Ident, ObjectName, ReferentialAction,
        Statement, TriggerEvent, TriggerPeriod,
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
        object_name::{COLUMN_LOOKUP_CASE, last_ident_value_or_display, resolve_translation_table},
        session_variable::acting_role_and_deployment,
        translator_impls::{
            off_replica::OffReplica, overlay, rls::hiding_policies, trigger_slots::TableKey,
            withheld::Withheld,
        },
        unlabelled_body::unlabelled_body,
    },
    options::{TableTrigger, TranslationContext},
    traits::schema::trigger_function,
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
fn is_builtin(function: &CreateFunction) -> bool {
    function.target_name().schema().is_some_and(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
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
pub(crate) fn parsed_body<'f>(
    function: &'f CreateFunction,
    schema: &'f ParserDB,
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
            unlabelled_body(function, text, |error| unparsed(&error)).map(Body::PlPgSql)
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

/// The function `trigger` runs and what it does, or `None` when the schema
/// does not hold the function.
///
/// # Errors
///
/// Fails as [`chain::Walker::read`] does.
fn trigger_chain<'s>(
    trigger: &CreateTrigger,
    schema: &'s ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<(&'s CreateFunction, chain::Chain)>, Error> {
    let Some(exec_body) = &trigger.exec_body else { return Ok(None) };
    let Some(function) = trigger_function(schema, &exec_body.func_desc.name)? else {
        return Ok(None);
    };
    Ok(Some((function, chain::Walker::read(function, schema, options)?)))
}

/// The tables the derived regions of `triggers` write, folded, read through
/// every helper their functions call, or `None` when a chain cannot be read
/// and so may write any table. Each trigger comes with the schema it was
/// declared against, and an `INSTEAD OF` trigger derives nothing.
///
/// # Errors
///
/// Fails as [`chain::Walker::read`] does.
pub(crate) fn derived_targets<'t>(
    triggers: impl IntoIterator<Item = (&'t CreateTrigger, &'t ParserDB)>,
    options: &TranslationContext<'_>,
) -> Result<Option<BTreeSet<String>>, Error> {
    let mut written = BTreeSet::new();
    for (trigger, schema) in triggers {
        if matches!(trigger.period, Some(TriggerPeriod::InsteadOf)) {
            continue;
        }
        let Some((_, chain)) = trigger_chain(trigger, schema, options)? else { continue };
        if chain.unreadable.is_some() {
            return Ok(None);
        }
        written.extend(chain.written);
    }
    Ok(Some(written))
}

/// The tables the trigger function `function` writes, folded, read through
/// every helper it calls, or `None` when the schema does not hold it or a
/// chain cannot be read and so may write any table.
///
/// # Errors
///
/// Fails as [`chain::Walker::read`] does.
pub(crate) fn trigger_writes(
    function: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<BTreeSet<String>>, Error> {
    let Some(function) = trigger_function(schema, function)? else { return Ok(None) };
    let chain = chain::Walker::read(function, schema, options)?;
    Ok(chain.unreadable.is_none().then_some(chain.written))
}

/// Why the replica leaves `trigger` to the server, or `None` when it keeps
/// it: what a statement its function chain runs finds decides a branch, a
/// raise, an assigned or returned value, or `FOUND`, and the statement
/// reads, as the owner of a `SECURITY DEFINER` function in the chain, a
/// table the replica leaves off, or a table the replica holds whose policies
/// may hide rows from the acting role, reaching rows those policies may
/// hide. The owner reads past those policies on the server, while the
/// replica holds only the rows the acting role reads, so the trigger would
/// judge the write on a partial copy. A read that only picks the rows a
/// write changes or inserts runs on the rows the replica holds, and the rows
/// the server writes besides arrive with the sync.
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
/// Fails as [`chain::Walker::read`], [`OffReplica::of`], [`hiding_policies`]
/// and [`TriggerLike::unconfined_definer_read`] do.
pub(crate) fn definer_hidden_read(
    trigger: &CreateTrigger,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<String>, Error> {
    if matches!(trigger.period, Some(TriggerPeriod::InsteadOf))
        || !schema.functions().any(|function| function.security_mode() == FunctionSecurity::Definer)
    {
        return Ok(None);
    }
    let Some((role, deployment)) = acting_role_and_deployment(schema, options)? else {
        return Ok(None);
    };
    let Some((_, chain)) = trigger_chain(trigger, schema, options)? else { return Ok(None) };
    if let Some(reason) = decides_off_replica(&chain, schema, options)? {
        return Ok(Some(reason));
    }
    if !decides_on_hidden_rows(&chain, schema, options)? {
        return Ok(None);
    }
    let address = batch_cache::address(schema);
    if let Some(kept) = options.batch_cache().borrow().unconfined_definer_reads.of(address, trigger)
    {
        return Ok(kept.clone());
    }
    let unconfined = trigger
        .unconfined_definer_read(
            schema,
            deployment,
            ActingRole::Declared(role),
            DefinerReading::Refusal,
        )?
        .as_ref()
        .map(unconfined_reason);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(address) {
        cache.unconfined_definer_reads.keep(address, trigger, unconfined.clone());
    }
    Ok(unconfined)
}

/// Why the replica leaves a trigger running `chain` to the server when a
/// deciding read of it, made as the owner of a `SECURITY DEFINER` function,
/// reads a table left off the replica, which holds none of its rows.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] does.
fn decides_off_replica(
    chain: &chain::Chain,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<String>, Error> {
    for read in chain.reads.iter().filter(|read| read.decides) {
        let Some(definer) = read.definer.and_then(|position| read.through.get(position)) else {
            continue;
        };
        let Some(table) = schema.tables().find(|table| table.stored_table_name() == read.relation)
        else {
            continue;
        };
        if OffReplica::of(&table.name, schema, options)?.is_none() {
            continue;
        }
        let through: Vec<&str> = read.through.iter().map(String::as_str).collect();
        let table = table.table_name();
        return Ok(Some(format!(
            "{} decides on what it reads of {table} as the owner of SECURITY DEFINER {definer}(), \
             while the acting role reads no row of {table}, which the replica leaves off",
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

/// Whether a deciding read of `chain`, made as the owner of a `SECURITY
/// DEFINER` function, reads a table the replica holds whose policies may
/// hide rows from the acting role.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] and [`hiding_policies`] do.
fn decides_on_hidden_rows(
    chain: &chain::Chain,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<bool, Error> {
    for read in chain.reads.iter().filter(|read| read.decides && read.definer.is_some()) {
        let Some(table) = schema.tables().find(|table| table.stored_table_name() == read.relation)
        else {
            continue;
        };
        if OffReplica::of(&table.name, schema, options)?.is_none()
            && hiding_policies(table, schema, options)?.is_some()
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
fn unconfined_reason(read: &UnconfinedRead<'_, ParserDB>) -> String {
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

/// The fields of `NEW` one `BEFORE` row trigger the replica leaves to the
/// server assigns, which only the server fills.
pub(crate) struct ServerFilled<'t> {
    trigger: &'t TableTrigger,
    fields: Columns,
}

impl ServerFilled<'_> {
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
/// Fails as [`chain::Walker::read`] does.
pub(crate) fn server_filled<'o>(
    table: &CreateTable,
    schema: &ParserDB,
    options: &'o TranslationContext<'_>,
) -> Result<Vec<ServerFilled<'o>>, Error> {
    let key = TableKey::from(table);
    let mut filled = Vec::new();
    for trigger in options.batch_triggers() {
        let writes_row = trigger
            .events
            .iter()
            .any(|event| matches!(event, TriggerEvent::Insert | TriggerEvent::Update(_)));
        if trigger.table != key
            || trigger.period != Some(TriggerPeriod::Before)
            || !trigger.row_level
            || !writes_row
            || !options.is_left_out_trigger_name(&trigger.name)
        {
            continue;
        }
        let Some(function) = trigger.function.as_ref() else { continue };
        let Some(function) = trigger_function(schema, function)? else { continue };
        let fields = chain::Walker::read(function, schema, options)?.assigned;
        if !fields.is_empty() {
            filled.push(ServerFilled { trigger, fields });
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

    /// What `trigger` does, every field read, every table written and read
    /// when the schema does not hold its function.
    ///
    /// # Errors
    ///
    /// Fails as [`chain::Walker::read`] does.
    pub(crate) fn of(
        trigger: &CreateTrigger,
        schema: &ParserDB,
        options: &TranslationContext<'_>,
    ) -> Result<Self, Error> {
        let function = trigger
            .exec_body
            .as_ref()
            .map(|exec_body| trigger_function(schema, &exec_body.func_desc.name))
            .transpose()?
            .flatten();
        // Translation refuses a trigger whose function the schema lacks first.
        let Some(function) = function else { return Ok(Self::unread()) };
        let mut chain = chain::Walker::read(function, schema, options)?;
        if let Some(condition) = &trigger.condition {
            chain::record_reads(condition, &mut Columns::none(), &mut chain.new);
        }
        Ok(Self {
            new: chain.new,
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

/// Reports and answers `true` when the replica leaves out `key`, declared on
/// `table` over `columns` and named `name`: every key under
/// [`Pg2SqliteOptions::with_foreign_keys_omitted`](crate::options::Pg2SqliteOptions::with_foreign_keys_omitted),
/// one whose actions write child rows the server writes itself under
/// [`Pg2SqliteOptions::with_server_derived_write_function`](crate::options::Pg2SqliteOptions::with_server_derived_write_function)
/// and a deferred `NO ACTION` key beside one of [`cascading_siblings`],
/// and one referencing a column the acting role cannot read, which the
/// replica holds as NULL in every row the server sends. A key into a table
/// left off the replica answers `false`, since it leaves with that table
/// unreported.
///
/// The key goes whole, since a SQLite key cannot keep its referencing check
/// alone. Kept as `NO ACTION` it would refuse an offline delete of a parent
/// whose children the server removes, which the replica still holds until
/// the server's changes reach it.
///
/// # Errors
///
/// Fails as [`OffReplica::of`] and [`cascading_siblings`] do.
pub(crate) fn foreign_key_left_to_server(
    key: &ForeignKeyConstraint,
    name: Option<&Ident>,
    columns: &[Ident],
    table: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
    emit: WarningSink<'_>,
) -> Result<bool, Error> {
    let reason = match reason_left_to_server(key, columns, table, schema, options)? {
        Some(reason) => reason,
        None if overlay::names_overlaid_table(schema, table, options)?
            || overlay::names_overlaid_table(schema, &key.foreign_table, options)? =>
        {
            "it joins a table whose server-derived rows each connection keeps in its own \
             overlay, where SQLite cannot check a key across the merged rows"
                .to_owned()
        }
        None => {
            let withheld = Withheld::referenced_by(key, schema, options)?;
            if withheld.is_empty() {
                return Ok(false);
            }
            let columns: Vec<&str> = withheld.iter().map(|column| column.value.as_str()).collect();
            format!(
                "it references {} of {}, which the acting role cannot read and the replica holds \
                 as NULL",
                columns.join(", "),
                last_ident_value_or_display(&key.foreign_table)
            )
        }
    };
    if OffReplica::of(&key.foreign_table, schema, options)?.is_some() {
        return Ok(false);
    }
    let name = key_name(key, name, columns);
    emit(TranslationWarning::LeftToServer {
        construct: "FOREIGN KEY".to_owned(),
        name,
        table: last_ident_value_or_display(table),
        reason,
    });
    Ok(true)
}

/// The name `key`, declared over `columns` and named `name` where the
/// declaration names it, carries in a report: its own, or else its columns
/// and the table it references, as `(org, member) REFERENCES memberships`.
fn key_name(key: &ForeignKeyConstraint, name: Option<&Ident>, columns: &[Ident]) -> String {
    name.or(key.name.as_ref()).map_or_else(
        || {
            let columns: Vec<&str> = columns.iter().map(|column| column.value.as_str()).collect();
            format!(
                "({}) REFERENCES {}",
                columns.join(", "),
                last_ident_value_or_display(&key.foreign_table)
            )
        },
        |name| name.value.clone(),
    )
}

/// Why the replica leaves `key`, declared on `table` over `columns`, to the
/// server, or `None` when it keeps the key.
fn reason_left_to_server(
    key: &ForeignKeyConstraint,
    columns: &[Ident],
    table: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Option<String>, Error> {
    if options.is_foreign_keys_omitted() {
        return Ok(Some(
            "the replica holds a partial copy of the rows, so the server checks every foreign key \
             and runs its actions when it applies the upload"
                .to_owned(),
        ));
    }
    if options.get_server_derived_write_function().is_none() {
        return Ok(None);
    }
    let actions: Vec<String> = [
        ("ON DELETE", action_writes_rows(key.on_delete)),
        ("ON UPDATE", action_writes_rows(key.on_update)),
    ]
    .into_iter()
    .filter_map(|(clause, action)| action.map(|action| format!("{clause} {action}")))
    .collect();
    if !actions.is_empty() {
        let verb = if actions.len() == 1 { "writes" } else { "write" };
        return Ok(Some(format!(
            "its {} {verb} rows the server writes itself when it applies the upload",
            actions.join(" and ")
        )));
    }
    Ok(cascading_siblings(key, columns, table, schema, options)?.first().map(|sibling| {
        format!(
            "its check on deleting a referenced row runs at commit, after the server's ON DELETE \
             CASCADE of {} removed the rows referencing the same row",
            sibling.name
        )
    }))
}

/// A key whose `ON DELETE CASCADE` the server runs on the row a deferred
/// `NO ACTION` key of the same table checks when that row is deleted.
pub(crate) struct CascadingSibling {
    /// The key, named as [`TranslationWarning::LeftToServer`] names it.
    pub(crate) name: String,
    /// Its referencing columns outside the deferred key that may hold NULL,
    /// any of which keeps a row out of the cascade.
    pub(crate) nullable: Vec<String>,
}

/// The keys of `table` whose `ON DELETE CASCADE` the server runs on the row
/// `key`, declared there over `columns`, references, none unless the server
/// derives writes and `key` checks a delete at commit as a deferred
/// `NO ACTION` key.
///
/// PostgreSQL runs the cascade before that check, which then finds only the
/// rows the cascade left. Both keys reference the same row when a unique key
/// of the referenced table takes each of its columns from the same
/// referencing column through both.
///
/// # Errors
///
/// Fails when a key names a column its table lacks.
pub(crate) fn cascading_siblings(
    key: &ForeignKeyConstraint,
    columns: &[Ident],
    table: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<Vec<CascadingSibling>, Error> {
    let deferred = key.characteristics.is_some_and(|characteristics| {
        characteristics.initially == Some(DeferrableInitial::Deferred)
    });
    if options.get_server_derived_write_function().is_none()
        || !deferred
        || key.on_delete.is_some_and(|action| action != ReferentialAction::NoAction)
    {
        return Ok(Vec::new());
    }
    let (Some(child), Some(parent)) = (
        resolve_translation_table(schema, table)?,
        resolve_translation_table(schema, &key.foreign_table)?,
    ) else {
        return Ok(Vec::new());
    };
    let referenced: Vec<&str> = if key.referred_columns.is_empty() {
        parent.primary_key_columns(schema)?.map(ColumnLike::column_name).collect()
    } else {
        key.referred_columns.iter().map(|column| column.value.as_str()).collect()
    };
    let own: Vec<(&str, &str)> =
        columns.iter().map(|column| column.value.as_str()).zip(referenced).collect();
    let mut unique_keys = Vec::new();
    for index in parent.unique_indices(schema)? {
        unique_keys.push(index.columns(schema)?.map(ColumnLike::column_name).collect::<Vec<_>>());
    }
    let mut siblings = Vec::new();
    for held in child.foreign_keys(schema)? {
        let sibling = held.attribute();
        if sibling.on_delete != Some(ReferentialAction::Cascade)
            || !resolve_translation_table(schema, &sibling.foreign_table)?
                .is_some_and(|referenced| core::ptr::eq(referenced, parent))
        {
            continue;
        }
        let pairs: Vec<(&str, &str)> = held
            .host_columns(schema)?
            .map(ColumnLike::column_name)
            .zip(held.referenced_columns(schema)?.map(ColumnLike::column_name))
            .collect();
        let shared = |column: &str| {
            own.iter().any(|(host, referenced)| {
                referenced.eq_ignore_ascii_case(column)
                    && pairs.iter().any(|(sibling_host, sibling_referenced)| {
                        sibling_referenced.eq_ignore_ascii_case(column)
                            && sibling_host.eq_ignore_ascii_case(host)
                    })
            })
        };
        if !unique_keys
            .iter()
            .any(|unique| !unique.is_empty() && unique.iter().all(|column| shared(column)))
        {
            continue;
        }
        let mut nullable = Vec::new();
        for (host, _) in &pairs {
            if own.iter().any(|(own_host, _)| own_host.eq_ignore_ascii_case(host)) {
                continue;
            }
            let column = child.column(host, schema, COLUMN_LOOKUP_CASE)?;
            if column.map(|column| column.is_nullable(schema)).transpose()?.unwrap_or(true) {
                nullable.push((*host).to_owned());
            }
        }
        siblings
            .push(CascadingSibling { name: key_name(sibling, None, &sibling.columns), nullable });
    }
    Ok(siblings)
}

/// `column` without the `REFERENCES` options the replica leaves to the
/// server, or `None` when it leaves out none of them.
///
/// # Errors
///
/// Fails as [`foreign_key_left_to_server`] does.
pub(crate) fn column_without_keys_left_to_server(
    column: &ColumnDef,
    table: &ObjectName,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
    emit: WarningSink<'_>,
) -> Result<Option<ColumnDef>, Error> {
    let mut kept: Option<Vec<_>> = None;
    for (index, option) in column.options.iter().enumerate() {
        if let ColumnOption::ForeignKey(key) = &option.option
            && foreign_key_left_to_server(
                key,
                option.name.as_ref(),
                core::slice::from_ref(&column.name),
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
pub(crate) fn marked(
    statements: Vec<Statement>,
    function: &str,
    options: &TranslationContext<'_>,
) -> Vec<Statement> {
    let call = |step: i64| {
        crate::impls::ast_builder::select_expression_statement(
            crate::impls::function_helpers::simple_function_expr(
                function,
                vec![crate::impls::function_helpers::integer_literal(step)],
                None,
            ),
            None,
        )
    };
    let mut marked = Vec::with_capacity(statements.len() + 2);
    let mut open = false;
    for statement in statements {
        let writes =
            matches!(statement, Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_))
                && !super::translator_impls::body_storage::is_internal_write(&statement, options);
        if writes != open {
            marked.push(call(if writes { 1 } else { -1 }));
            open = writes;
        }
        marked.push(statement);
    }
    if open {
        marked.push(call(-1));
    }
    marked
}
