//! The `INSTEAD OF` triggers through which the replica writes an
//! automatically updatable view as its owner, or as the caller for a
//! `security_invoker` view, refusing with `44000` a row a view `WITH CHECK
//! OPTION` would not show.
//!
//! Each refusal PostgreSQL makes before writing is its own trigger, created
//! after the write's since SQLite fires the newest trigger first.

use pg2sqlite_runtime::write_guard::sequence_permission_denied;
use sql_traits::{
    structs::{IdentifierCase, ViewCheckOption, WrittenRelation},
    traits::{ColumnLike, DatabaseLike, RoleLike, TableLike, ViewLike},
    utils::walk::walk_mut,
};
use sqlparser::ast::{
    Assignment, AssignmentTarget, BinaryOperator, ColumnDef, ColumnOption, CreateTrigger, Cte,
    DropTrigger, Expr, Ident, ObjectName, Query, Statement, TableAlias, TableAliasColumnDef,
    TriggerEvent, TriggerPeriod, With, helpers::attached_token::AttachedToken,
};
use sqlstate::pg;

use super::{
    create_trigger::{TranslateAs, maintained_value, translate_for_writers},
    cte::unused_cte_name,
    definer,
    expr::raised_error,
    plpgsql::{PlPgSqlTranslator, TriggerFacts},
    trigger_slots,
    view_table::{SplitRoles, ViewShape, ViewTable, writes_past_replica},
    view_writes::{
        Unwritable, instead_of_takes, output_names, rewritten_base, unwritable, written_relation,
    },
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        derived_writes::Event,
        expr_helpers::{is_not_null, is_null},
        function_helpers::simple_function_expr,
        object_name::{diagnostic_relation_target, lookup_target},
        privileges::RoleTable,
        query_builder::{from_relation, plain_table_factor, single_expr_query},
        role_arms::{self, Arm},
        role_set::{RoleSet, for_roles, role_choice, role_test},
        session_variable,
        shared_helpers::ColumnRewrites,
        translator_impls::rls::{delivery_condition_expr, numbered, write_guard_condition_expr},
    },
    options::{TranslationContext, written_table_trigger},
    sqlstate::message_prefix,
};

type Role<DB> = <DB as DatabaseLike>::Role;

/// The role a write through the view runs as.
pub(super) enum Runner<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The caller, for a `security_invoker` view, a view the acting role owns,
    /// and a translation naming no acting role.
    Caller,
    /// The view's owner, a role the schema declares.
    Owner(&'s Role<DB>),
    /// A superuser, the owner of a view whose owner the schema never
    /// declares.
    Superuser,
}

/// What a role may do with each output column of a view, or each column of
/// the relation a view writes, by position.
#[derive(PartialEq, Eq)]
struct Held {
    insert: Vec<bool>,
    update: Vec<bool>,
    delete: bool,
}

impl Held {
    /// Every privilege on `width` columns.
    fn all(width: usize) -> Self {
        Self { insert: vec![true; width], update: vec![true; width], delete: true }
    }

    fn holds(&self, event: Event, position: usize) -> bool {
        let columns = match event {
            Event::Insert => &self.insert,
            Event::Update => &self.update,
            Event::Delete | Event::Truncate => return self.delete,
        };
        columns.get(position).copied().unwrap_or(false)
    }

    fn holds_any(&self, event: Event) -> bool {
        match event {
            Event::Insert => self.insert.contains(&true),
            Event::Update => self.update.contains(&true),
            Event::Delete | Event::Truncate => self.delete,
        }
    }

    fn holds_every(&self, event: Event) -> bool {
        match event {
            Event::Insert => !self.insert.contains(&false),
            Event::Update => !self.update.contains(&false),
            Event::Delete | Event::Truncate => self.delete,
        }
    }
}

/// One output column of the view, as a trigger on it reads it.
struct Output {
    /// The name, as PostgreSQL stores it.
    name: String,
    /// The column of the written relation it passes through, `None` for one
    /// the view or a view below it computes.
    written: Option<Ident>,
}

/// The outputs `names` of a view passing `columns` of the relation it reads
/// through, except those `unwritable` holds.
fn outputs(names: &[String], columns: Vec<Option<Ident>>, unwritable: &Unwritable) -> Vec<Output> {
    names
        .iter()
        .zip(columns.into_iter().chain(core::iter::repeat(None)))
        .zip(&unwritable.computed)
        .map(|((name, written), computed)| {
            Output {
                name: name.clone(),
                written: written.filter(|_| computed.is_none() && unwritable.closed.is_none()),
            }
        })
        .collect()
}

/// The view as the triggers of one command write through it.
struct Written<'s, DB: sql_traits::traits::DatabaseLike> {
    view: &'s DB::View,
    /// The view on the replica, or the table holding it there.
    sqlite_name: &'s ObjectName,
    /// The view's body its check option reads a new row back through, `None`
    /// where the view itself serves.
    checked: Option<&'s Query>,
    outputs: Vec<Output>,
    unwritable: Unwritable,
    base: WrittenRelation<'s, DB>,
    /// The relation written, as a PostgreSQL statement names it.
    relation: ObjectName,
    event: Event,
    /// `INSTEAD OF` on a view, `BEFORE` on the table holding one.
    period: TriggerPeriod,
    /// What the names of the triggers start with.
    prefix: &'s str,
}

/// The table holding the rows the server delivers some of the acting roles,
/// behind a view computing its rows for the others.
pub(super) struct DeliveredRows<'s> {
    pub(super) roles: &'s SplitRoles,
    pub(super) name: &'s ObjectName,
    /// The table's columns as SQLite declares them, one per output of the
    /// view.
    pub(super) columns: Vec<ColumnDef>,
    /// The positions of its key among them.
    pub(super) key: Vec<usize>,
}

impl<'s> DeliveredRows<'s> {
    /// The table `name` holding the rows `view` shows the roles `roles`
    /// delivers them to, after the statements creating it.
    ///
    /// # Errors
    ///
    /// Returns a refused translation of the table or of its guards.
    pub(super) fn of<DB: sql_traits::traits::DatabaseLike>(
        view: &DB::View,
        roles: &'s SplitRoles,
        name: &'s ObjectName,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<(Vec<Statement>, Self), Error> {
        let table = ViewTable::of(view, schema)?;
        let split = (&roles.delivered, true);
        let made = table.statements(view, name, split, schema, options, emit)?;
        let columns = made.iter().find_map(|statement| {
            match statement {
                Statement::CreateTable(created) => Some(created.columns.clone()),
                _ => None,
            }
        });
        let columns = columns.unwrap_or(table.columns);
        Ok((made, Self { roles, name, columns, key: table.key }))
    }
}

/// The `INSTEAD OF` triggers making the view `sqlite_name` writable on the
/// replica as PostgreSQL makes `view` writable, one set per command
/// PostgreSQL rewrites onto the relation the view reads, or refusing each
/// command on a view that is not automatically updatable. The check option
/// reads a new row back through `checked` where it is given. A role the
/// server delivers the view's rows writes the table `delivered` names, whose
/// guards then apply, and any other the relation the view reads.
///
/// # Errors
///
/// Refuses a `LOCAL` check option the replica cannot hold apart from the
/// conditions of the views underneath, a view owner bound by the policies of
/// a table other than the one the view writes, and a write that cannot be
/// translated as a trigger body, and returns the lookup errors resolving the
/// view runs into.
pub(crate) fn view_triggers<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    sqlite_name: &ObjectName,
    checked: Option<&Query>,
    delivered: Option<&DeliveredRows<'_>>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    if view.updatable_base(schema)?.is_none() {
        return Ok(not_updatable(view, sqlite_name, options));
    }
    let names = output_names(view, schema)?;
    let Some(names) = names.into_iter().collect::<Option<Vec<String>>>() else {
        return Ok(Vec::new());
    };
    if trigger_reason(view, None, schema, options)?.is_none() {
        return Ok(Vec::new());
    }
    if view.check_option() == Some(ViewCheckOption::Local) {
        refuse_local_over_conditions(view, schema)?;
    }
    let runner = runner(view, schema, options)?;
    let caller = caller_privileges(view, names.len(), schema, options)?;
    let prefix = view.stored_view_name();
    let mut triggers = Vec::new();
    for event in [Event::Insert, Event::Update, Event::Delete] {
        let Some(base) = rewritten_base(view, event, schema, options)? else { continue };
        let (relation, columns) = written_relation(&base, schema)?;
        let unwritable = unwritable(view, names.len(), event, schema, options)?;
        let outputs = outputs(&names, columns, &unwritable);
        let written = Written {
            view,
            sqlite_name,
            checked,
            outputs,
            unwritable,
            base,
            relation,
            event,
            period: TriggerPeriod::InsteadOf,
            prefix: &prefix,
        };
        triggers.extend(written.triggers(&runner, &caller, delivered, schema, options, emit)?);
    }
    Ok(triggers)
}

