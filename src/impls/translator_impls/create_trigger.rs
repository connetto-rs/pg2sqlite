use alloc::borrow::Cow;

use sql_traits::{
    errors::LookupError,
    structs::MaintenanceRefusal,
    traits::{DatabaseLike, Relation, TableLike, TriggerLike, ViewLike},
    utils::identifier_resolution::stored_ident_name,
};
use sqlparser::{
    ast::{
        BinaryOperator, CaseWhen, ConditionalStatements, CreateTrigger, DropTrigger, Expr,
        FromTable, Ident, ObjectName, ObjectNamePart, Query, SetExpr, Statement, TableFactor,
        TableObject, TriggerEvent, TriggerExecBodyType, TriggerObject, TriggerObjectKind,
        TriggerPeriod, Update, Value, ValueWithSpan, helpers::attached_token::AttachedToken,
    },
    keywords::Keyword,
    tokenizer::Span,
};

use super::{trigger_slots, unfired::never_firing_as_itself};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        ast_builder,
        expr_helpers::map_expr_children,
        object_name::{
            append_suffix, normalize_schema_qualified_object_name_for_sqlite,
            resolve_translation_table, validate_schema_qualified_object_name_for_sqlite,
        },
        privileges::names_table_with_backing,
        query_builder::{plain_table_with_joins, single_expr_query},
        role_arms::{in_force_among, raising_denials},
        role_set::{RoleSet, for_roles},
        shared_helpers::ColumnRewrites,
    },
    sqlstate::message_prefix,
    traits::translator::TranslatorWithContext,
};

/// Refuses the first `ALTER TABLE` of `statements` that disables a trigger
/// or makes it fire only on a replica or always, since a SQLite trigger
/// always fires and has no such state.
///
/// # Errors
///
/// Returns the refusal naming the table and the operation.
pub(crate) fn reject_firing_changes(statements: &[Statement]) -> Result<(), crate::errors::Error> {
    for statement in statements {
        let Statement::AlterTable(alter_table) = statement else {
            continue;
        };
        if let Some(operation) = alter_table.operations.iter().find(|operation| {
            matches!(
                operation,
                sqlparser::ast::AlterTableOperation::DisableTrigger { .. }
                    | sqlparser::ast::AlterTableOperation::EnableReplicaTrigger { .. }
                    | sqlparser::ast::AlterTableOperation::EnableAlwaysTrigger { .. }
            )
        }) {
            return Err(crate::errors::Error::forward_refusal(format!(
                "ALTER TABLE {} {operation} changes when the trigger fires, and a SQLite trigger \
                 always fires on every event it names. Drop the trigger, or keep it enabled.",
                alter_table.name
            )));
        }
    }
    Ok(())
}

/// The schema a trigger's function is read from, the one its `CREATE
/// TRIGGER` was written against, since PostgreSQL runs the function and
/// resolves its names as they stand where the trigger fires. `schema`, the
/// batch's, keeps the replica's shape.
pub(crate) fn body_schema<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &'s crate::options::TranslationContext<'_, DB>,
) -> &'s DB {
    options.written_schema().unwrap_or(schema)
}

/// `expr` with each read of a field `undeclared` lists, and of a nested field,
/// as `NULL`, which no run reads since the abort for that read runs first.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(super) fn without_undeclared(expr: &Expr, undeclared: &[(&str, String)]) -> Expr {
    match expr {
        Expr::CompoundIdentifier(parts)
            if parts.len() >= 2
                && parts[0].quote_style.is_none()
                && (parts.len() > 2
                    && ["new", "old"]
                        .iter()
                        .any(|row| parts[0].value.eq_ignore_ascii_case(row))
                    || undeclared.iter().any(|(row, field)| {
                        parts[0].value.eq_ignore_ascii_case(row)
                            && *field == stored_ident_name(&parts[1])
                    })) =>
        {
            Expr::Value(ValueWithSpan { value: Value::Null, span: Span::empty() })
        }
        _ => map_expr_children(expr, &|child| without_undeclared(child, undeclared)),
    }
}

/// What the body of the maintenance trigger `trigger` reads its trigger
/// specials from.
pub(super) fn maintenance_facts(trigger: &CreateTrigger) -> super::plpgsql::TriggerFacts {
    super::plpgsql::TriggerFacts {
        events: trigger.events.clone(),
        table: crate::impls::object_name::last_ident(&trigger.table_name)
            .map(|ident| ident.value.clone()),
        arguments: trigger.exec_body.as_ref().and_then(|body| body.func_desc.args.clone()),
        maintenance_refusal: None,
        period: trigger.period,
        skip_clears: None,
    }
}

/// The statements writing the values the maintenance trigger `trigger` assigns
/// to `NEW` over the row of `target`, translated for the role `options` runs
/// as, and empty where the body assigns no column of the table.
///
/// The assigned value is PostgreSQL and goes through `Expr::translate` like any
/// other expression. Skipping that step emitted `AT TIME ZONE`, `::` casts, and
/// `greatest` verbatim, the first two rejected when the trigger is created and
/// the third only on the first write, since SQLite resolves function names
/// lazily.
fn maintained_writes<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    target: &ObjectName,
    identity: &str,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    // The rewrites come from the trigger's own table, whose name is still the
    // PostgreSQL one at this point. `target` may already be the redirected RLS
    // backing table, which the schema does not hold.
    let rewrites = ColumnRewrites::for_named_table(schema, &trigger.table_name, options);
    let (assignments, mut statements) =
        super::plpgsql::PlPgSqlTranslator::translate_maintenance_values(
            trigger, &rewrites, schema, options, emit,
        )?;
    if assignments.is_empty() {
        return Ok(statements);
    }
    statements.push(Statement::Update(Update {
        update_token: ast_builder::keyword_token("UPDATE", Keyword::UPDATE),
        table: plain_table_with_joins(target.clone()),
        assignments,
        from: None,
        selection: Some(Expr::BinaryOp {
            left: Box::new(Expr::Identifier(Ident::new(identity))),
            op: BinaryOperator::Eq,
            right: Box::new(Expr::CompoundIdentifier(vec![
                Ident::new("NEW"),
                Ident::new(identity),
            ])),
        }),
        returning: None,
        output: None,
        or: None,
        order_by: Vec::new(),
        limit: None,
        optimizer_hints: Vec::new(),
        on_cluster: None,
        settings: None,
    }));
    Ok(statements)
}

/// `writes`, or the abort raising PostgreSQL's error where they are denied.
fn or_denial(
    writes: Result<Vec<Statement>, crate::errors::Error>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    writes.or_else(|error| {
        match error.denial() {
            Some(message) => {
                let message =
                    format!("{}{message}", message_prefix(sqlstate::pg::INSUFFICIENT_PRIVILEGE));
                Ok(vec![ast_builder::raise_statement("ABORT", Some(&message), None)])
            }
            None => Err(error),
        }
    })
}