/// The `INSTEAD OF` triggers refusing with `55000` each command on `view`,
/// which is not automatically updatable, that no `INSTEAD OF` trigger takes,
/// as PostgreSQL's rewriter does when the write runs. SQLite refuses a write
/// to a view without a trigger in words of its own, which carry no SQLSTATE.
fn not_updatable<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    sqlite_name: &ObjectName,
    options: &TranslationContext<'_, DB>,
) -> Vec<Statement> {
    [Event::Insert, Event::Update, Event::Delete]
        .into_iter()
        .filter(|event| !instead_of_takes(view, *event, options))
        .map(|event| {
            let message = format!(
                "{}cannot {} view \"{}\"",
                message_prefix(pg::OBJECT_NOT_IN_PREREQUISITE_STATE),
                verb(event),
                view.stored_view_name()
            );
            ast_builder::trigger(
                ObjectName::from(vec![quoted(&trigger_name(
                    &view.stored_view_name(),
                    event,
                    "not_updatable",
                ))]),
                sqlite_name.clone(),
                TriggerPeriod::InsteadOf,
                command_event(event, Vec::new()),
                true,
                None,
                vec![ast_builder::raise_statement("ABORT", Some(&message), None)],
            )
        })
        .collect()
}

/// The `BEFORE` triggers refusing on `sqlite_name`, the table holding `view`
/// on the replica, the client's writes PostgreSQL refuses through the view,
/// each command's in the reverse of the order PostgreSQL refuses them. The
/// rows the server delivers pass the check option and the refusals of what
/// the view cannot write, and a write the RLS exemption function exempts
/// passes the privilege refusals. `names` are the view's output columns. A
/// client writes the table through the view where the two are `split`, and
/// the view's triggers hold it to its grants on the view.
///
/// # Errors
///
/// Refuses a check option whose condition reads a column the view does not
/// pass through or another relation, and returns the lookup errors resolving
/// the view runs into.
pub(super) fn table_guards<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    sqlite_name: &ObjectName,
    names: &[String],
    split: bool,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let runner = runner(view, schema, options)?;
    let mut guarded = view.stored_view_name().into_owned();
    let caller = if split {
        guarded.push_str(options.get_rls_table_suffix());
        Vec::new()
    } else {
        caller_privileges(view, names.len(), schema, options)?
    };
    let delivered = delivery_condition_expr(None, options);
    let mut triggers = Vec::new();
    for event in [Event::Insert, Event::Update, Event::Delete] {
        let Some(base) = view.updatable_base(schema)?.map(|base| base.relation) else {
            let message = format!(
                "{}cannot {} view \"{}\"",
                message_prefix(pg::OBJECT_NOT_IN_PREREQUISITE_STATE),
                verb(event),
                view.stored_view_name()
            );
            triggers.push(ast_builder::trigger(
                ObjectName::from(vec![quoted(&trigger_name(&guarded, event, "not_updatable"))]),
                sqlite_name.clone(),
                TriggerPeriod::Before,
                command_event(event, Vec::new()),
                true,
                None,
                vec![ast_builder::raise_statement("ABORT", Some(&message), delivered.clone())],
            ));
            continue;
        };
        let (relation, columns) = written_relation(&base, schema)?;
        let unwritable = unwritable(view, names.len(), event, schema, options)?;
        let outputs = outputs(names, columns, &unwritable);
        let written = Written {
            view,
            sqlite_name,
            checked: None,
            outputs,
            unwritable,
            base,
            relation,
            event,
            period: TriggerPeriod::Before,
            prefix: &guarded,
        };
        if event != Event::Delete
            && let Some(condition) = written.row_condition(schema)?
        {
            triggers.push(written.row_check(condition, delivered.as_ref()));
        }
        triggers.extend(written.refusals(&runner, &caller, schema, options, delivered.as_ref())?);
    }
    Ok(triggers)
}

/// What only the view's trigger applies to a write of `event` through
/// `view`, of any command when `None`: the rows it holds for some of the
/// roles alone, the check option, the owner's rights or the caller's missing
/// grant of a view on the way, with that view. `None`
/// when the static rewrite does as well and for a view whose writes land past
/// the relations the replica holds as PostgreSQL holds them.
///
/// # Errors
///
/// Returns the lookup errors resolving the views runs into.
pub(super) fn trigger_reason<'s, DB: sql_traits::traits::DatabaseLike>(
    view: &'s DB::View,
    event: Option<Event>,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(&'static str, &'s DB::View)>, Error> {
    if let ViewShape::Split(_) = ViewShape::of(view, schema, options)? {
        return Ok(Some(("the rows each acting role reads", view)));
    }
    if writes_past_replica(view, schema, options)? {
        return Ok(None);
    }
    let roles = session_variable::served_roles(schema, options)?;
    let mut written = Some(view);
    while let Some(current) = written {
        if event != Some(Event::Delete) && current.check_option().is_some() {
            return Ok(Some(("the check option", current)));
        }
        if !matches!(runner(current, schema, options)?, Runner::Caller) {
            return Ok(Some(("the owner's rights", current)));
        }
        for &role in &roles {
            let held =
                view_privileges(current, role, output_names(current, schema)?.len(), schema)?;
            let lacks = |event: Event| !held.holds_every(event);
            if event.map_or_else(
                || [Event::Insert, Event::Update, Event::Delete].into_iter().any(lacks),
                lacks,
            ) {
                return Ok(Some(("the caller's grant", current)));
            }
        }
        written = match current.updatable_base(schema)?.map(|base| base.relation) {
            Some(WrittenRelation::View { view: inner, .. }) => Some(inner),
            _ => None,
        };
    }
    Ok(None)
}

/// Refuses a view declared `WITH LOCAL CHECK OPTION` over a view that narrows
/// the rows without a check option of its own. PostgreSQL checks only the
/// outer view's condition then, and the replica reads the row back through
/// the outer view, which applies the inner condition as well.
fn refuse_local_over_conditions<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
) -> Result<(), Error> {
    let mut written = view.updatable_base(schema)?.map(|base| base.relation);
    while let Some(WrittenRelation::View { view: inner, .. }) = written {
        if inner.check_option().is_some() {
            return Ok(());
        }
        if has_condition(inner) {
            return Err(Error::forward_refusal(format!(
                "view {} is declared WITH LOCAL CHECK OPTION over view {}, whose condition \
                 PostgreSQL leaves unchecked on a write through {}. The replica checks a row by \
                 reading it back through the view, which applies every condition underneath. \
                 Declare the check option CASCADED, or give {} a check option of its own.",
                view.stored_view_name(),
                inner.stored_view_name(),
                view.stored_view_name(),
                inner.stored_view_name()
            )));
        }
        written = inner.updatable_base(schema)?.map(|base| base.relation);
    }
    Ok(())
}

/// Whether the view's definition narrows the rows it reads.
fn has_condition<T: ViewLike>(view: &T) -> bool {
    let mut body = view.definition().body.as_ref();
    while let sqlparser::ast::SetExpr::Query(inner) = body {
        body = inner.body.as_ref();
    }
    matches!(body, sqlparser::ast::SetExpr::Select(select) if select.selection.is_some())
}