/// What `write` answers for each role the function `function_name` of a
/// maintenance trigger on `relation` runs as. A `SECURITY DEFINER` function
/// runs as its owner. Any other runs as the role making the write, so the
/// writes of each owner answering otherwise than the acting roles `writers`
/// run while a body of that owner does.
///
/// # Errors
///
/// Fails as `write`, [`super::definer::definer_owner`] and [`firing_owners`]
/// do, and refuses a table whose policies bind the owner of a definer function.
fn writes_by_role<DB: sql_traits::traits::DatabaseLike>(
    write: &TranslateAs<'_, DB, Vec<Statement>>,
    function_name: &ObjectName,
    (table_name, table): (&ObjectName, Option<&DB::Table>),
    writers: Option<&RoleSet>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    use super::definer::{self, ActionOwner};
    let function = crate::impls::trigger_function::trigger_function(schema, function_name)?;
    if let Some(function) = function
        && let Some(owner) = definer::definer_owner(function, schema)?
    {
        let owner = ActionOwner::Declared(owner);
        let statements = or_denial(write(&options.with_running_as(owner), emit))?;
        return definer::backed_for_definer(function, owner, statements, schema, options);
    }
    let acting = as_writers(writers, options, |options| write(options, &mut *emit)).transpose()?;
    let mut reported = acting.is_some();
    let mut own_frames = Vec::new();
    let mut owned = Vec::new();
    for (frames, owner) in firing_owners(table_name, table, schema, options)? {
        // The first translation reports what the body warns of.
        let first = !core::mem::replace(&mut reported, true);
        let translated = or_denial(write(&options.with_running_as(owner), &mut |warning| {
            if first {
                emit(warning);
            }
        }))?;
        let guard = definer::running_among(&frames);
        let (mut statements, _) = definer::backed_for_firing_owner(
            function_name,
            owner,
            translated,
            &guard,
            schema,
            options,
        )?;
        if acting.as_ref() == Some(&statements) {
            continue;
        }
        guard_each(&mut statements, &guard)?;
        owned.extend(statements);
        own_frames.extend(frames);
    }
    let mut statements = acting.unwrap_or_default();
    if let Some(outside) = definer::outside_bodies(&own_frames) {
        guard_each(&mut statements, &outside)?;
    }
    statements.extend(owned);
    Ok(statements)
}

/// Runs each of `statements` only where `guard` holds.
fn guard_each(statements: &mut [Statement], guard: &Expr) -> Result<(), crate::errors::Error> {
    statements.iter_mut().try_for_each(|statement| {
        super::condition_injection::inject_condition_into_dml_statement(statement, guard.clone())
    })
}

/// Builds the body that stands in for a plpgsql body assigning to
/// `NEW.<column>`, which SQLite has no way to express directly. The body
/// writes the assigned values over the row with an `UPDATE`, holding the row
/// in `marker` for its duration so the write does not fire the table's
/// maintenance triggers again. A statement before it aborts where the body
/// reaches SQL naming a column PostgreSQL does not find.
///
/// `relation` is the table the trigger was created on, and `writers` the
/// acting roles whose own writes fire it, `None` for every one.
fn generate_maintenance_trigger_body<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    (target_table_name, marker): (&ObjectName, &ObjectName),
    relation: (&ObjectName, Option<&DB::Table>),
    writers: Option<&RoleSet>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::BeginEndStatements, crate::errors::Error> {
    let identity = super::reentry::row_identity(&trigger.table_name, schema)?;
    let write = |options: &crate::options::TranslationContext<'_, DB>,
                 emit: crate::warnings::WarningSink<'_>| {
        maintained_writes(trigger, target_table_name, identity, schema, options, emit)
    };
    let maintained = match &trigger.exec_body {
        Some(exec_body) => {
            writes_by_role(
                &write,
                &exec_body.func_desc.name,
                relation,
                writers,
                schema,
                options,
                emit,
            )?
        }
        None => write(options, emit)?,
    };

    let aborts = match &trigger.exec_body {
        Some(exec_body) => {
            super::plpgsql::unresolved_aborts(
                &exec_body.func_desc.name,
                &trigger.table_name,
                &maintenance_facts(trigger),
                schema,
                options,
                emit,
            )?
        }
        None => Vec::new(),
    };
    // A body assigning only fields the table lacks has aborts and nothing to
    // write.
    let marks = (!maintained.is_empty()).then(|| {
        let event = super::reentry::MaintainedEvent::of(&trigger.events);
        (super::reentry::mark(marker, event, identity), super::reentry::unmark(marker, identity))
    });
    let (mark, unmark) = marks.unzip();
    Ok(sqlparser::ast::BeginEndStatements {
        begin_token: ast_builder::keyword_token("BEGIN", Keyword::BEGIN),
        statements: aborts.into_iter().chain(mark).chain(maintained).chain(unmark).collect(),
        end_token: ast_builder::keyword_token("END", Keyword::END),
    })
}

/// Replaces an empty translated body with `SELECT NULL`, reporting the trigger
/// whose body vanished.
///
/// The report is unconditional because nothing here can tell an intentional
/// no-op, a plpgsql function whose only statement is `RETURN NEW`, from a body
/// the plpgsql translator emptied by dropping statements it could not render.
fn substitute_no_op_body_when_empty(
    mut body: sqlparser::ast::BeginEndStatements,
    emit: crate::warnings::WarningSink<'_>,
) -> sqlparser::ast::BeginEndStatements {
    if !body.statements.is_empty() {
        return body;
    }

    emit(crate::warnings::TranslationWarning::LossyDrop {
        construct: "empty trigger body".to_string(),
        reason: "the translated trigger body has no statements left, so the trigger does nothing. \
                 SQLite rejects an empty BEGIN END, so it carries SELECT NULL instead."
            .to_string(),
    });

    // SQLite rejects an empty BEGIN END, so the body carries `SELECT NULL`.
    body.statements = vec![Statement::Query(Box::new(single_expr_query(
        Expr::Value(ValueWithSpan { value: Value::Null, span: Span::empty() }),
        vec![],
        None,
    )))];
    body
}

/// Whether an exemption function sends a trigger body's write naming `name`
/// to its backing table.
fn routes_to_backing<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    if options.get_rls_exemption_function().is_none() {
        return Ok(false);
    }
    let Some(ObjectNamePart::Identifier(last)) = name.0.last() else {
        return Ok(false);
    };
    super::rls::table_has_backing(&last.value, schema, options)
}

fn route_trigger_write_name<DB: sql_traits::traits::DatabaseLike>(
    name: &mut ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    if routes_to_backing(name, schema, options)?
        && let Some(ObjectNamePart::Identifier(last)) = name.0.last_mut()
    {
        last.value.push_str(options.get_rls_table_suffix());
    }
    Ok(())
}

/// Whether a trigger body's write naming `name` lands on a table SQLite keeps
/// the rows in. A table guarded by a view is written through the view unless
/// the body runs as an owner, which [`super::definer::run_as`] sends to the
/// backing table, or an exemption function routes every write there.
///
/// # Errors
///
/// Fails as [`resolve_translation_table`] and
/// [`crate::impls::privileges::has_backing_table`] do.
pub(crate) fn body_write_lands_on_table<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    let Some(table) = resolve_translation_table(schema, name)? else { return Ok(false) };
    if super::overlay::is_overlaid(table, options) {
        return Ok(false);
    }
    Ok(options.running_as().is_some()
        || options.get_rls_exemption_function().is_some()
        || !crate::impls::privileges::has_backing_table(table, schema, options)?)
}

fn route_trigger_table_factor<DB: sql_traits::traits::DatabaseLike>(
    factor: &mut TableFactor,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    if let TableFactor::Table { name, .. } = factor {
        route_trigger_write_name(name, schema, options)?;
    }
    Ok(())
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn route_trigger_query_writes<DB: sql_traits::traits::DatabaseLike>(
    query: &mut Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    if let Some(with) = &mut query.with {
        for cte in &mut with.cte_tables {
            route_trigger_query_writes(&mut cte.query, schema, options)?;
        }
    }
    match query.body.as_mut() {
        SetExpr::Query(query) => route_trigger_query_writes(query, schema, options)?,
        SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
            route_trigger_statement_writes(statement, schema, options)?;
        }
        SetExpr::Select(_)
        | SetExpr::SetOperation { .. }
        | SetExpr::Values(_)
        | SetExpr::Merge(_)
        | SetExpr::Table(_) => {}
    }
    Ok(())
}

fn route_trigger_statement_writes<DB: sql_traits::traits::DatabaseLike>(
    statement: &mut Statement,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    match statement {
        Statement::Insert(insert) => {
            if let TableObject::TableName(name) = &mut insert.table {
                route_trigger_write_name(name, schema, options)?;
            }
        }
        Statement::Update(update) => {
            super::target_alias::hold_names(update, |name| {
                routes_to_backing(name, schema, options)
            })?;
            route_trigger_table_factor(&mut update.table.relation, schema, options)?;
        }
        Statement::Delete(delete) => {
            super::target_alias::hold_names(delete, |name| {
                routes_to_backing(name, schema, options)
            })?;
            let (FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables)) =
                &mut delete.from;
            if let Some(target) = tables.first_mut() {
                route_trigger_table_factor(&mut target.relation, schema, options)?;
            }
        }
        Statement::Query(query) => route_trigger_query_writes(query, schema, options)?,
        _ => {}
    }
    Ok(())
}

/// The SQLite trigger one source trigger contributes for some of its events.
struct TriggerPart<'a> {
    events: &'a [TriggerEvent],
    /// A `WHEN` condition moved into the body, guarding every statement.
    guard: Option<&'a Expr>,
    /// When the trigger fires against the write, as PostgreSQL declares it.
    period: Option<TriggerPeriod>,
    /// The function each statement writing rows runs between calls of, as
    /// the server derives those rows again. `None` for an `INSTEAD OF`
    /// trigger, which writes the view's own rows.
    derived_write_function: Option<&'a str>,
    /// The record table a `RETURN NULL` clears the row's unclaimed records
    /// from.
    skip_clears: Option<(ObjectName, &'static str)>,
    /// The body of a statement trigger reading transition tables, read as the
    /// body of a row trigger, which stands in for the function's own.
    per_row_body: Option<&'a sqlparser_plpgsql::embedded::Block>,
    /// The acting roles whose own writes fire the trigger, `None` for every
    /// one.
    writers: Option<&'a RoleSet>,
}

/// Translates the trigger function's body into the shape `part` asks for.
///
/// `table_name` is the table the trigger was created on, which `NEW`, `OLD`
/// and `TG_TABLE_NAME` read also where the replica emits the trigger on its
/// backing table, and `table` that table as the schema holds it. `refusal`
/// is what keeps the trigger from being a maintenance trigger, which the
/// refusal of an assignment to `NEW` in the body names.
fn generate_standard_trigger_body<DB: sql_traits::traits::DatabaseLike>(
    exec_body: &sqlparser::ast::TriggerExecBody,
    part: &TriggerPart<'_>,
    (table_name, table): (&sqlparser::ast::ObjectName, Option<&DB::Table>),
    refusal: Option<&MaintenanceRefusal>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<sqlparser::ast::BeginEndStatements>, crate::errors::Error> {
    let function_name = &exec_body.func_desc.name;
    let body_schema = body_schema(schema, options);
    let stored = if let Some(body) = part.per_row_body {
        body.clone()
    } else {
        let Some(stored) =
            crate::impls::trigger_function::trigger_function_body(body_schema, function_name)?
        else {
            return Ok(None);
        };
        stored
    };
    let body = super::plpgsql::raising_unresolved(stored, function_name, table_name, body_schema);
    let facts = super::plpgsql::TriggerFacts {
        events: part.events.to_vec(),
        table: crate::impls::object_name::last_ident(table_name).map(|ident| ident.value.clone()),
        arguments: exec_body.func_desc.args.clone(),
        maintenance_refusal: refusal.map(|refusal| (function_name.to_string(), refusal.clone())),
        period: part.period,
        skip_clears: part.skip_clears.clone(),
    };
    // A definer body runs as its owner, read from the batch's schema like
    // row-level security.
    let function = crate::impls::trigger_function::trigger_function(schema, function_name)?;
    let owner = function
        .map(|function| super::definer::definer_owner(function, schema))
        .transpose()?
        .flatten();
    if let (Some(function), Some(owner)) = (function, owner) {
        // The part fires for its own events alone, so a row another event
        // gives reads as `NULL` here, as in PostgreSQL.
        let running_as = options
            .with_dispatcher_owner(super::definer::DispatcherOwner::Definer { function, owner });
        let body =
            super::plpgsql::raising_denied_calls(body, function_name, owner, schema, options)?;
        let translated = super::plpgsql::PlPgSqlTranslator::translate_body(
            &function_name.to_string(),
            body,
            facts,
            part.guard,
            schema,
            &running_as.with_trigger_events(part.events),
            emit,
        )?;
        let statements =
            super::definer::run_as_fired(function, owner, translated, part.guard, schema, options)?;
        return Ok(Some(begin_end(statements, part, options)));
    }
    let relation = (table_name, table);
    let statements =
        invoker_statements(function_name, (&body, &facts), part, relation, schema, options, emit)?;
    Ok(Some(begin_end(statements, part, options)))
}

/// The statements of `body`, the body of the invoker trigger function
/// `function_name`, run once for the acting roles writing the table and once
/// for each other owner whose write fires it, the running bodies choosing
/// among them.
///
/// # Errors
///
/// Fails as the body's translation and [`firing_owners`] do.
fn invoker_statements<DB: sql_traits::traits::DatabaseLike>(
    function_name: &ObjectName,
    (body, facts): (&sqlparser_plpgsql::embedded::Block, &super::plpgsql::TriggerFacts),
    part: &TriggerPart<'_>,
    (table_name, table): (&ObjectName, Option<&DB::Table>),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    let firing_owners = firing_owners(table_name, table, schema, options)?;
    let frames: Vec<&str> =
        firing_owners.iter().flat_map(|(frames, _)| frames.iter().copied()).collect();
    let acting_guard = and_guards(part.guard, super::definer::outside_bodies(&frames));
    let acting = as_writers(part.writers, options, |options| {
        super::plpgsql::PlPgSqlTranslator::translate_body(
            &function_name.to_string(),
            body.clone(),
            facts.clone(),
            acting_guard.as_ref(),
            schema,
            &options.with_trigger_events(part.events),
            &mut *emit,
        )
    })
    .transpose()?;
    let mut reported = acting.is_some();
    let mut statements = acting.unwrap_or_default();
    for statement in &mut statements {
        route_trigger_statement_writes(statement, schema, options)?;
    }
    if super::view_triggers::written_past_caller(table_name, table, schema, options)? {
        statements = super::definer::run_as_caller(statements, options);
    }
    for (frames, owner) in firing_owners {
        let running = super::definer::running_among(&frames);
        let guard = and_guards(part.guard, Some(running.clone())).unwrap_or(running);
        let running_as = options.with_dispatcher_owner(super::definer::DispatcherOwner::Firing {
            function: function_name,
            owner,
            guard: &guard,
        });
        let body = match owner.declared() {
            Some(owner) => {
                super::plpgsql::raising_denied_calls(
                    body.clone(),
                    function_name,
                    owner,
                    schema,
                    options,
                )?
            }
            None => body.clone(),
        };
        // The first translation reports what the body warns of.
        let first = !core::mem::replace(&mut reported, true);
        let translated = super::plpgsql::PlPgSqlTranslator::translate_body(
            &function_name.to_string(),
            body,
            facts.clone(),
            Some(&guard),
            schema,
            &running_as.with_trigger_events(part.events),
            &mut |warning| {
                if first {
                    emit(warning);
                }
            },
        )?;
        statements.extend(super::definer::run_as_firing_owner(
            function_name,
            owner,
            translated,
            &guard,
            schema,
            options,
        )?);
    }
    Ok(statements)
}

/// What `translate` answers in a context translating what `writers` alone
/// run, `options` itself where that is `None`. `None` where it holds no role.
fn as_writers<T, DB: sql_traits::traits::DatabaseLike>(
    writers: Option<&RoleSet>,
    options: &crate::options::TranslationContext<'_, DB>,
    translate: impl FnOnce(&crate::options::TranslationContext<'_, DB>) -> T,
) -> Option<T> {
    match writers {
        None => Some(translate(options)),
        Some(writers) if writers.is_none() => None,
        Some(writers) => {
            Some(translate(&in_force_among(writers, options).firing_for(writers, false)))
        }
    }
}

/// The acting roles, of those `options` fire `trigger` for, whose own writes
/// fire it, `None` for every one, as where no other owner's write does.
///
/// # Errors
///
/// Fails as [`firing_owners`] and [`never_firing_as_itself`] do.
fn writers_of<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    (table_name, table): (&ObjectName, Option<&DB::Table>),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<RoleSet>, crate::errors::Error> {
    if firing_owners(table_name, table, schema, options)?.is_empty() {
        return Ok(None);
    }
    let never = never_firing_as_itself(trigger, schema, options)?;
    Ok(never.map(|never| {
        options.firing_roles().map_or_else(|| never.complement(), |firing| firing.without(&never))
    }))
}

/// An owner an invoker body runs as, after the frames it runs in.
pub(super) type FiringOwner<'s, DB> = (Vec<&'s str>, super::definer::ActionOwner<'s, DB>);

/// Each owner an invoker body on `table_name` runs as, with the frames of the
/// definer bodies whose writes fire it and of a foreign key action firing it.
pub(super) fn firing_owners<'s, DB: sql_traits::traits::DatabaseLike>(
    table_name: &sqlparser::ast::ObjectName,
    table: Option<&DB::Table>,
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<FiringOwner<'s, DB>>, crate::errors::Error> {
    let mut firing_owners: Vec<FiringOwner<'s, DB>> = super::definer::owners_reaching(
        &super::trigger_slots::folded(table_name),
        schema,
        options,
    )?
    .into_iter()
    .map(|owner| (vec![owner.name()], owner))
    .collect();
    if let Some(table) = table
        && super::hidden_referenced_rows::receives_key_actions(table, schema, options)?
        && let Some(owner) = super::definer::action_owner(table, schema, options)?
    {
        match firing_owners.iter_mut().find(|(_, listed)| listed.name() == owner.name()) {
            Some((frames, _)) => frames.push(super::definer::KEY_ACTION),
            None => firing_owners.push((vec![super::definer::KEY_ACTION, owner.name()], owner)),
        }
    }
    Ok(firing_owners)
}