/// The role a write through `view` runs as, the owner where only some of the
/// acting roles the translation serves own it, for whom it is the caller.
pub(super) fn runner<'s, DB: sql_traits::traits::DatabaseLike>(
    view: &'s DB::View,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Runner<'s, DB>, Error> {
    if view.is_security_invoker() {
        return Ok(Runner::Caller);
    }
    let roles = session_variable::served_roles(schema, options)?;
    Ok(match view.owner(schema)?.and_then(|name| schema.role(name)) {
        Some(owner) if roles.iter().all(|role| role.name() == owner.name()) => Runner::Caller,
        Some(owner) => Runner::Owner(owner),
        None if roles.is_empty() => Runner::Caller,
        None => Runner::Superuser,
    })
}

/// What each acting role the translation serves holds on the view's output
/// columns, the roles holding the same together, empty without an acting role,
/// which holds every privilege.
fn caller_privileges<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    width: usize,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<(RoleSet, Held)>, Error> {
    let roles = session_variable::served_roles(schema, options)?;
    let mut privileges: Vec<(RoleSet, Held)> = Vec::new();
    for (position, &role) in roles.iter().enumerate() {
        let held = view_privileges(view, role, width, schema)?;
        let at = privileges.iter().position(|(_, listed)| *listed == held).unwrap_or_else(|| {
            privileges.push((RoleSet::empty(roles.len()), held));
            privileges.len() - 1
        });
        privileges[at].0.insert(position);
    }
    Ok(privileges)
}

/// The roles writes through the schema's automatically updatable views run
/// as in place of the caller, each view's owner, and whether one runs as a
/// superuser.
///
/// # Errors
///
/// Returns the lookup errors resolving a view runs into.
pub(super) fn view_owners<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(Vec<&'s Role<DB>>, bool), Error> {
    let mut roles = Vec::new();
    let mut superuser = false;
    for view in schema.views() {
        if view.updatable_base(schema)?.is_none() {
            continue;
        }
        match runner(view, schema, options)? {
            Runner::Caller => {}
            Runner::Owner(owner) => roles.push(owner),
            Runner::Superuser => superuser = true,
        }
    }
    Ok((roles, superuser))
}

/// Whether a view writes the relation `name`, `table` when it is one, with the
/// privileges of a role other than the caller.
///
/// # Errors
///
/// Returns the lookup errors resolving a view runs into.
pub(super) fn written_past_caller<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    table: Option<&DB::Table>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let name = trigger_slots::folded(name);
    for view in schema.views() {
        let Some(base) = view.updatable_base(schema)? else { continue };
        let written = match base.relation {
            WrittenRelation::Table { table: written, .. }
            | WrittenRelation::ForeignTable { table: written, .. } => {
                table.is_some_and(|table| core::ptr::eq(table, written))
            }
            WrittenRelation::View { view: written, .. } => {
                table.is_none() && written.stored_view_name() == name.as_str()
            }
        };
        if written && !matches!(runner(view, schema, options)?, Runner::Caller) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What `role` holds on the output columns of `view`, `width` of them.
fn view_privileges<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    role: &Role<DB>,
    width: usize,
    schema: &DB,
) -> Result<Held, Error> {
    let held = view.privileges(role, schema)?;
    Ok(Held {
        insert: (0..width).map(|position| held.insert.on_column(position)).collect(),
        update: (0..width).map(|position| held.update.on_column(position)).collect(),
        delete: held.delete,
    })
}