/// The trigger body holding `statements`, each statement writing rows marked
/// for the server to derive again where `part` asks for it.
fn begin_end<DB: sql_traits::traits::DatabaseLike>(
    statements: Vec<Statement>,
    part: &TriggerPart<'_>,
    options: &crate::options::TranslationContext<'_, DB>,
) -> sqlparser::ast::BeginEndStatements {
    sqlparser::ast::BeginEndStatements {
        begin_token: crate::impls::ast_builder::keyword_token("BEGIN", Keyword::BEGIN),
        statements: match part.derived_write_function {
            Some(function) => crate::impls::derived_writes::marked(statements, function, options),
            None => statements,
        },
        end_token: crate::impls::ast_builder::keyword_token("END", Keyword::END),
    }
}

/// `left AND right`, either alone when the other is absent.
fn and_guards(left: Option<&Expr>, right: Option<Expr>) -> Option<Expr> {
    match (left, right) {
        (Some(left), Some(right)) => {
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(left.clone()))),
                op: sqlparser::ast::BinaryOperator::And,
                right: Box::new(right),
            })
        }
        (left, right) => left.cloned().or(right),
    }
}

/// The SQLite value a maintenance `UPDATE` writes into `column`, `raw` being
/// the PostgreSQL value the trigger assigns, with the cast, scaling and
/// canonical form any write into that column takes.
pub(super) fn maintained_value<DB: sql_traits::traits::DatabaseLike>(
    rewrites: &ColumnRewrites<DB>,
    column: &str,
    raw: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let cast = rewrites.column_cast(column, raw, schema, options)?;
    let value = cast.as_ref().unwrap_or(raw).translate_with_warnings(schema, options, emit)?;
    let site = crate::impls::shared_helpers::ZoneSite { schema, options };
    rewrites.finish_value(column, value, schema, options, Some(site))
}

/// ANDs two optional conditions, `a` first.
pub(crate) fn merge_conditions(a: Option<Expr>, b: Option<Expr>) -> Option<Expr> {
    match (a, b) {
        (Some(a), Some(b)) => {
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(a))),
                op: BinaryOperator::And,
                right: Box::new(Expr::Nested(Box::new(b))),
            })
        }
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// `condition`, the `WHEN` of a row trigger on `table` firing on `events`,
/// translated to read SQLite's `NEW` and `OLD` rows, as the trigger's own
/// translation reads it.
///
/// # Errors
///
/// Fails as the condition's translation does.
pub(crate) fn translate_when<DB: sql_traits::traits::DatabaseLike>(
    condition: &Expr,
    table: &<DB as DatabaseLike>::Table,
    events: &[TriggerEvent],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let scope = sql_traits::structs::ColumnScope::for_table(
        table,
        schema,
        sql_traits::structs::IdentifierCase::AsWritten,
    );
    let scoped = options.with_pseudo_row_scope(&scope);
    let options = scoped.with_trigger_rows(super::trigger_row::TriggerRows::new(table, events));
    let mut condition = sqlparser_expr_eval::minimal_parentheses(condition.clone());
    if let Some(rows) = options.trigger_rows() {
        rows.unstar(&mut condition, &|_| None, schema)?;
    }
    condition.translate_with_warnings(schema, &options, emit)
}

/// Translates one expression, or the statements holding it, under the role a
/// context names.
pub(super) type TranslateAs<'t, DB, T = Expr> = dyn Fn(
        &crate::options::TranslationContext<'_, DB>,
        crate::warnings::WarningSink<'_>,
    ) -> Result<T, crate::errors::Error>
    + 't;

/// The expression `translate` answers for each role whose write can fire a
/// trigger on `table_name`, the running bodies choosing among them. `writers`
/// are the acting roles whose own writes do. PostgreSQL evaluates a trigger's
/// `WHEN` and a column's default as the role making the write, which is the
/// owner of the `SECURITY DEFINER` body or of the foreign key action writing.
///
/// # Errors
///
/// Fails as `translate` and [`firing_owners`] do.
pub(super) fn translate_for_writers<DB: sql_traits::traits::DatabaseLike>(
    translate: &TranslateAs<'_, DB>,
    (table_name, table): (&ObjectName, Option<&DB::Table>),
    writers: Option<&RoleSet>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let acting =
        as_writers(writers, options, |options| translate(options, &mut *emit)).transpose()?;
    let mut reported = acting.is_some();
    let mut owned = Vec::new();
    for (frames, owner) in firing_owners(table_name, table, schema, options)? {
        // The first translation reports what the condition warns of.
        let first = !core::mem::replace(&mut reported, true);
        let read = translate(&options.with_running_as(owner), &mut |warning| {
            if first {
                emit(warning);
            }
        });
        let result = match read {
            Ok(read) => read,
            Err(error) => {
                match error.denial() {
                    Some(message) => {
                        super::expr::raised_error(sqlstate::pg::INSUFFICIENT_PRIVILEGE, message)
                    }
                    None => return Err(error),
                }
            }
        };
        if acting.as_ref() != Some(&result) {
            let condition = super::definer::running_among(&frames);
            owned.push(CaseWhen { condition, result });
        }
    }
    let acting = match acting {
        Some(acting) if owned.is_empty() => return Ok(acting),
        acting => acting,
    };
    Ok(Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: owned,
        else_result: acting.map(Box::new),
    })
}

/// [`translate_for_writers`] for every acting role, raising PostgreSQL's
/// refusal when a role `translate` denies evaluates the expression.
///
/// # Errors
///
/// Fails as [`translate_for_writers`] does, a denial excepted.
pub(super) fn translate_raising<DB: sql_traits::traits::DatabaseLike>(
    translate: &TranslateAs<'_, DB>,
    relation: (&ObjectName, Option<&DB::Table>),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let evaluate = |options: &crate::options::TranslationContext<'_, DB>,
                    emit: crate::warnings::WarningSink<'_>| {
        if options.running_as().is_some() {
            translate(options, emit)
        } else {
            raising_denials(translate, options, emit)
        }
    };
    translate_for_writers(&evaluate, relation, None, schema, options, emit)
}

/// The condition a `BEFORE` or `AFTER` trigger translated from PostgreSQL
/// fires under, false while the delivery function answers true.
///
/// The delivery function marks the rows the server delivers, which a
/// PostgreSQL subscriber applies with `session_replication_role = replica`,
/// so none of the table's triggers fires on them. Firing them on the replica
/// would compute again, from the partial rows it holds mid-delivery, the
/// columns and rows the server already computed and delivers too.
pub(crate) fn delivery_guard<DB: sql_traits::traits::DatabaseLike>(
    options: &crate::options::TranslationContext<'_, DB>,
) -> Option<Expr> {
    super::rls::delivery_condition_expr(None, options)
}

/// `condition`, the `WHEN` of a translated row trigger, without the leading
/// `delivery` guard [`delivery_guard`] answered for it, for a trigger that
/// runs it inside another trigger already holding that guard.
pub(crate) fn without_delivery_guard(condition: Option<Expr>, delivery: &Expr) -> Option<Expr> {
    let leads = |left: &Expr| matches!(left, Expr::Nested(guard) if **guard == *delivery);
    match condition? {
        condition if condition == *delivery => None,
        Expr::BinaryOp { left, op: BinaryOperator::And, right } if leads(&left) => {
            match *right {
                Expr::Nested(rest) => Some(*rest),
                rest => Some(rest),
            }
        }
        condition => Some(condition),
    }
}

fn maintenance_trigger_has_insert_event(events: &[TriggerEvent]) -> bool {
    events.iter().any(|event| matches!(event, TriggerEvent::Insert))
}

fn split_before_insert_maintenance_trigger<DB: sql_traits::traits::DatabaseLike>(
    create_trigger: &CreateTrigger,
    schema: &DB,
) -> Option<(CreateTrigger, CreateTrigger)> {
    let function =
        crate::impls::derived_writes::written_trigger_function(create_trigger, schema).ok()?;
    let facts = crate::impls::written_trigger::written_facts(create_trigger, function, schema);
    let Ok(true) = facts.is_maintenance_trigger(schema) else {
        return None;
    };

    if !matches!(create_trigger.period, Some(TriggerPeriod::Before)) {
        return None;
    }

    let has_insert_event =
        create_trigger.events.iter().any(|event| matches!(event, TriggerEvent::Insert));
    if !has_insert_event {
        return None;
    }

    let non_insert_events = create_trigger
        .events
        .iter()
        .filter(|event| !matches!(event, TriggerEvent::Insert))
        .cloned()
        .collect::<Vec<_>>();
    if non_insert_events.is_empty() {
        return None;
    }

    let mut insert_trigger = create_trigger.clone();
    insert_trigger.events = vec![TriggerEvent::Insert];
    insert_trigger.name = append_suffix(&create_trigger.name, "_pg2sqlite_insert");

    let mut non_insert_trigger = create_trigger.clone();
    non_insert_trigger.events = non_insert_events;

    Some((insert_trigger, non_insert_trigger))
}

/// `trigger`, one assigning `NEW`, as it fires on `INSERT` alone.
pub(super) fn insert_half<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &DB,
) -> CreateTrigger {
    split_before_insert_maintenance_trigger(trigger, schema)
        .map_or_else(|| trigger.clone(), |(insert, _)| insert)
}

impl crate::traits::translator::TranslatorWithContext for CreateTrigger {
    type SQLiteEntry = Vec<(Option<DropTrigger>, CreateTrigger)>;

    #[allow(clippy::too_many_lines)]
    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        // The trigger relation supplies the column definitions of `NEW` and
        // `OLD`.
        let trigger_table =
            crate::impls::object_name::resolve_translation_table(schema, &self.table_name)?;
        // PostgreSQL binds the `WHEN` condition where the trigger is created,
        // and a later column rename in the batch carries the binding along.
        let written = options.written_schema().unwrap_or(schema);
        if let (Some(table), Some(condition)) = (
            crate::impls::object_name::resolve_translation_table(written, &self.table_name)?,
            &self.condition,
        ) {
            crate::impls::column_access::resolve_trigger_condition(condition, table, written)?;
        }
        let scope_query;
        let trigger_scope = if let Some(table) = trigger_table {
            sql_traits::structs::ColumnScope::for_table(
                table,
                schema,
                sql_traits::structs::IdentifierCase::AsWritten,
            )
        } else {
            scope_query =
                crate::impls::shared_helpers::relations_scope_query(vec![plain_table_with_joins(
                    self.table_name.clone(),
                )]);
            crate::options::query_column_scope(&scope_query, schema)?
        };
        let options = &options.with_pseudo_row_scope(&trigger_scope);
        let with_rows = trigger_table.map(|table| {
            options.with_trigger_rows(super::trigger_row::TriggerRows::new(table, &self.events))
        });
        let options = with_rows.as_ref().unwrap_or(options);
        // Checked before the FOR EACH clause because PostgreSQL allows
        // TRUNCATE triggers only FOR EACH STATEMENT, so that check would catch
        // every valid one first and advise a rewrite PostgreSQL rejects.
        if self.events.iter().any(|event| matches!(event, TriggerEvent::Truncate)) {
            return Err(crate::errors::Error::forward_refusal(
                "a TRUNCATE trigger has no SQLite equivalent, since SQLite has no TRUNCATE. \
                 PostgreSQL TRUNCATE is translated to a DELETE FROM per table that, as in \
                 PostgreSQL, fires no row trigger, so nothing on the replica can run its work."
                    .to_string(),
            ));
        }