/// Each default of the table an insert through `view` lands on that an acting
/// role may not draw, with the sequence it draws from, the roles that may not
/// and the output column passing it through, `None` for one the view leaves
/// out. PostgreSQL draws a default as the caller, whoever the write runs as.
///
/// # Errors
///
/// Returns the lookup errors resolving the views runs into.
pub(super) fn undrawn_outputs<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<(Option<usize>, String, RoleSet)>, Error> {
    let mut outer: Vec<Option<usize>> = (0..output_names(view, schema)?.len()).map(Some).collect();
    let mut level = view;
    loop {
        let Some(base) = level.updatable_base(schema)? else { return Ok(Vec::new()) };
        match base.relation {
            WrittenRelation::View { view: inner, columns, .. } => {
                outer = (0..output_names(inner, schema)?.len())
                    .map(|inner_position| {
                        columns
                            .iter()
                            .position(|written| *written == Some(inner_position))
                            .and_then(|position| outer.get(position).copied().flatten())
                    })
                    .collect();
                level = inner;
            }
            WrittenRelation::Table { table, columns, .. } => {
                let grants = RoleTable::acting(table, schema, options)?;
                return Ok(grants
                    .undrawn_defaults()
                    .map(|(column, sequence, refused)| {
                        let position = columns
                            .iter()
                            .position(|written| {
                                written.is_some_and(|written| {
                                    written.column_name().eq_ignore_ascii_case(column)
                                })
                            })
                            .and_then(|position| outer.get(position).copied().flatten());
                        (position, sequence.to_owned(), refused.clone())
                    })
                    .collect());
            }
            WrittenRelation::ForeignTable { .. } => return Ok(Vec::new()),
        }
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Written<'_, DB> {
    /// The triggers of the command, the write's first and the refusals after
    /// it in the reverse of the order PostgreSQL makes them.
    fn triggers(
        &self,
        runner: &Runner<'_, DB>,
        caller: &[(RoleSet, Held)],
        delivered: Option<&DeliveredRows<'_>>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, Error> {
        let mut triggers = Vec::new();
        let body = if delivered.is_some() && writes_past_replica(self.view, schema, options)? {
            let message = format!(
                "{}cannot {} view \"{}\" on the replica, which holds no relation the write lands on",
                message_prefix(pg::FEATURE_NOT_SUPPORTED),
                verb(self.event),
                self.view.stored_view_name()
            );
            Some(vec![ast_builder::raise_statement("ABORT", Some(&message), None)])
        } else {
            self.body(runner, schema, options, emit)?
        };
        if let Some(body) = body {
            let computing = delivered.and_then(|rows| role_test(&rows.roles.viewed, options));
            triggers.push(self.trigger("", Vec::new(), computing, body));
        }
        if let Some(rows) = delivered {
            let held = self
                .running_privileges(runner, schema)?
                .unwrap_or_else(|| Held::all(self.outputs.len()));
            if let Some(write) = self.write_delivered(rows, &held) {
                let receiving = role_test(&rows.roles.delivered, options);
                triggers.push(self.trigger("delivered", Vec::new(), receiving, vec![write]));
            }
        }
        triggers.extend(self.refusals(runner, caller, schema, options, None)?);
        Ok(triggers)
    }

    /// The refusals of the command in the reverse of the order PostgreSQL
    /// makes them, those of a column the view computes holding only when
    /// `computed_guard` does.
    fn refusals(
        &self,
        runner: &Runner<'_, DB>,
        caller: &[(RoleSet, Held)],
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        computed_guard: Option<&Expr>,
    ) -> Result<Vec<Statement>, Error> {
        let mut triggers: Vec<Statement> =
            self.sequence_refusal(schema, options)?.into_iter().collect();
        if let Some(held) = self.running_privileges(runner, schema)? {
            triggers.extend(self.refusal(
                "owner_grant",
                |position| {
                    self.outputs[position].written.is_some() && !held.holds(self.event, position)
                },
                !held.holds_any(self.event),
                &relation_denied(&self.base),
                write_guard_condition_expr(None, options).as_ref(),
            ));
        }
        let owners =
            if caller.is_empty() { Vec::new() } else { definer::definer_owners(schema, options)? };
        for (index, (roles, held)) in
            caller.iter().filter(|(_, held)| !held.holds_every(self.event)).enumerate()
        {
            let outside = definer::unless_running(
                write_guard_condition_expr(for_roles(roles, None, options), options),
                &owners,
            );
            triggers.extend(self.refusal(
                &numbered("grant".to_owned(), index),
                |position| !held.holds(self.event, position),
                !held.holds_any(self.event),
                &format!(
                    "{}permission denied for view {}",
                    message_prefix(pg::INSUFFICIENT_PRIVILEGE),
                    self.view.stored_view_name()
                ),
                outside.as_ref(),
            ));
        }
        if self.event != Event::Delete {
            let verb = verb(self.event);
            if let Some(closed) = &self.unwritable.closed {
                let message = format!(
                    "{}cannot {verb} view \"{closed}\"",
                    message_prefix(pg::OBJECT_NOT_IN_PREREQUISITE_STATE),
                );
                triggers.extend(self.refusal(
                    "not_updatable",
                    |_| false,
                    true,
                    &message,
                    computed_guard,
                ));
            }
            // PostgreSQL names the outermost view first, and the first of its
            // columns the write reaches.
            let mut computed: Vec<_> = self
                .unwritable
                .computed
                .iter()
                .enumerate()
                .filter_map(|(position, computed)| Some((computed.as_ref()?, position)))
                .collect();
            computed.sort_unstable_by(|left, right| right.cmp(left));
            for (output, position) in computed {
                let message = format!(
                    "{}cannot {verb} column \"{}\" of view \"{}\"",
                    message_prefix(pg::FEATURE_NOT_SUPPORTED),
                    output.name.as_ref().unwrap_or(&self.outputs[position].name),
                    output.view
                );
                triggers.extend(self.refusal(
                    &format!("computed_{position}"),
                    |listed| listed == position,
                    false,
                    &message,
                    computed_guard,
                ));
            }
        }
        Ok(triggers)
    }

    /// The refusal of an insert drawing a default from a sequence the caller
    /// may not advance, the last PostgreSQL makes, as it builds the row.
    /// `None` when the caller may draw every default. The trigger sees an
    /// omitted column as `NULL`, and a column the view leaves out always
    /// draws.
    fn sequence_refusal(
        &self,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Option<Statement>, Error> {
        if self.event != Event::Insert {
            return Ok(None);
        }
        let enforced = write_guard_condition_expr(None, options);
        let raises: Vec<Statement> = undrawn_outputs(self.view, schema, options)?
            .into_iter()
            .map(|(position, sequence, refused)| {
                let drawn = position
                    .map(|position| is_null(new_column("NEW", &self.outputs[position].name)));
                ast_builder::raise_statement(
                    "ABORT",
                    Some(&sequence_permission_denied(&sequence)),
                    and(enforced.clone(), for_roles(&refused, drawn, options)),
                )
            })
            .collect();
        Ok((!raises.is_empty()).then(|| self.trigger("sequence", Vec::new(), None, raises)))
    }

    /// The write of the command on the table holding the rows the server
    /// delivers, of every column the view passes through that `held` lets the
    /// role the write runs as write, `None` for none. An insert leaving a
    /// column out takes its default.
    fn write_delivered(&self, rows: &DeliveredRows<'_>, held: &Held) -> Option<Statement> {
        let column = |position: usize| rows.columns[position].name.clone();
        let written: Vec<usize> = (0..self.outputs.len())
            .filter(|position| {
                self.outputs[*position].written.is_some() && held.holds(self.event, *position)
            })
            .collect();
        if self.event != Event::Delete && written.is_empty() {
            return None;
        }
        let keyed = || {
            rows.key
                .iter()
                .map(|position| {
                    Expr::IsNotDistinctFrom(
                        Box::new(Expr::Identifier(column(*position))),
                        Box::new(new_column("OLD", &self.outputs[*position].name)),
                    )
                })
                .reduce(|left, right| {
                    Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::And,
                        right: Box::new(right),
                    }
                })
        };
        let named = |position: usize| ObjectName::from(vec![column(position)]);
        let value = |position: usize| new_column("NEW", &self.outputs[position].name);
        Some(match self.event {
            Event::Insert => {
                let values = written
                    .iter()
                    .map(|position| {
                        let default = rows.columns[*position].options.iter().find_map(|option| {
                            match &option.option {
                                ColumnOption::Default(default) => Some(default.clone()),
                                _ => None,
                            }
                        });
                        match default {
                            Some(default) => {
                                simple_function_expr(
                                    "COALESCE",
                                    vec![value(*position), default],
                                    None,
                                )
                            }
                            None => value(*position),
                        }
                    })
                    .collect();
                ast_builder::insert(
                    rows.name.clone(),
                    written.iter().map(|position| named(*position)).collect(),
                    ast_builder::values(vec![values]),
                )
            }
            Event::Update => {
                let assignments = written
                    .iter()
                    .map(|position| {
                        Assignment {
                            target: AssignmentTarget::ColumnName(named(*position)),
                            value: value(*position),
                        }
                    })
                    .collect();
                ast_builder::update(rows.name.clone(), assignments, keyed())
            }
            Event::Delete | Event::Truncate => ast_builder::delete(rows.name.clone(), keyed()),
        })
    }

    /// The trigger of the command named `suffix` after the view, firing for
    /// an update of `columns` or of any column when empty, where `condition`
    /// holds, running `statements`.
    fn trigger(
        &self,
        suffix: &str,
        columns: Vec<Ident>,
        condition: Option<Expr>,
        statements: Vec<Statement>,
    ) -> Statement {
        ast_builder::trigger(
            ObjectName::from(vec![Ident::with_quote(
                '"',
                trigger_name(self.prefix, self.event, suffix),
            )]),
            self.sqlite_name.clone(),
            self.period,
            self.trigger_event(columns),
            true,
            condition,
            statements,
        )
    }

    fn trigger_event(&self, columns: Vec<Ident>) -> TriggerEvent {
        command_event(self.event, columns)
    }

    /// The condition the check options PostgreSQL applies to a row written
    /// through the view test, over the row's own columns as `NEW` holds them,
    /// `None` when no check option applies. A condition holds under a view's
    /// own check option, and under one `CASCADED` on a view above it.
    ///
    /// # Errors
    ///
    /// Refuses a condition reading a column the view does not pass through
    /// or another relation, since the row holds no value of either, and
    /// returns the lookup errors resolving the views runs into.
    fn row_condition(&self, schema: &DB) -> Result<Option<Expr>, Error> {
        let mut names: Vec<Option<String>> =
            self.outputs.iter().map(|output| Some(output.name.clone())).collect();
        let mut level = self.view;
        let mut cascaded = false;
        let mut conditions = Vec::new();
        loop {
            let option = level.check_option();
            cascaded |= option == Some(ViewCheckOption::Cascaded);
            let Some(base) = level.updatable_base(schema)? else { break };
            if let Some(condition) = base.condition.filter(|_| cascaded || option.is_some()) {
                conditions.push(self.over_row(condition, &base.relation, &names, level, schema)?);
            }
            let WrittenRelation::View { view: inner, columns, .. } = base.relation else { break };
            let width = output_names(inner, schema)?.len();
            names = (0..width)
                .map(|inner_position| {
                    columns
                        .iter()
                        .position(|written| *written == Some(inner_position))
                        .and_then(|position| names.get(position).cloned().flatten())
                })
                .collect();
            level = inner;
        }
        Ok(conditions.into_iter().reduce(|left, right| {
            Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(left))),
                op: BinaryOperator::And,
                right: Box::new(Expr::Nested(Box::new(right))),
            }
        }))
    }

    /// `condition`, `level`'s over `relation`, with each column it reads
    /// replaced by the `NEW` column of `names` its output passes it through
    /// as, `names` naming one per output column of `level`.
    fn over_row(
        &self,
        condition: &Expr,
        relation: &WrittenRelation<'_, DB>,
        names: &[Option<String>],
        level: &DB::View,
        schema: &DB,
    ) -> Result<Expr, Error> {
        if let Some(read) = crate::impls::scoped_relations::relation_occurrences(condition).first()
        {
            let target = lookup_target(read);
            let spelled = target.map(|target| diagnostic_relation_target(schema, &target));
            let read = spelled.transpose()?.unwrap_or_else(|| read.clone());
            return Err(Error::forward_refusal(format!(
                "the check option of view {} reads {read}, which a row written through view {} \
                 does not hold, so the replica holding the view as a table cannot check the row. \
                 Test only the columns the view passes through.",
                level.stored_view_name(),
                self.view.stored_view_name()
            )));
        }
        let passed = |position: usize| names.get(position).cloned().flatten();
        let mut replacements = Vec::new();
        match relation {
            WrittenRelation::Table { columns, condition_columns, .. }
            | WrittenRelation::ForeignTable { columns, condition_columns, .. } => {
                for (index, column) in condition_columns {
                    let name = columns
                        .iter()
                        .position(|written| {
                            written.is_some_and(|written| core::ptr::eq(written, *column))
                        })
                        .and_then(passed)
                        .ok_or_else(|| {
                            hidden_condition_column(level, self.view, column.column_name())
                        })?;
                    replacements.push((*index, new_column("NEW", &name)));
                }
            }
            WrittenRelation::View { view: inner, columns, condition_columns } => {
                let inner_names = output_names(*inner, schema)?;
                for (index, inner_position) in condition_columns {
                    let name = columns
                        .iter()
                        .position(|written| *written == Some(*inner_position))
                        .and_then(passed)
                        .ok_or_else(|| {
                            let column = inner_names
                                .get(*inner_position)
                                .cloned()
                                .flatten()
                                .unwrap_or_default();
                            hidden_condition_column(level, self.view, &column)
                        })?;
                    replacements.push((*index, new_column("NEW", &name)));
                }
            }
        }
        let mut rewritten = condition.clone();
        let _: core::ops::ControlFlow<()> =
            walk_mut(&mut rewritten, &mut PreOrderReplacements { position: 0, replacements });
        Ok(crate::impls::scope_context::stored_spelling(rewritten))
    }

    /// The trigger refusing with `44000` a row `condition` does not admit,
    /// `delivered` holding.
    fn row_check(&self, condition: Expr, delivered: Option<&Expr>) -> Statement {
        let message = format!(
            "{}new row violates check option for view \"{}\"",
            message_prefix(pg::WITH_CHECK_OPTION_VIOLATION),
            self.view.stored_view_name()
        );
        let violated = Expr::IsNotTrue(Box::new(Expr::Nested(Box::new(condition))));
        self.trigger(
            "check",
            Vec::new(),
            None,
            vec![ast_builder::raise_statement(
                "ABORT",
                Some(&message),
                and(delivered.cloned(), Some(violated)),
            )],
        )
    }
}