        // SQLite has only row triggers. The omitted clause is the same case:
        // PostgreSQL defaults to STATEMENT and SQLite to ROW, so passing it
        // through reverses how often the body runs. Checked before the
        // maintenance-trigger split, which recurses through here.
        let per_row = super::transition_rows::reads_transition_rows(self);
        match self.trigger_object {
            Some(
                TriggerObjectKind::For(TriggerObject::Row)
                | TriggerObjectKind::ForEach(TriggerObject::Row),
            ) => {}
            // The body reads the transition tables as `OLD` and `NEW`, or the
            // translation of the body refuses it.
            _ if per_row => {}
            Some(
                TriggerObjectKind::For(TriggerObject::Statement)
                | TriggerObjectKind::ForEach(TriggerObject::Statement),
            ) => {
                return Err(crate::errors::Error::forward_refusal(
                    "a statement trigger has no SQLite equivalent, since SQLite fires a trigger \
                         once per row rather than once per statement. Rewrite the body so it is \
                         correct once per row and declare the trigger FOR EACH ROW."
                        .to_string(),
                ));
            }
            None => {
                return Err(crate::errors::Error::forward_refusal(
                    "a trigger with no FOR EACH clause is a statement trigger in PostgreSQL, \
                         which has no SQLite equivalent, since SQLite fires a trigger once per row \
                         rather than once per statement. Write FOR EACH ROW if that is what was \
                         meant, since SQLite would otherwise silently run the body once per row."
                        .to_string(),
                ));
            }
        }

        // A transition table hands the body every row the statement touched,
        // which a SQLite row trigger cannot see. PostgreSQL allows the clause
        // on a FOR EACH ROW trigger too, so R27's rejection does not cover it.
        if !per_row && let Some(referencing) = self.referencing.first() {
            return Err(crate::errors::Error::forward_refusal(format!(
                "the transition table `{referencing}` has no SQLite equivalent, since a SQLite \
                 trigger body sees one row at a time through NEW and OLD and never the set of \
                 rows a statement touched. Collect the rows in a table the body appends to, or \
                 do the work in the application."
            )));
        }

        if self.is_constraint {
            super::deferred_constraint::check_clauses(self)?;
        }

        let source_table_name = self.table_name.clone();
        validate_schema_qualified_object_name_for_sqlite(schema, &source_table_name)?;
        let normalized_source_table_name =
            normalize_schema_qualified_object_name_for_sqlite(schema, &source_table_name)?;

        let mut normalized_trigger = self.clone();
        super::generated_update::normalize(
            &mut normalized_trigger,
            body_schema(schema, options),
            options,
        )?;
        normalized_trigger.table_name = normalized_source_table_name;
        // The conditions every statement of the body filters on move into the
        // trigger's WHEN.
        let mut per_row_body = None;
        if per_row && let Some(exec_body) = &self.exec_body {
            let function = &exec_body.func_desc.name;
            if let Some(block) = crate::impls::trigger_function::trigger_function_body(
                body_schema(schema, options),
                function,
            )? {
                let lowered = super::transition_rows::per_row(
                    block,
                    function,
                    &self.referencing,
                    trigger_table,
                    schema,
                )?;
                normalized_trigger.condition =
                    merge_conditions(normalized_trigger.condition.take(), lowered.condition);
                per_row_body = Some(lowered.body);
            }
        }

        // The sql-traits trigger machinery resolves the table by its declared
        // spelling, so the traits-facing trigger carries the registry name
        // while the emitted trigger keeps the normalized one. The split
        // halves re-normalize on their own translate pass.
        let resolved_table = resolve_translation_table(schema, &source_table_name)?;
        let can_use_trigger_traits = resolved_table.is_some();

        let mut trigger_for_helpers = normalized_trigger.clone();
        if let Some(table) = resolved_table {
            trigger_for_helpers.table_name = crate::impls::object_name::stored_table_name(table);
        }
        // What keeps the trigger from being a maintenance trigger, `Some(None)`
        // for one, and `None` when its table does not resolve.
        let maintenance_refusal = can_use_trigger_traits
            .then(|| {
                let schema = body_schema(schema, options);
                let function = crate::impls::derived_writes::written_trigger_function(
                    &trigger_for_helpers,
                    schema,
                )?;
                crate::impls::written_trigger::written_facts(&trigger_for_helpers, function, schema)
                    .maintenance_refusal(schema)
                    .map_err(crate::errors::Error::from)
            })
            .transpose()?;
        let is_maintenance_trigger = matches!(maintenance_refusal, Some(None));

        if is_maintenance_trigger
            && let Some((insert_trigger, non_insert_trigger)) =
                split_before_insert_maintenance_trigger(
                    &trigger_for_helpers,
                    body_schema(schema, options),
                )
        {
            // Each part names its table as written, as the trigger does.
            let mut translated = Vec::new();
            for mut part in [non_insert_trigger, insert_trigger] {
                part.table_name.clone_from(&self.table_name);
                translated.extend(part.translate_with_warnings(schema, options, emit)?);
            }
            return Ok(translated);
        }

        let CreateTrigger {
            or_alter,
            temporary,
            or_replace,
            is_constraint,
            name,
            period,
            events,
            table_name: normalized_source_table_name,
            referenced_table_name,
            referencing: _,
            trigger_object,
            period_before_table,
            condition,
            statements_as,
            exec_body,
            statements,
            characteristics,
        } = normalized_trigger;

        if let Some(statements) = statements {
            return Err(crate::errors::Error::unsupported_source_syntax(format!(
                "Triggers with statements are not supported: `{statements}`"
            )));
        }

        let Some(exec_body) = exec_body else {
            return Err(crate::errors::Error::unsupported_source_syntax(
                "Triggers without an execution body are not supported",
            ));
        };

        if matches!(exec_body.exec_type, TriggerExecBodyType::Procedure) {
            return Err(crate::errors::Error::unsupported_source_syntax(format!(
                "Triggers with execution body of type `Procedure` are not supported: `{exec_body}`"
            )));
        }

        if or_alter {
            return Err(crate::errors::Error::unsupported_source_syntax(
                "Triggers with `OR ALTER` are not supported",
            ));
        }
        // `check_clauses` checks a constraint trigger's characteristics.
        if let Some(characteristics) = characteristics.as_ref().filter(|_| !is_constraint) {
            return Err(crate::errors::Error::unsupported_source_syntax(format!(
                "Triggers with characteristics are not supported: `{characteristics}`"
            )));
        }

        let mut period = period;
        let maintenance_insert_event =
            is_maintenance_trigger && maintenance_trigger_has_insert_event(&events);
        let maintenance_update_event =
            is_maintenance_trigger && events.iter().any(|e| matches!(e, TriggerEvent::Update(_)));
        // BEFORE INSERT has no row to update yet, and the UPDATE itself
        // overwrites a BEFORE UPDATE write.
        if (maintenance_insert_event || maintenance_update_event)
            && matches!(period, Some(TriggerPeriod::Before))
        {
            period = Some(TriggerPeriod::After);
        }

        // BEFORE/AFTER triggers on an RLS table belong on its backing table,
        // and those on an overlaid table on its storage table.
        let redirected_source_table_name =
            if matches!(period, Some(TriggerPeriod::Before | TriggerPeriod::After)) {
                match resolve_translation_table(schema, &source_table_name)? {
                    Some(table) if super::overlay::is_overlaid(table, options) => {
                        append_suffix(
                            &source_table_name,
                            &super::overlay::storage_suffix(table, schema, options)?,
                        )
                    }
                    _ if names_table_with_backing(schema, &source_table_name, options)? => {
                        append_suffix(&source_table_name, options.get_rls_table_suffix())
                    }
                    _ => source_table_name.clone(),
                }
            } else {
                source_table_name.clone()
            };
        let redirected_table_name = normalize_schema_qualified_object_name_for_sqlite(
            schema,
            &redirected_source_table_name,
        )?;
        let mut maybe_drop_trigger = if or_replace {
            Some(DropTrigger {
                if_exists: true,
                trigger_name: trigger_slots::owned_name(&name, &source_table_name, schema)?,
                table_name: None,
                option: None,
            })
        } else {
            None
        };
        if maintenance_insert_event && let Some(stamp) = options.insert_stamp(self) {
            let (condition, message) = stamp.refusal(options);
            let guard = ast_builder::trigger_definition(
                trigger_slots::owned_name(&name, &source_table_name, schema)?,
                redirected_table_name,
                TriggerPeriod::Before,
                TriggerEvent::Insert,
                true,
                condition,
                vec![ast_builder::raise_statement("ABORT", Some(&message), None)],
            );
            return Ok(vec![(maybe_drop_trigger, guard)]);
        }

        let plain = !is_maintenance_trigger
            && matches!(period, Some(TriggerPeriod::Before | TriggerPeriod::After));
        let mut condition = condition;
        if let (Some(rows), Some(condition)) = (options.trigger_rows(), condition.as_mut()) {
            rows.unstar(condition, &|_| None, schema)?;
        }
        let relation = (&normalized_source_table_name, trigger_table);
        let writers = writers_of(self, relation, schema, options)?;
        let translated_cond = condition
            .as_ref()
            .map(|condition| {
                translate_for_writers(
                    &|options, emit| condition.translate_with_warnings(schema, options, emit),
                    relation,
                    writers.as_ref(),
                    schema,
                    options,
                    emit,
                )
            })
            .transpose()?;
        let translated_cond = match options.tested_firing_roles() {
            Some(roles) => for_roles(roles, translated_cond, options),
            None => translated_cond,
        };
        let marker = super::reentry::marker_table(&source_table_name);
        let identity = if is_maintenance_trigger
            || (plain && events.iter().any(|event| matches!(event, TriggerEvent::Update(_))))
        {
            super::reentry::row_identity(&source_table_name, schema)?
        } else {
            "rowid"
        };
        // A constraint trigger keeps its WHEN on the trigger, which a deferred
        // check queues by.
        let shares_slot =
            !is_constraint && options.shares_trigger_slot(&trigger_slots::trigger_key(self));
        let (in_body_guard, translated_condition) = if plain && shares_slot {
            (translated_cond, None)
        } else {
            let reentry_guard = (is_maintenance_trigger && maintenance_update_event)
                .then(|| super::reentry::unmarked(&marker, "OLD", identity));
            (None, merge_conditions(translated_cond, reentry_guard))
        };
        let delivery = matches!(period, Some(TriggerPeriod::Before | TriggerPeriod::After))
            .then(|| delivery_guard(options))
            .flatten();

        // SQLite takes one event per trigger.
        let part_events: Vec<Vec<TriggerEvent>> = if plain {
            events.iter().map(|event| vec![event.clone()]).collect()
        } else {
            vec![events.clone()]
        };
        let source_table = resolve_translation_table(schema, &source_table_name)?;
        let supplied_keys = match (source_table, self.period) {
            (Some(table), Some(TriggerPeriod::Before)) => {
                super::supplied_key::supplied_keys(table, schema, options)?
            }
            _ => Vec::new(),
        };
        let mut parts = Vec::with_capacity(part_events.len());
        for part_events in part_events {
            let updates = part_events.iter().any(|event| matches!(event, TriggerEvent::Update(_)));
            // PostgreSQL fires no trigger for what a BEFORE trigger assigns to
            // NEW.
            let maintained_write =
                (plain && updates).then(|| super::reentry::unmarked(&marker, "OLD", identity));
            let (guard, condition) = if plain && shares_slot {
                (merge_conditions(in_body_guard.clone(), maintained_write), None)
            } else {
                (None, merge_conditions(translated_condition.clone(), maintained_write))
            };
            // PostgreSQL fires no row trigger for the rows a TRUNCATE removes.
            let mut truncated = false;
            if let (true, Some(table)) = (plain, source_table) {
                for event in &part_events {
                    truncated =
                        truncated || super::truncation::fires_on_truncation(event, table, schema)?;
                }
            }
            let condition =
                merge_conditions(condition, truncated.then(super::definer::outside_truncation));
            let condition = merge_conditions(delivery.clone(), condition);
            let function_body = if is_maintenance_trigger {
                generate_maintenance_trigger_body(
                    &trigger_for_helpers,
                    (&redirected_table_name, &marker),
                    relation,
                    writers.as_ref(),
                    schema,
                    options,
                    emit,
                )?
            } else if let Some(body) = generate_standard_trigger_body(
                &exec_body,
                &TriggerPart {
                    events: &part_events,
                    guard: guard.as_ref(),
                    period,
                    derived_write_function: options
                        .get_server_derived_write_function()
                        .filter(|_| !matches!(period, Some(TriggerPeriod::InsteadOf))),
                    skip_clears: (plain
                        && updates
                        && matches!(period, Some(TriggerPeriod::Before)))
                    .then(|| (super::reentry::record_table(&source_table_name), identity)),
                    per_row_body: per_row_body.as_ref(),
                    writers: writers.as_ref(),
                },
                (&normalized_source_table_name, source_table),
                maintenance_refusal.as_ref().and_then(Option::as_ref),
                schema,
                options,
                emit,
            )? {
                body
            } else {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "Trigger function '{}' body not found. Make sure the CREATE FUNCTION \
                     statement is included in the same translation batch as the CREATE TRIGGER.",
                    exec_body.func_desc.name
                )));
            };
            let mut function_body = function_body;
            let mut condition = condition;
            super::supplied_key::read_unsupplied(&mut function_body.statements, &supplied_keys);
            super::supplied_key::read_unsupplied(&mut condition, &supplied_keys);
            function_body.statements = super::body_storage::wrap_guarded(
                function_body.statements,
                guard.as_ref(),
                options,
            );
            super::target_alias::unalias_targets(&mut function_body.statements);
            // SQLite rejects an empty BEGIN END, and dropping the trigger would
            // orphan a later DROP TRIGGER.
            let function_body = substitute_no_op_body_when_empty(function_body, emit);
            let part_name = match part_events.as_slice() {
                [event] if plain => trigger_slots::part_name(self, event),
                _ => name.clone(),
            };
            let part_name = trigger_slots::owned_name(&part_name, &source_table_name, schema)?;
            parts.push((
                maybe_drop_trigger.take(),
                CreateTrigger {
                    or_alter,
                    temporary,
                    or_replace: false,
                    is_constraint: false,
                    name: part_name,
                    period,
                    events: part_events,
                    table_name: redirected_table_name.clone(),
                    referenced_table_name: referenced_table_name.clone(),
                    referencing: Vec::new(),
                    trigger_object: if per_row {
                        Some(TriggerObjectKind::ForEach(TriggerObject::Row))
                    } else {
                        trigger_object
                    },
                    period_before_table,
                    statements_as,
                    condition,
                    exec_body: None,
                    statements: Some(ConditionalStatements::BeginEnd(function_body)),
                    characteristics: None,
                },
            ));
        }
        Ok(parts)
    }
}