fn command_event(event: Event, columns: Vec<Ident>) -> TriggerEvent {
    match event {
        Event::Insert => TriggerEvent::Insert,
        Event::Update => TriggerEvent::Update(columns),
        Event::Delete | Event::Truncate => TriggerEvent::Delete,
    }
}

const fn verb(event: Event) -> &'static str {
    match event {
        Event::Insert => "insert into",
        Event::Update => "update",
        Event::Delete | Event::Truncate => "delete from",
    }
}

/// The refusal of a check option of `level`, reached through `view`, whose
/// condition reads `column`, which `view` does not pass through.
fn hidden_condition_column<T: ViewLike>(level: &T, view: &T, column: &str) -> Error {
    Error::forward_refusal(format!(
        "the check option of view {} reads column {column}, which view {} does not pass \
         through, so the replica holding the view as a table cannot check a row written \
         through it. Pass {column} through the view, or test only the columns it passes \
         through.",
        level.stored_view_name(),
        view.stored_view_name()
    ))
}

/// Replaces the expressions at the positions of a pre-order walk, each a
/// column reference, which holds no expression of its own, so the walk's
/// count is the same with the replacement in place.
struct PreOrderReplacements {
    position: usize,
    replacements: Vec<(usize, Expr)>,
}

impl sqlparser::ast::VisitorMut for PreOrderReplacements {
    type Break = ();

    fn pre_visit_expr(&mut self, expression: &mut Expr) -> core::ops::ControlFlow<()> {
        if let Some((_, replacement)) =
            self.replacements.iter().find(|(position, _)| *position == self.position)
        {
            *expression = replacement.clone();
        }
        self.position += 1;
        core::ops::ControlFlow::Continue(())
    }
}

/// What `translate` answers for the acting roles, raising PostgreSQL's refusal
/// when one of them it denies evaluates it.
///
/// # Errors
///
/// Fails as [`role_arms::per_role`] does, a denial of every role included.
fn raising_denials<DB: sql_traits::traits::DatabaseLike>(
    translate: &TranslateAs<'_, DB>,
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let arms = role_arms::per_role(None, options, &mut |_| {}, translate)?;
    let mut denied = arms
        .into_iter()
        .filter_map(|(roles, arm)| {
            match arm {
                Arm::Denied(message) => Some((roles, raised_error(&message))),
                Arm::Answer(_) => None,
            }
        })
        .peekable();
    let Some((refused, _)) = denied.peek() else { return translate(options, emit) };
    let every = refused.every();
    let denied: Vec<_> = denied.collect();
    let answered = denied.iter().fold(every, |held, (roles, _)| held.without(roles));
    let answer = translate(&role_arms::in_force_among(&answered, options), emit)?;
    Ok(denied
        .into_iter()
        .fold(answer, |otherwise, (roles, raise)| role_choice(&roles, &raise, otherwise, options)))
}

/// What the name standing for a default an insert draws starts with.
const DRAWN_DEFAULT: &str = "pg2sqlite_drawn_default_";

/// Replaces each name standing for a default with what it reads.
struct DrawnDefaults<'d>(&'d [(String, Expr)]);

impl sqlparser::ast::VisitorMut for DrawnDefaults<'_> {
    type Break = ();

    fn post_visit_expr(&mut self, expression: &mut Expr) -> core::ops::ControlFlow<()> {
        if let Expr::Identifier(name) = expression
            && let Some((_, read)) = self.0.iter().find(|(drawn, _)| *drawn == name.value)
        {
            *expression = read.clone();
        }
        core::ops::ControlFlow::Continue(())
    }
}

/// The name of the generated trigger of `event` on the relation named
/// `prefix`, named `suffix`.
fn trigger_name(prefix: &str, event: Event, suffix: &str) -> String {
    let event = match event {
        Event::Insert => "insert",
        Event::Update => "update",
        Event::Delete | Event::Truncate => "delete",
    };
    let mut name = format!("{prefix}_view_{event}");
    if !suffix.is_empty() {
        name.push('_');
        name.push_str(suffix);
    }
    name
}

/// Replaces the generated triggers that `trigger`, an `INSTEAD OF` trigger on
/// a view, changes by being there: those of the view, whose writes PostgreSQL
/// then hands that trigger alone, and those of each view already created that
/// writes through it.
///
/// # Errors
///
/// Fails as generating the triggers of those views does.
pub(crate) fn rewritten_by<DB: sql_traits::traits::DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    if trigger.period != Some(TriggerPeriod::InsteadOf) {
        return Ok(Vec::new());
    }
    if trigger.or_replace {
        return restored_on(&trigger.table_name, schema, options);
    }
    let Some(target) = super::view_writes::resolve_view(&trigger.table_name, schema)? else {
        return Ok(Vec::new());
    };
    let created = written_table_trigger(trigger);
    let others: Vec<_> = options
        .live_table_triggers()
        .iter()
        .filter(|live| live.table != created.table || live.folded_name != created.folded_name)
        .cloned()
        .collect();
    let without = options.with_table_triggers(&others);
    let mut statements = Vec::new();
    for view in written_through(target, schema, options)? {
        let before = generated_triggers(view, schema, &without)?;
        let after = generated_triggers(view, schema, options)?;
        for event in trigger.events.iter().map(Event::of) {
            let fired = |generated: &&CreateTrigger| {
                generated.events.iter().any(|fires| Event::of(fires) == event)
            };
            let replaced: Vec<_> = before.iter().filter(fired).collect();
            let generated: Vec<_> = after.iter().filter(fired).collect();
            if replaced != generated {
                statements.extend(replaced.into_iter().map(dropped));
                statements.extend(generated.into_iter().cloned().map(Statement::CreateTrigger));
            }
        }
    }
    Ok(statements)
}

/// Generates again the triggers of the view `name` and of each view already
/// created that writes through it, once an `INSTEAD OF` trigger of `name` is
/// dropped or replaced. None when `name` is no view.
///
/// # Errors
///
/// Fails as generating the triggers of those views does.
pub(crate) fn restored_on<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let Some(target) = super::view_writes::resolve_view(name, schema)? else {
        return Ok(Vec::new());
    };
    let without = options.with_table_triggers(&[]);
    let mut statements = Vec::new();
    for view in written_through(target, schema, options)? {
        let own = generated_triggers(view, schema, &without)?;
        let generated = generated_triggers(view, schema, options)?;
        // A view passing on computed columns alone is written only while a
        // trigger below takes the write, so neither set names every trigger.
        let gained = generated.iter().filter(|each| own.iter().all(|own| own.name != each.name));
        statements.extend(own.iter().chain(gained).map(dropped));
        statements.extend(generated.into_iter().map(Statement::CreateTrigger));
    }
    Ok(statements)
}