/// The relation a trigger fires on, which SQLite drops the trigger with.
pub(crate) enum TriggerRelation<'db, DB: sql_traits::traits::DatabaseLike> {
    /// A table or a foreign table.
    Table(&'db <DB as DatabaseLike>::Table),
    /// A plain view, the relation of an `INSTEAD OF` trigger.
    View(&'db <DB as DatabaseLike>::View),
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for TriggerRelation<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for TriggerRelation<'_, DB> {}

impl<DB: sql_traits::traits::DatabaseLike> TriggerRelation<'_, DB> {
    /// The name SQLite stores the relation under.
    pub(crate) fn stored_name(&self) -> Cow<'_, str> {
        match self {
            Self::Table(table) => table.stored_table_name(),
            Self::View(view) => view.stored_view_name(),
        }
    }
}

/// The relation `trigger` fires on in `schema`.
///
/// # Errors
///
/// Returns an error when the trigger's target resolves to no table, foreign
/// table or view.
pub(crate) fn trigger_relation<'db, DB: sql_traits::traits::DatabaseLike>(
    trigger: &'db DB::Trigger,
    schema: &'db DB,
) -> Result<TriggerRelation<'db, DB>, LookupError> {
    resolved_trigger_relation(trigger.relation(schema)?, trigger)
}

pub(crate) fn written_trigger_relation<'db, DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &'db DB,
) -> Result<TriggerRelation<'db, DB>, LookupError> {
    resolved_trigger_relation(
        crate::impls::written_trigger::written_relation(trigger, schema)?,
        trigger,
    )
}

fn resolved_trigger_relation<'db, DB: sql_traits::traits::DatabaseLike>(
    relation: Relation<'db, DB>,
    trigger: &impl TriggerLike,
) -> Result<TriggerRelation<'db, DB>, LookupError> {
    match relation {
        Relation::Table(table) | Relation::ForeignTable(table) => Ok(TriggerRelation::Table(table)),
        Relation::View(view) => Ok(TriggerRelation::View(view)),
        Relation::MaterializedView(_) | Relation::Sequence(_) => {
            Err(LookupError::RelationNotFound {
                object_name: trigger.target_relation_name().to_string(),
            })
        }
    }
}

/// Whether `trigger` is a row trigger firing before or after the write whose
/// SQLite form is its own body, the kind several of which share one SQLite
/// trigger per event.
///
/// # Errors
///
/// Returns an error when the trigger's table or function does not resolve.
pub(crate) fn is_plain_row_trigger<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &DB,
) -> Result<bool, crate::errors::Error> {
    if !trigger_slots::is_slotted(trigger) {
        return Ok(false);
    }
    let Some(table) = resolve_translation_table(schema, &trigger.table_name)? else {
        return Ok(true);
    };
    let mut registered = trigger.clone();
    registered.table_name = crate::impls::object_name::stored_table_name(table);
    let function = crate::impls::derived_writes::written_trigger_function(&registered, schema)?;
    let facts = crate::impls::written_trigger::written_facts(&registered, function, schema);
    Ok(!facts.is_maintenance_trigger(schema)?)
}

/// Whether the stored `trigger` is a plain row trigger, as
/// [`is_plain_row_trigger`] reads a written one.
///
/// # Errors
///
/// Returns an error when the trigger's function body cannot be read.
pub(crate) fn is_stored_plain_row_trigger<DB: sql_traits::traits::DatabaseLike>(
    trigger: &<DB as DatabaseLike>::Trigger,
    schema: &DB,
) -> Result<bool, crate::errors::Error> {
    Ok(trigger_slots::is_slotted(trigger) && !trigger.is_maintenance_trigger(schema)?)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{
        ast::{CreateTrigger, Statement},
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    use crate::prelude::{Pg2SqliteOptions, Translator};

    fn parse_statements(sql: &str) -> Vec<Statement> {
        Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse")
    }

    fn parse_trigger(sql: &str) -> CreateTrigger {
        let stmt = parse_statements(sql).remove(0);
        let Statement::CreateTrigger(trigger) = stmt else {
            panic!("expected create trigger");
        };
        trigger
    }

    fn schema_with_trigger_function_and_rls_table() -> ParserDB {
        let schema_sql = r#"
            CREATE TABLE docs(id INTEGER PRIMARY KEY);
            ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
            CREATE FUNCTION docs_trigger_fn() RETURNS trigger AS $$
            BEGIN
                RETURN NEW;
            END;
            $$ LANGUAGE plpgsql;
        "#;
        ParserDB::from_statements(parse_statements(schema_sql), "test".to_string())
            .expect("schema should build")
    }

    #[test]
    fn missing_trigger_function_body_always_errors() {
        let schema = ParserDB::from_statements(
            parse_statements("CREATE TABLE docs(id INTEGER PRIMARY KEY);"),
            "test".to_string(),
        )
        .expect("schema should build");
        let trigger = parse_trigger(
            "CREATE TRIGGER docs_ai AFTER INSERT ON docs \
             FOR EACH ROW EXECUTE FUNCTION docs_trigger_fn()",
        );

        let err =
            trigger.translate(&schema, &Pg2SqliteOptions::default()).expect_err("should fail");
        assert!(err.to_string().contains("Trigger function"), "unexpected error: {err}");
    }

    /// SQLite has only row triggers, and `FOR EACH STATEMENT` is `near
    /// "STATEMENT": syntax error`. A row trigger cannot stand in for one: the
    /// body would run once per affected row instead of once per statement.
    #[test]
    fn statement_triggers_are_rejected() {
        for spelling in ["FOR EACH STATEMENT", "FOR STATEMENT"] {
            let trigger = parse_trigger(&format!(
                "CREATE TRIGGER docs_ai AFTER INSERT ON docs \
                 {spelling} EXECUTE FUNCTION docs_trigger_fn()"
            ));
            let err = trigger
                .translate(
                    &schema_with_trigger_function_and_rls_table(),
                    &Pg2SqliteOptions::default(),
                )
                .expect_err("a statement trigger has no SQLite form");
            assert!(
                err.to_string().contains("once per statement"),
                "the error must say what differs, got: {err}"
            );
        }
    }

    /// A transition table gives the body every row the statement touched, so a
    /// SQLite row trigger cannot stand in for it even when the PostgreSQL
    /// trigger is itself `FOR EACH ROW`. Measured on PostgreSQL 16: an
    /// `AFTER INSERT ... REFERENCING NEW TABLE AS nt FOR EACH ROW` trigger over
    /// a three row insert fires three times and sees all three rows each time.
    ///
    /// Each spelling is paired with an event PostgreSQL accepts it on, so the
    /// rejection is the translator's and not a stand-in for an invalid input.
    #[test]
    fn transition_tables_are_rejected() {
        for (event, referencing) in
            [("INSERT", "REFERENCING NEW TABLE AS nt"), ("DELETE", "REFERENCING OLD TABLE AS ot")]
        {
            let trigger = parse_trigger(&format!(
                "CREATE TRIGGER docs_a AFTER {event} ON docs \
                 {referencing} FOR EACH ROW EXECUTE FUNCTION docs_trigger_fn()"
            ));
            let err = trigger
                .translate(
                    &schema_with_trigger_function_and_rls_table(),
                    &Pg2SqliteOptions::default(),
                )
                .expect_err("SQLite has no transition tables");
            assert!(
                err.to_string().contains("transition table"),
                "the error must name the clause, got: {err}"
            );
        }
    }
}