/// The views the script holds here that write through `target`, itself
/// included.
///
/// # Errors
///
/// Returns the lookup errors resolving the views runs into.
fn written_through<'s, DB: sql_traits::traits::DatabaseLike>(
    target: &DB::View,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<&'s DB::View>, Error> {
    let existing = options.written_schema().unwrap_or(schema);
    let mut views = Vec::new();
    for view in schema.views() {
        if writes_through(view, target, schema)?
            && existing.view_by_target(view.target_name(), IdentifierCase::AsWritten)?.is_some()
        {
            views.push(view);
        }
    }
    Ok(views)
}

/// The drop of `trigger`, a generated one that may be gone.
fn dropped(trigger: &CreateTrigger) -> Statement {
    Statement::DropTrigger(DropTrigger {
        if_exists: true,
        trigger_name: trigger.name.clone(),
        table_name: None,
        option: None,
    })
}

/// Whether `view` is `target` or a view above it a write passes down to it
/// from.
fn writes_through<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    target: &DB::View,
    schema: &DB,
) -> Result<bool, Error> {
    let mut current = view;
    while !core::ptr::eq(current, target) {
        let Some(WrittenRelation::View { view: below, .. }) =
            current.updatable_base(schema)?.map(|base| base.relation)
        else {
            return Ok(false);
        };
        current = below;
    }
    Ok(true)
}

/// Every trigger the creation of `view` generates, in its order, on the view
/// and on the table holding its delivered rows. Their warnings were reported
/// there.
///
/// # Errors
///
/// Fails as creating the view does.
fn generated_triggers<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<CreateTrigger>, Error> {
    let emit = &mut |_| {};
    let sqlite_name = super::view_table::sqlite_name(view, schema)?;
    let split = match ViewShape::of(view, schema, options)? {
        ViewShape::Off => return Ok(Vec::new()),
        ViewShape::Table(roles) => {
            let table = ViewTable::of(view, schema)?;
            let held = (&roles, false);
            return Ok(only_triggers(table.statements(
                view,
                &sqlite_name,
                held,
                schema,
                options,
                emit,
            )?));
        }
        ViewShape::Split(roles) => {
            Some((roles, super::view_table::delivered_name(view, schema, options)?))
        }
        ViewShape::View => None,
    };
    let computing = split.as_ref().map(|(roles, _)| roles.computing(options));
    let options = computing.as_ref().unwrap_or(options);
    let (mut statements, delivered) = match &split {
        Some((roles, name)) => {
            let (made, rows) = DeliveredRows::of(view, roles, name, schema, options, emit)?;
            (made, Some(rows))
        }
        None => (Vec::new(), None),
    };
    let checked = if view.check_option().is_some() {
        super::create_view::stored_checked_body(view, schema, options)?
    } else {
        None
    };
    statements.extend(view_triggers(
        view,
        &sqlite_name,
        checked.as_ref(),
        delivered.as_ref(),
        schema,
        options,
        emit,
    )?);
    Ok(only_triggers(statements))
}

/// The triggers `statements` create.
fn only_triggers(statements: Vec<Statement>) -> Vec<CreateTrigger> {
    statements
        .into_iter()
        .filter_map(|statement| {
            match statement {
                Statement::CreateTrigger(trigger) => Some(trigger),
                _ => None,
            }
        })
        .collect()
}

impl<DB: sql_traits::traits::DatabaseLike> Written<'_, DB> {
    /// The trigger refusing with `message` a write reaching an output column
    /// `refused` picks, or every write when `whole`, `guard` holding.
    ///
    /// An update reaches the columns it assigns, which `UPDATE OF` names. An
    /// insert hands the trigger an omitted column as `NULL`, so only a value
    /// tells a supplied column apart. A delete reaches no column.
    fn refusal(
        &self,
        suffix: &str,
        refused: impl Fn(usize) -> bool,
        whole: bool,
        message: &str,
        guard: Option<&Expr>,
    ) -> Option<Statement> {
        let positions: Vec<usize> =
            (0..self.outputs.len()).filter(|position| refused(*position)).collect();
        let raise = |condition: Option<Expr>| {
            vec![ast_builder::raise_statement(
                "ABORT",
                Some(message),
                and(guard.cloned(), condition),
            )]
        };
        if whole {
            return Some(self.trigger(suffix, Vec::new(), None, raise(None)));
        }
        if positions.is_empty() || self.event == Event::Delete {
            return None;
        }
        Some(match self.event {
            Event::Update => {
                let columns = positions
                    .iter()
                    .map(|position| quoted(&self.outputs[*position].name))
                    .collect();
                self.trigger(suffix, columns, None, raise(None))
            }
            Event::Insert | Event::Delete | Event::Truncate => {
                let supplied = positions
                    .iter()
                    .map(|position| is_not_null(new_column("NEW", &self.outputs[*position].name)))
                    .reduce(|left, right| {
                        Expr::BinaryOp {
                            left: Box::new(left),
                            op: BinaryOperator::Or,
                            right: Box::new(right),
                        }
                    });
                self.trigger(
                    suffix,
                    Vec::new(),
                    None,
                    raise(supplied.map(|supplied| Expr::Nested(Box::new(supplied)))),
                )
            }
        })
    }

    /// What the role the write runs as holds on the columns of the written
    /// relation each output column writes, `None` when the relation's own
    /// guards hold the caller to its privileges or every privilege holds.
    fn running_privileges(
        &self,
        runner: &Runner<'_, DB>,
        schema: &DB,
    ) -> Result<Option<Held>, Error> {
        let Runner::Owner(owner) = runner else { return Ok(None) };
        let held = match &self.base {
            WrittenRelation::Table { table, columns, .. }
            | WrittenRelation::ForeignTable { table, columns, .. } => {
                let grants = RoleTable::of(*table, Some(*owner), schema)?;
                let column = |position: usize| {
                    columns.get(position).copied().flatten().map(ColumnLike::column_name)
                };
                Held {
                    insert: (0..self.outputs.len())
                        .map(|position| column(position).is_some_and(|name| grants.inserts(name)))
                        .collect(),
                    update: (0..self.outputs.len())
                        .map(|position| column(position).is_some_and(|name| grants.updates(name)))
                        .collect(),
                    delete: grants.deletes(),
                }
            }
            WrittenRelation::View { view: inner, columns, .. } => {
                let width = output_names(*inner, schema)?.len();
                let inner_held = view_privileges(*inner, *owner, width, schema)?;
                let reaches = |held: &[bool], position: usize| {
                    columns
                        .get(position)
                        .copied()
                        .flatten()
                        .is_some_and(|inner| held.get(inner).copied().unwrap_or(false))
                };
                Held {
                    insert: (0..self.outputs.len())
                        .map(|position| reaches(&inner_held.insert, position))
                        .collect(),
                    update: (0..self.outputs.len())
                        .map(|position| reaches(&inner_held.update, position))
                        .collect(),
                    delete: inner_held.delete,
                }
            }
        };
        Ok(Some(held))
    }

    /// The statements of the write's trigger, `None` when it writes no
    /// column: the write PostgreSQL makes on the relation, as the role it
    /// runs as, then the check option's read back.
    fn body(
        &self,
        runner: &Runner<'_, DB>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Option<Vec<Statement>>, Error> {
        let key = self.key(schema)?;
        let held = self
            .running_privileges(runner, schema)?
            .unwrap_or_else(|| Held::all(self.outputs.len()));
        let mut drawn = Vec::new();
        let write = match (self.event, &key) {
            (Event::Insert, _) => self.insert(&held, runner, &mut drawn, schema, options, emit)?,
            (Event::Update, Some(key)) => self.update(&held, key),
            (Event::Delete | Event::Truncate, Some(key)) => {
                Some(format!("DELETE FROM {} WHERE {}", self.relation, self.identity(key)))
            }
            (Event::Update | Event::Delete | Event::Truncate, None) => {
                let message = format!(
                    "{}cannot {} view \"{}\" because it does not pass every column of the primary \
                     key of {} through, so the replica cannot tell which row to write",
                    message_prefix(pg::FEATURE_NOT_SUPPORTED),
                    if self.event == Event::Update { "update" } else { "delete from" },
                    self.view.stored_view_name(),
                    crate::impls::object_name::diagnostic_relation_name(schema, &self.base)?
                );
                return Ok(Some(vec![ast_builder::raise_statement("ABORT", Some(&message), None)]));
            }
        };
        let Some(write) = write else { return Ok(None) };
        let mut statements = self.run(&write, key.as_deref(), runner, schema, options, emit)?;
        for statement in &mut statements {
            let _: core::ops::ControlFlow<()> = walk_mut(statement, &mut DrawnDefaults(&drawn));
        }
        if self.view.check_option().is_some() && self.event != Event::Delete {
            statements.push(self.check(key.as_deref(), schema)?);
        }
        Ok(Some(statements))
    }

    /// `write`, a PL/pgSQL statement, translated as a trigger body on the view
    /// running as `runner`. Where the policies of the table it lands on bind
    /// the view's owner, the body holds the row `key` picks to them.
    fn run(
        &self,
        write: &str,
        key: Option<&[(usize, Ident)]>,
        runner: &Runner<'_, DB>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, Error> {
        let returned = if self.event == Event::Delete { "OLD" } else { "NEW" };
        let text = format!("BEGIN {write}; RETURN {returned}; END");
        let block = sqlparser_plpgsql::embedded::embedded_sql(&text).map_err(|error| {
            Error::forward_refusal(format!(
                "the write through view {} does not parse: {error}",
                self.view.stored_view_name()
            ))
        })?;
        let view_name = self.view.stored_view_name().into_owned();
        let events = [self.trigger_event(Vec::new())];
        let facts = TriggerFacts {
            events: events.to_vec(),
            table: Some(view_name.clone()),
            maintenance_refusal: None,
            period: None,
            skip_clears: None,
        };
        let function = format!("{view_name} view write");
        let owner = match runner {
            Runner::Caller => {
                return PlPgSqlTranslator::translate_body(
                    &function,
                    block,
                    facts,
                    None,
                    schema,
                    &options.with_trigger_events(&events),
                    emit,
                );
            }
            Runner::Owner(owner) => definer::ActionOwner::Declared(*owner),
            Runner::Superuser => definer::ActionOwner::Undeclared,
        };
        let running_as = options.with_running_as(owner);
        let mut translated = PlPgSqlTranslator::translate_body(
            &function,
            block,
            facts,
            None,
            schema,
            &running_as.with_trigger_events(&events),
            &mut *emit,
        )?;
        let bound = if let Some(role) = owner.declared() {
            let bound = self.bound_table(role, schema)?;
            if let Some(table) = bound {
                let write = super::rls::OwnerWrite {
                    table,
                    owner: role,
                    event: self.event,
                    existing: key
                        .and_then(|key| self.keyed(key, "OLD", |(_, column)| column.clone())),
                    written: key
                        .and_then(|key| self.keyed(key, "NEW", |(_, column)| column.clone())),
                };
                let (before, after) = write.guards(schema, options, emit)?;
                translated = before.into_iter().chain(translated).chain(after).collect();
            }
            bound
        } else {
            None
        };
        let refusal = |table: &DB::Table| {
            (!bound.is_some_and(|bound| core::ptr::eq(bound, table))).then(|| {
                format!(
                    "view '{view_name}' reaches table '{}' as its owner '{}', whom that table's \
                     row-level security policies bind. The translation applies the owner's \
                     policies only to the table the view writes. Make the owner the table's \
                     owner or a BYPASSRLS role, or declare the view WITH (security_invoker = \
                     true).",
                    table.table_name(),
                    owner.name()
                )
            })
        };
        definer::run_through_view(owner, translated, &refusal, schema, options)
    }

    /// The table the write lands on when its row-level security policies bind
    /// `owner`, the view's owner, whose policies the trigger applies itself.
    fn bound_table(&self, owner: &Role<DB>, schema: &DB) -> Result<Option<&DB::Table>, Error> {
        let WrittenRelation::Table { table, .. } = &self.base else { return Ok(None) };
        Ok((table.has_row_level_security(schema)? && !definer::exempts(*table, owner, schema))
            .then_some(*table))
    }

    /// The condition picking by `key` the row of the relation `row`, `OLD`
    /// or `NEW`, stands for, naming each key column as `column` does. An
    /// insert omitting its single key column picks the key it drew. `None` for
    /// an empty key.
    fn keyed(
        &self,
        key: &[(usize, Ident)],
        row: &str,
        column: impl Fn(&(usize, Ident)) -> Ident,
    ) -> Option<Expr> {
        let drawn = row == "NEW" && self.event == Event::Insert && key.len() == 1;
        key.iter()
            .map(|entry| {
                let mut written = new_column(row, &self.outputs[entry.0].name);
                if drawn {
                    written = simple_function_expr(
                        "COALESCE",
                        vec![written, simple_function_expr("last_insert_rowid", Vec::new(), None)],
                        None,
                    );
                }
                Expr::IsNotDistinctFrom(
                    Box::new(Expr::Identifier(column(entry))),
                    Box::new(written),
                )
            })
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::And,
                    right: Box::new(right),
                }
            })
    }

    /// The condition picking the row `OLD` stands for by `key`.
    fn identity(&self, key: &[(usize, Ident)]) -> String {
        key.iter()
            .map(|(position, column)| {
                format!(
                    "{column} IS NOT DISTINCT FROM OLD.{}",
                    quoted(&self.outputs[*position].name)
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// The update PostgreSQL makes on the relation, of every column the view
    /// passes through that the writing role may update, `None` for none.
    fn update(&self, held: &Held, key: &[(usize, Ident)]) -> Option<String> {
        let assignments: Vec<String> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|(position, _)| held.holds(Event::Update, *position))
            .filter_map(|(_, output)| {
                output
                    .written
                    .as_ref()
                    .map(|column| format!("{column} = NEW.{}", quoted(&output.name)))
            })
            .collect();
        (!assignments.is_empty()).then(|| {
            format!(
                "UPDATE {} SET {} WHERE {}",
                self.relation,
                assignments.join(", "),
                self.identity(key)
            )
        })
    }

    /// The insert PostgreSQL makes on the relation, of every column the view
    /// passes through that the writing role may insert into, a column the
    /// insert leaves `NULL` taking the relation's default, `None` for none. A
    /// default the caller reads apart from `runner` is written as a name of its
    /// own, listed in `drawn` with what it stands for.
    fn insert(
        &self,
        held: &Held,
        runner: &Runner<'_, DB>,
        drawn: &mut Vec<(String, Expr)>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Option<String>, Error> {
        let (table_columns, view_outputs) = match &self.base {
            WrittenRelation::Table { columns, .. }
            | WrittenRelation::ForeignTable { columns, .. } => (columns.as_slice(), &[][..]),
            WrittenRelation::View { .. } => (&[][..], self.outputs.as_slice()),
        };
        let outputs = self
            .outputs
            .iter()
            .zip(table_columns)
            .enumerate()
            .filter_map(|(position, (output, column))| {
                column.map(|column| (position, output, Some(column)))
            })
            .chain(
                view_outputs.iter().enumerate().map(|(position, output)| (position, output, None)),
            );
        let mut columns = Vec::new();
        let mut values = Vec::new();
        for (position, output, table_column) in outputs {
            let Some(column) = &output.written else { continue };
            if !held.holds(Event::Insert, position) {
                continue;
            }
            let value = format!("NEW.{}", quoted(&output.name));
            let default = match table_column.filter(|column| !column.is_serial(schema)) {
                Some(column) => {
                    super::column::bare_default(column, schema, options)?
                        .map(|default| (column, default))
                }
                None => None,
            };
            values.push(match default {
                Some((column, default)) => {
                    match self.drawn_default(column, &default, runner, schema, options, emit)? {
                        Some(read) => {
                            let name = format!("{DRAWN_DEFAULT}{position}");
                            let value = format!("COALESCE({value}, {name})");
                            drawn.push((name, read));
                            value
                        }
                        None => format!("COALESCE({value}, {default})"),
                    }
                }
                None => value,
            });
            columns.push(column.to_string());
        }
        Ok((!columns.is_empty()).then(|| {
            format!(
                "INSERT INTO {} ({}) VALUES ({})",
                self.relation,
                columns.join(", "),
                values.join(", ")
            )
        }))
    }

    /// `default`, that of `column` of the written table, translated as each
    /// role writing through the view reads it, `None` where the role the write
    /// runs as reads it alike. PostgreSQL holds the write to the privileges of
    /// the view's owner and evaluates the default as the caller.
    fn drawn_default(
        &self,
        column: &DB::Column,
        default: &Expr,
        runner: &Runner<'_, DB>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Option<Expr>, Error> {
        let owner = match runner {
            Runner::Caller => return Ok(None),
            Runner::Owner(owner) => definer::ActionOwner::Declared(*owner),
            Runner::Superuser => definer::ActionOwner::Undeclared,
        };
        let WrittenRelation::Table { table, .. } = &self.base else { return Ok(None) };
        let rewrites = ColumnRewrites::of_table(*table, schema, options);
        let default = sqlparser_expr_eval::minimal_parentheses(default.clone());
        let translate = |options: &TranslationContext<'_, DB>,
                         emit: crate::warnings::WarningSink<'_>| {
            maintained_value(&rewrites, column.column_name(), &default, schema, options, emit)
        };
        let view_name = ObjectName::from(vec![quoted(&self.view.stored_view_name())]);
        let evaluate = |options: &TranslationContext<'_, DB>,
                        emit: crate::warnings::WarningSink<'_>| {
            if options.running_as().is_some() {
                translate(options, emit)
            } else {
                raising_denials(&translate, options, emit)
            }
        };
        let read =
            translate_for_writers(&evaluate, (&view_name, None), None, schema, options, emit)?;
        let alike = translate(&options.with_running_as(owner), &mut |_| {})
            .is_ok_and(|owned| owned == read);
        Ok((!alike).then_some(read))
    }

    /// The output column at each position passing a column of the written
    /// relation's key through, with that column: its primary key, or every
    /// column of a table without one. `None` when the view leaves one out.
    fn key(&self, schema: &DB) -> Result<Option<Vec<(usize, Ident)>>, Error> {
        let Some(key) = relation_key(&self.base, schema)? else { return Ok(None) };
        let mut found = Vec::with_capacity(key.len());
        for column in key {
            let Some(position) = self.outputs.iter().position(|output| {
                output.written.as_ref().is_some_and(|written| same_column(written, &column))
            }) else {
                return Ok(None);
            };
            found.push((position, column));
        }
        Ok(Some(found))
    }

    /// Refuses a row the view does not show, read back through the view by
    /// the key it was written with, an omitted single key column by the rowid
    /// the insert drew. Where the policies of a table the view reads bind its
    /// owner, the row is read back through the view's conditions alone.
    fn check(&self, key: Option<&[(usize, Ident)]>, schema: &DB) -> Result<Statement, Error> {
        let message = format!(
            "{}new row violates check option for view \"{}\"",
            message_prefix(pg::WITH_CHECK_OPTION_VIOLATION),
            self.view.stored_view_name()
        );
        let Some(key) = key else {
            let refusal = format!(
                "{}cannot check the new row of view \"{}\" against its check option because the \
                 view does not pass every column of the primary key of {} through",
                message_prefix(pg::FEATURE_NOT_SUPPORTED),
                self.view.stored_view_name(),
                crate::impls::object_name::diagnostic_relation_name(schema, &self.base)?
            );
            return Ok(ast_builder::raise_statement("ABORT", Some(&refusal), None));
        };
        let matched = self.keyed(key, "NEW", |(position, _)| quoted(&self.outputs[*position].name));
        let (relation, with) = match self.checked {
            None => (self.sqlite_name.clone(), None),
            Some(checked) => {
                let name = Ident::new(unused_cte_name(checked));
                let columns = self
                    .outputs
                    .iter()
                    .map(|output| {
                        TableAliasColumnDef { name: quoted(&output.name), data_type: None }
                    })
                    .collect();
                let with = With {
                    with_token: AttachedToken::empty(),
                    recursive: false,
                    cte_tables: vec![Cte {
                        alias: TableAlias {
                            explicit: false,
                            name: name.clone(),
                            columns,
                            at: None,
                        },
                        query: Box::new(checked.clone()),
                        from: None,
                        materialized: None,
                        closing_paren_token: AttachedToken::empty(),
                    }],
                };
                (ObjectName::from(vec![name]), Some(with))
            }
        };
        let mut read_back = single_expr_query(
            Expr::Value(sqlparser::ast::Value::Number("1".to_owned(), false).into()),
            from_relation(plain_table_factor(relation)),
            matched,
        );
        read_back.with = with;
        let shown = Expr::Exists { subquery: Box::new(read_back), negated: true };
        Ok(ast_builder::raise_statement("ABORT", Some(&message), Some(shown)))
    }
}

/// The key of the relation a view writes, as a statement on that relation
/// names its columns: a table's primary key, or every column of a table
/// without one, and for a view the output columns passing its own relation's
/// key through. `None` when a view leaves a key column out.
fn relation_key<DB: sql_traits::traits::DatabaseLike>(
    base: &WrittenRelation<'_, DB>,
    schema: &DB,
) -> Result<Option<Vec<Ident>>, Error> {
    match base {
        WrittenRelation::Table { table, .. } | WrittenRelation::ForeignTable { table, .. } => {
            let primary: Vec<Ident> =
                table.primary_key_columns(schema)?.map(declared_ident).collect();
            if primary.is_empty() {
                Ok(Some(table.columns(schema)?.map(declared_ident).collect()))
            } else {
                Ok(Some(primary))
            }
        }
        WrittenRelation::View { view: inner, .. } => {
            let Some(inner_base) = inner.updatable_base(schema)?.map(|base| base.relation) else {
                return Ok(None);
            };
            let Some(key) = relation_key(&inner_base, schema)? else { return Ok(None) };
            let (_, columns) = written_relation(&inner_base, schema)?;
            let names = output_names(*inner, schema)?;
            let mut passed = Vec::with_capacity(key.len());
            for column in key {
                let Some(position) = columns.iter().position(|written| {
                    written.as_ref().is_some_and(|written| same_column(written, &column))
                }) else {
                    return Ok(None);
                };
                let Some(Some(name)) = names.get(position) else { return Ok(None) };
                passed.push(quoted(name));
            }
            Ok(Some(passed))
        }
    }
}

fn declared_ident<T: ColumnLike>(column: &T) -> Ident {
    crate::impls::object_name::declared_column_ident(column)
}

/// Whether two names of a relation's column name the same one.
fn same_column(left: &Ident, right: &Ident) -> bool {
    let stored = |ident: &Ident| {
        if ident.quote_style.is_some() {
            ident.value.clone()
        } else {
            ident.value.to_ascii_lowercase()
        }
    };
    stored(left) == stored(right)
}

/// `name`, quoted as PostgreSQL stores it.
fn quoted(name: &str) -> Ident {
    Ident::with_quote('"', name)
}

fn new_column(row: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(row), quoted(name)])
}

/// `left AND right`, either absent.
fn and(left: Option<Expr>, right: Option<Expr>) -> Option<Expr> {
    match (left, right) {
        (Some(left), Some(right)) => {
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(left))),
                op: BinaryOperator::And,
                right: Box::new(right),
            })
        }
        (left, right) => left.or(right),
    }
}

/// The refusal PostgreSQL reports when the view's owner lacks a privilege on
/// the relation `base` the view writes.
fn relation_denied<DB: sql_traits::traits::DatabaseLike>(base: &WrittenRelation<'_, DB>) -> String {
    match base {
        WrittenRelation::Table { table, .. } | WrittenRelation::ForeignTable { table, .. } => {
            pg2sqlite_runtime::write_guard::permission_denied(table.table_name())
        }
        WrittenRelation::View { view, .. } => {
            format!(
                "{}permission denied for view {}",
                message_prefix(pg::INSUFFICIENT_PRIVILEGE),
                view.stored_view_name()
            )
        }
    }
}
