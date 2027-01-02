//! `SECURITY DEFINER` trigger functions, whose bodies read and write as the
//! function's owner.
//!
//! Where row-level security exempts that owner from a table, the body reads
//! and writes the table's backing storage, and the guards on that storage let
//! its writes through. SQLite cannot tell which trigger is running, so the
//! body pushes its owner onto [`STACK`] for its duration, and a backing-table
//! guard stands aside while the innermost owner on the stack is one the table
//! exempts. Nested definer bodies stack, as `current_user` does in PostgreSQL.
//!
//! An aborted statement takes the push back with it. `RAISE(IGNORE)` keeps
//! what the trigger already wrote, so the body pops its owner before a
//! statement that can raise one and pushes it again before the next. A caller
//! statement written `OR FAIL` keeps the rows before a failing one too, so a
//! failure inside a definer body would leave its owner on the stack.
//! PostgreSQL has no `OR FAIL`, and no translated statement carries one.
//!
//! A foreign key action the replica runs as a trigger pushes a frame owned by
//! [`KEY_ACTION`], since PostgreSQL runs the action as the referencing
//! table's owner and past its row-level security, and the guards of a table
//! receiving such an action stand aside while that frame is the innermost.
//! A trigger the action fires runs as that owner, pushing it as a definer
//! body pushes its own, and the triggers its writes fire run as that owner
//! too. A table whose owner the schema never declares belongs to a
//! superuser, so its triggers push [`KEY_ACTION_OWNER`], which every guard
//! lets through.
//!
//! A `TRUNCATE` empties its tables under a frame owned by [`TRUNCATION`],
//! since PostgreSQL checks only the `TRUNCATE` privilege and fires no row
//! trigger. The guards of a table a role may truncate stand aside while that
//! frame is the innermost, and a row trigger a truncation could fire holds
//! only outside one.

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use core::ops::ControlFlow;

use sql_traits::{
    structs::{RowSecurity, RowStatement, WrittenRelation},
    traits::{DatabaseLike, FunctionLike, RoleLike, TableLike, ViewLike},
    utils::walk::{walk_expressions, walk_expressions_mut, walk_relations, walk_relations_mut},
};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionSecurity, Ident, InTarget, ObjectName, ObjectNamePart,
    SelectItem, SetExpr, SqliteTableOption, Statement, TriggerEvent,
};

use super::{
    plpgsql::{ReadBodies, body_reach},
    trigger_slots::folded,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        batch_cache::{self, BodyWrites},
        function_helpers::{integer_literal, simple_function_expr, string_literal},
        object_name::{
            append_suffix, resolve_translation_table, stored_table_name, target_object_name,
        },
        privileges::{RoleTable, has_backing_table},
        query_builder::{
            from_relation, make_query, make_simple_select, plain_table_factor, single_expr_query,
        },
        session_variable,
        translator_impls::off_replica::row_write,
        trigger_function::trigger_function,
    },
};

/// The shared stack of ownership, statement, and invocation frames.
pub(crate) const STACK: &str = "pg2sqlite_definer_frames";

/// The owner of the frame a running foreign key action pushes. PostgreSQL
/// reserves the role names starting `pg_`, so no body's owner is this one.
pub(crate) const KEY_ACTION: &str = "pg_key_action";

/// The owner of the frame a running `TRUNCATE` pushes, reserved as
/// [`KEY_ACTION`] is.
pub(crate) const TRUNCATION: &str = "pg_truncate";

/// The owner of the frame a trigger a foreign key action fires pushes when
/// its table's owner is undeclared, reserved as [`KEY_ACTION`] is. The
/// trigger runs as a superuser, past every guard.
pub(crate) const KEY_ACTION_OWNER: &str = "pg_key_action_owner";

/// A body statement whose foreign key events are being recorded.
pub(crate) const BODY_STATEMENT: &str = "pg_body_statement";

/// A body statement whose enclosing condition did not hold.
pub(crate) const BODY_STATEMENT_SKIPPED: &str = "pg_body_statement_skipped";

/// A live body invocation holding generated values.
pub(crate) const BODY_INVOCATION: &str = "pg_body_invocation";

/// A body invocation whose cancellation decision has latched.
pub(crate) const BODY_INVOCATION_CANCELLED: &str = "pg_body_invocation_cancelled";

/// The owner of the frame a definer body pushes when the condition it fires
/// under does not hold.
const BODY_SKIPPED: &str = "pg_body_skipped";

/// What the owner of the frame a write through a view pushes starts with,
/// ahead of the name of the view's owner. PostgreSQL holds such a write to
/// that owner's privileges and still runs what it fires as the caller, so the
/// guards let the frame through and [`running_among`] looks past it.
const VIEW_WRITE: &str = "pg_view:";

/// The owner of the frame a write through a view of `owner` pushes.
fn view_frame(owner: &str) -> String {
    format!("{VIEW_WRITE}{owner}")
}

type Role<DB> = <DB as DatabaseLike>::Role;

/// The role the triggers a foreign key action fires on a table run as.
pub(crate) enum ActionOwner<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The table's declared owner.
    Declared(&'s Role<DB>),
    /// A superuser, the owner of a table whose owner is undeclared.
    Undeclared,
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: DatabaseLike> Clone for ActionOwner<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: DatabaseLike> Copy for ActionOwner<'_, DB> {}

impl<'s, DB: DatabaseLike> ActionOwner<'s, DB> {
    pub(crate) fn name(self) -> &'s str {
        match self {
            Self::Declared(role) => role.name(),
            Self::Undeclared => KEY_ACTION_OWNER,
        }
    }

    /// The owner as a batch keeps it.
    pub(crate) fn kept(self) -> batch_cache::KeptOwner {
        match self {
            Self::Declared(role) => batch_cache::KeptOwner::Declared(batch_cache::address(role)),
            Self::Undeclared => batch_cache::KeptOwner::Undeclared,
        }
    }

    pub(crate) fn declared(self) -> Option<&'s DB::Role> {
        match self {
            Self::Declared(role) => Some(role),
            Self::Undeclared => None,
        }
    }

    pub(crate) fn exempts(self, table: &DB::Table, schema: &DB) -> bool {
        match self {
            Self::Declared(role) => exempts(table, role, schema),
            Self::Undeclared => true,
        }
    }
}

/// The role the triggers a foreign key action fires on `table` run as,
/// `None` when no acting role is named or every acting role the translation
/// serves owns `table`.
///
/// # Errors
///
/// Refuses an owner the schema does not declare as a role, and an acting
/// role the schema does not declare.
pub(crate) fn action_owner<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ActionOwner<'s, DB>>, Error> {
    let roles = session_variable::served_roles(schema, options)?;
    if roles.is_empty() {
        return Ok(None);
    }
    let Some(owner) = table.owner(schema)? else { return Ok(Some(ActionOwner::Undeclared)) };
    if roles.iter().all(|role| role.name() == owner) {
        return Ok(None);
    }
    match schema.role(owner) {
        Some(role) => Ok(Some(ActionOwner::Declared(role))),
        None => {
            Err(Error::forward_refusal(format!(
                "table '{}' is owned by '{owner}', which the schema never declares, and a \
                 foreign key action runs the table's triggers as its owner. Create the role.",
                table.table_name()
            )))
        }
    }
}

/// The row triggers the batch leaves on `table` whose function runs as the
/// role writing the table, `SECURITY INVOKER` or not declared in the schema.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(crate) fn invoker_triggers<'o, DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &'o crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<&'o crate::options::TableTrigger>, Error> {
    let key = super::trigger_slots::TableKey::from(table);
    let mut triggers: Vec<&crate::options::TableTrigger> = Vec::new();
    for trigger in options.batch_triggers() {
        if trigger.table != key || !trigger.row_level {
            continue;
        }
        let Some(function) = &trigger.function else { continue };
        let function = trigger_function(schema, function)?;
        if function.is_none_or(|function| function.security_mode() != FunctionSecurity::Definer) {
            triggers.push(trigger);
        }
    }
    Ok(triggers)
}

/// Whether a trigger firing on `fired` fires on one of `events`, an
/// `UPDATE OF` list on an update writing one of its columns, or columns
/// `events` leaves unnamed.
pub(crate) fn fires_on(fired: &[TriggerEvent], events: &[TriggerEvent]) -> bool {
    fired.iter().any(|fired| {
        events.iter().any(|event| {
            match (fired, event) {
                (TriggerEvent::Update(listed), TriggerEvent::Update(written)) => {
                    listed.is_empty()
                        || written.is_empty()
                        || listed.iter().any(|column| {
                            written.iter().any(|written| {
                                crate::impls::object_name::same_identifier(column, written)
                            })
                        })
                }
                (fired, event) => core::mem::discriminant(fired) == core::mem::discriminant(event),
            }
        })
    })
}

/// A table with the role the triggers its key actions fire run as.
type OwnedTable<'s, DB> = (&'s <DB as DatabaseLike>::Table, ActionOwner<'s, DB>);

/// The tables a foreign key action writes past their guards whose invoker
/// triggers it fires run as an owner other than the acting role, with that
/// owner.
///
/// Whether a table receives key actions is kept in the batch cache, since
/// every guard of the batch asks it of every table.
///
/// # Errors
///
/// Fails as [`action_owner`] and
/// [`receives_key_actions`](super::hidden_referenced_rows::receives_key_actions)
/// do.
pub(crate) fn action_owned_tables<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<OwnedTable<'s, DB>>, Error> {
    let address = batch_cache::address(schema);
    let triggers = options.batch_triggers();
    let kept = options.batch_cache().borrow().key_action_receivers.of(address, triggers).cloned();
    let mut learned = BTreeMap::new();
    let mut tables = Vec::new();
    for table in schema.tables() {
        let key = super::trigger_slots::TableKey::from(table);
        let cached = kept.as_ref().and_then(|kept| kept.get(&key)).copied();
        if cached == Some(false) {
            continue;
        }
        if cached.is_none() && invoker_triggers(table, schema, options)?.is_empty() {
            learned.insert(key, false);
            continue;
        }
        let Some(owner) = action_owner(table, schema, options)? else { continue };
        let receives = if let Some(receives) = cached {
            receives
        } else {
            let receives =
                super::hidden_referenced_rows::receives_key_actions(table, schema, options)?;
            learned.insert(key, receives);
            receives
        };
        if receives {
            tables.push((table, owner));
        }
    }
    if !learned.is_empty() {
        let mut cache = options.batch_cache().borrow_mut();
        if cache.holds(address) {
            cache.key_action_receivers.extend(address, triggers, learned);
        }
    }
    Ok(tables)
}

/// The owner rewrite applied to statements detached into a loop dispatcher.
pub(crate) enum DispatcherOwner<'a, DB: sql_traits::traits::DatabaseLike> {
    Definer { function: &'a DB::Function, owner: &'a Role<DB> },
    Firing { function: &'a ObjectName, owner: ActionOwner<'a, DB>, guard: &'a Expr },
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for DispatcherOwner<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for DispatcherOwner<'_, DB> {}

impl<DB: sql_traits::traits::DatabaseLike> DispatcherOwner<'_, DB> {
    /// Applies the enclosing body's owner semantics before dispatcher
    /// registration.
    ///
    /// # Errors
    ///
    /// Propagates the enclosing body's owner-policy refusal or lookup failure.
    pub(crate) fn rewrite(
        self,
        statements: Vec<Statement>,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Vec<Statement>, Error> {
        match self {
            Self::Definer { function, owner } => {
                run_as_owner(function, owner, statements, schema, options)
            }
            Self::Firing { function, owner, guard } => {
                run_as_firing_owner(function, owner, statements, guard, schema, options)
            }
        }
    }
}

/// `CREATE TABLE IF NOT EXISTS` for [`STACK`], which a translation needs
/// whenever one of its statements reads or writes it.
pub(crate) fn stack_table() -> Statement {
    let mut table = ast_builder::blank_create_table(stack_name());
    table.columns = vec![
        super::rls::generated_key_column(),
        super::rls::generated_text_column(
            "owner",
            super::rls::non_empty_at_most(
                "owner",
                super::rls::NAME_LENGTH + i64::try_from(VIEW_WRITE.len()).expect("a short prefix"),
            ),
        ),
    ];
    table.if_not_exists = true;
    table.sqlite_table_options.options =
        vec![SqliteTableOption::Strict, SqliteTableOption::WithoutRowid];
    Statement::CreateTable(table)
}

/// Whether `node` reads or writes [`STACK`].
pub(crate) fn uses_stack<N: sql_traits::utils::walk::Walk>(node: &N) -> bool {
    walk_relations(node, |name: &ObjectName| {
        if is_stack(name) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    })
    .is_break()
}

/// The role a trigger function's body runs as, `None` for a `SECURITY
/// INVOKER` function.
///
/// # Errors
///
/// Refuses a definer function whose owner the schema never declares.
pub(crate) fn definer_owner<'s, DB: sql_traits::traits::DatabaseLike>(
    function: &'s DB::Function,
    schema: &'s DB,
) -> Result<Option<&'s Role<DB>>, Error> {
    if function.security_mode() != sqlparser::ast::FunctionSecurity::Definer {
        return Ok(None);
    }
    match function.owner(schema)?.and_then(|name| schema.role(name)) {
        Some(owner) => Ok(Some(owner)),
        None => {
            Err(Error::forward_refusal(format!(
                "trigger function '{}' is SECURITY DEFINER, so its body reads and writes as its \
                 owner, and the schema never declares that owner. Name it with ALTER FUNCTION \
                 ... OWNER TO a role the schema creates, or call with_schema_owner_role with the \
                 role that runs the schema.",
                target_object_name(&function.target_name())
            )))
        }
    }
}

/// Whether `owner` reads and writes `table` past its row-level security.
pub(crate) fn exempts<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    owner: &Role<DB>,
    schema: &DB,
) -> bool {
    matches!(table.row_security(RowStatement::Select, owner, schema), Ok(RowSecurity::Exempt(_)))
}

/// The roles whose bodies a trigger runs past the guards holding the acting
/// role to its privileges.
struct RunningOwners<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The owners of the schema's definer trigger functions and PL/pgSQL
    /// helpers, the declared owners the triggers a foreign key action fires
    /// run as, and the owners a write through an updatable view runs as,
    /// each named once.
    roles: Vec<&'s Role<DB>>,
    /// The owners a write through an updatable view runs as, whose view
    /// triggers hold the write to the policies binding them.
    views: Vec<&'s Role<DB>>,
    /// Whether a foreign key action fires the triggers of a table whose owner
    /// is undeclared, or a write runs through a view whose owner is, either
    /// running as [`KEY_ACTION_OWNER`].
    superuser: bool,
    /// Whether a write through a view runs as [`KEY_ACTION_OWNER`].
    superuser_view: bool,
}

impl<DB: DatabaseLike> RunningOwners<'_, DB> {
    /// `owners`, some of [`Self::roles`], with every other frame the guards
    /// let through, in name order.
    fn frames<'n>(&self, owners: impl Iterator<Item = &'n str>) -> Vec<Cow<'n, str>> {
        let mut frames: Vec<Cow<'n, str>> = owners.map(Cow::Borrowed).collect();
        frames.extend(self.views.iter().map(|owner| Cow::Owned(view_frame(owner.name()))));
        if self.superuser {
            frames.push(Cow::Borrowed(KEY_ACTION_OWNER));
        }
        if self.superuser_view {
            frames.push(Cow::Owned(view_frame(KEY_ACTION_OWNER)));
        }
        frames.sort_unstable();
        frames.dedup();
        frames
    }
}

/// The roles whose bodies a trigger runs past the guards holding the acting
/// role.
///
/// # Errors
///
/// Fails as [`action_owned_tables`] does.
fn running_owners<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<RunningOwners<'s, DB>, Error> {
    let mut owners: RunningOwners<'_, DB> = RunningOwners {
        roles: Vec::new(),
        views: Vec::new(),
        superuser: false,
        superuser_view: false,
    };
    let mut add = |owner: &'s Role<DB>| {
        if !owners.roles.iter().any(|listed| listed.name() == owner.name()) {
            owners.roles.push(owner);
        }
    };
    let runs_in_triggers = |function: &DB::Function| {
        function.stored_language().as_deref() == Some("plpgsql")
            || returns_trigger(function, schema)
    };
    for function in schema.functions() {
        if let Ok(Some(owner)) = definer_owner(function, schema)
            && runs_in_triggers(function)
        {
            add(owner);
        }
    }
    let (view_owners, superuser_view) = super::view_triggers::view_owners(schema, options)?;
    let mut superuser = superuser_view;
    for owner in &view_owners {
        add(owner);
    }
    for (_, owner) in action_owned_tables(schema, options)? {
        match owner {
            ActionOwner::Declared(owner) => add(owner),
            ActionOwner::Undeclared => superuser = true,
        }
    }
    owners.views = view_owners;
    owners.superuser = superuser;
    owners.superuser_view = superuser_view;
    Ok(owners)
}

/// The roles whose bodies a trigger runs that `table`'s guards let through,
/// those its row-level security exempts and the owners writes through a view
/// run as, whose view triggers apply the policies binding them themselves.
///
/// A body running as such an owner writes a table whose policies bind it only
/// from a view trigger, since a definer body naming the table is refused.
///
/// A definer function whose owner is undeclared exempts nothing, and a trigger
/// running it is refused.
///
/// # Errors
///
/// Fails as [`action_owned_tables`] does.
pub(crate) fn exempt_owners<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Cow<'s, str>>, Error> {
    let running = running_owners(schema, options)?;
    Ok(running.frames(
        running
            .roles
            .iter()
            .copied()
            .filter(|owner| {
                exempts(table, *owner, schema)
                    || running.views.iter().any(|viewing| viewing.name() == owner.name())
            })
            .map(RoleLike::name),
    ))
}

/// The roles whose bodies a trigger runs, the ones the guards holding the
/// acting role to its privileges let through. The translator holds each
/// body, and each trigger it fires, to its owner's privileges instead.
///
/// # Errors
///
/// Fails as [`action_owned_tables`] does.
pub(crate) fn definer_owners<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Cow<'s, str>>, Error> {
    let running = running_owners(schema, options)?;
    Ok(running.frames(running.roles.iter().copied().map(RoleLike::name)))
}

/// `owners`, with [`KEY_ACTION`] when a foreign key action writes `table`
/// past its guards, and with [`TRUNCATION`] when the acting role or a role
/// whose bodies a trigger runs may truncate `table`.
///
/// # Errors
///
/// Fails as [`receives_key_actions`](super::hidden_referenced_rows::receives_key_actions)
/// and [`action_owned_tables`] do, and refuses an acting role the schema does
/// not declare.
pub(crate) fn and_system_frames<'s, DB: sql_traits::traits::DatabaseLike>(
    mut owners: Vec<Cow<'s, str>>,
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Cow<'s, str>>, Error> {
    if super::hidden_referenced_rows::receives_key_actions(table, schema, options)? {
        owners.push(Cow::Borrowed(KEY_ACTION));
    }
    let running = running_owners(schema, options)?;
    let mut truncates = running.superuser || RoleTable::acting(table, schema, options)?.truncates();
    for owner in running.roles {
        truncates = truncates || RoleTable::of(table, Some(owner), schema)?.truncates();
    }
    if truncates {
        owners.push(Cow::Borrowed(TRUNCATION));
    }
    Ok(owners)
}

/// `statements`, the body of a foreign key action, run under a frame owned by
/// [`KEY_ACTION`].
pub(crate) fn as_key_action(statements: Vec<Statement>) -> Vec<Statement> {
    let mut framed = Vec::with_capacity(statements.len() + 2);
    framed.push(push(KEY_ACTION));
    framed.extend(statements);
    framed.push(pop(owner_selection(), None));
    framed
}

/// The statements [`as_key_action`] framed as `statements`, `None` for a body
/// it did not frame.
pub(crate) fn key_action_statements(statements: &[Statement]) -> Option<&[Statement]> {
    let [first, framed @ .., last] = statements else { return None };
    (*first == push(KEY_ACTION) && *last == pop(owner_selection(), None)).then_some(framed)
}

/// `statements`, the deletes emptying the tables of a `TRUNCATE`, run under a
/// frame owned by [`TRUNCATION`]. The push reads its owner from a `SELECT`,
/// which takes the condition of the `IF` a trigger body runs it in.
pub(crate) fn as_truncation(statements: Vec<Statement>) -> Vec<Statement> {
    let mut framed = Vec::with_capacity(statements.len() + 2);
    framed.push(push(TRUNCATION));
    framed.extend(statements);
    framed.push(pop(owner_selection(), None));
    framed
}

/// The condition of a row trigger that holds outside every running
/// `TRUNCATE`, wherever its frame is on the stack, since PostgreSQL fires no
/// row trigger for the rows a `TRUNCATE` removes nor for the rows a key action
/// it sets off writes.
pub(crate) fn outside_truncation() -> Expr {
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            Expr::Value(sqlparser::ast::Value::Number("1".to_string(), false).into()),
            from_relation(plain_table_factor(stack_name())),
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Identifier(Ident::new("owner"))),
                op: BinaryOperator::Eq,
                right: Box::new(string_literal(TRUNCATION)),
            }),
        )),
        negated: true,
    }
}

/// The roles whose writes can fire a trigger on `table`, folded, directly or
/// through the invoker triggers those writes fire, each named once in name
/// order: the owners of the schema's definer functions, and the owners the
/// invoker triggers a foreign key action fires run as. An undeclared owner
/// is a superuser. A body whose writes cannot be read may write any table.
///
/// # Errors
///
/// Propagates a lookup failure, and fails as [`action_owned_tables`] does.
pub(crate) fn owners_reaching<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &str,
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<ActionOwner<'s, DB>>, Error> {
    let writes = body_writes(schema, options)?;
    let leads_to_table = |start: BTreeSet<&str>| {
        let mut pending: Vec<&str> = start.iter().copied().collect();
        let mut reached = start;
        while let Some(written) = pending.pop() {
            for (on, leads) in &writes.fired {
                if on != written {
                    continue;
                }
                let Some(leads) = leads else { return true };
                for next in leads {
                    if reached.insert(next) {
                        pending.push(next);
                    }
                }
            }
        }
        reached.contains(table)
    };
    let mut owners: Vec<ActionOwner<'_, DB>> = Vec::new();
    let mut definers = writes.definers.iter();
    for function in schema.functions() {
        let Some(owner) = definer_owner(function, schema)? else { continue };
        let written = definers.next().expect("every definer function has its writes");
        if owners.iter().any(|listed| listed.name() == owner.name()) {
            continue;
        }
        let reaches = written
            .as_ref()
            .is_none_or(|written| leads_to_table(written.iter().map(String::as_str).collect()));
        if reaches {
            owners.push(ActionOwner::Declared(owner));
        }
    }
    for (child, owner) in action_owned_tables(schema, options)? {
        if owners.iter().any(|listed| listed.name() == owner.name()) {
            continue;
        }
        let child = folded(&stored_table_name(child));
        let mut start = BTreeSet::new();
        let mut unread = false;
        for (on, leads) in &writes.fired {
            match leads {
                Some(leads) if *on == child => start.extend(leads.iter().map(String::as_str)),
                None if *on == child => unread = true,
                _ => {}
            }
        }
        if unread || leads_to_table(start) {
            owners.push(owner);
        }
    }
    owners.sort_unstable_by(|left, right| left.name().cmp(right.name()));
    Ok(owners)
}

/// What the bodies of `schema` write, kept in the batch cache since every
/// trigger of the batch asks it.
///
/// # Errors
///
/// Propagates a lookup failure, and refuses a definer function whose owner
/// the schema never declares.
fn body_writes<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Rc<BodyWrites>, Error> {
    let address = batch_cache::address(schema);
    let triggers = options.batch_triggers();
    if let Some(kept) = options.batch_cache().borrow().body_writes.of(address, triggers) {
        return Ok(Rc::clone(kept));
    }
    let mut bodies = ReadBodies::default();
    let mut writes = BodyWrites::default();
    for trigger in triggers {
        let Some(function) = &trigger.function else { continue };
        let declared = trigger_function(schema, function)?;
        if let Some(declared) = declared
            && definer_owner(declared, schema)?.is_some()
        {
            continue;
        }
        let written =
            body_reach(function, declared, schema, &mut bodies).map(|reach| reach.written);
        writes.fired.push((trigger.table.name.clone(), written));
    }
    for view in schema.views() {
        let Some(base) = view.updatable_base(schema)? else { continue };
        let written = match base.relation {
            WrittenRelation::Table { table, .. } | WrittenRelation::ForeignTable { table, .. } => {
                folded(&stored_table_name(table))
            }
            WrittenRelation::View { view, .. } => view.stored_view_name().into_owned(),
        };
        writes.fired.push((view.stored_view_name().into_owned(), Some(BTreeSet::from([written]))));
    }
    for function in schema.functions() {
        if definer_owner(function, schema)?.is_none() {
            continue;
        }
        let name = target_object_name(&function.target_name());
        let written =
            body_reach(&name, Some(function), schema, &mut bodies).map(|reach| reach.written);
        writes.definers.push(written);
    }
    let writes = Rc::new(writes);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(address) {
        cache.body_writes.keep(address, triggers, Rc::clone(&writes));
    }
    Ok(writes)
}

/// Whether `function` is a trigger function.
pub(crate) fn returns_trigger<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    schema: &DB,
) -> bool {
    !function.returns_set()
        && function.return_type(schema).is_some_and(|data_type| {
            matches!(
                sql_traits::traits::DataTypeLike::spelled(data_type, schema).as_ref(),
                sqlparser::ast::DataType::Trigger
            )
        })
}

/// The filter that selects the frame of the innermost running definer body,
/// `id = (SELECT max(id) FROM <stack>)`.
fn innermost_frame(selection: Option<Expr>) -> Expr {
    Expr::BinaryOp {
        left: Box::new(Expr::Identifier(Ident::new("id"))),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::Subquery(Box::new(single_expr_query(
            simple_function_expr("max", vec![Expr::Identifier(Ident::new("id"))], None),
            from_relation(plain_table_factor(stack_name())),
            selection,
        )))),
    }
}

/// The guard clause that holds unless the innermost frame belongs to one of
/// `owners`, `None` when there are none.
pub(crate) fn outside_owners<O: AsRef<str>>(owners: &[O]) -> Option<Expr> {
    (!owners.is_empty()).then(|| innermost_among(owners, owner_selection(), true))
}

/// The guard clause that holds unless the innermost running definer body
/// belongs to one of `owners`, whichever views it writes through, `None` when
/// there are none.
pub(crate) fn outside_bodies(owners: &[&str]) -> Option<Expr> {
    (!owners.is_empty()).then(|| innermost_among(owners, body_selection(), true))
}

/// The guard clause that holds while the innermost running definer body
/// belongs to one of `owners`, whichever views it writes through.
pub(crate) fn running_among(owners: &[&str]) -> Expr {
    innermost_among(owners, body_selection(), false)
}

/// Whether the innermost frame of `selection` belongs to one of `owners`, or,
/// `negated`, does not.
fn innermost_among<O: AsRef<str>>(owners: &[O], selection: Expr, negated: bool) -> Expr {
    let listed = Expr::In {
        expr: Box::new(Expr::Identifier(Ident::new("owner"))),
        target: InTarget::List(owners.iter().map(|owner| string_literal(owner.as_ref())).collect()),
        negated: false,
        global: false,
    };
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            Expr::Value(sqlparser::ast::Value::Number("1".to_string(), false).into()),
            from_relation(plain_table_factor(stack_name())),
            Some(Expr::BinaryOp {
                left: Box::new(innermost_frame(Some(selection))),
                op: BinaryOperator::And,
                right: Box::new(listed),
            }),
        )),
        negated,
    }
}

/// `condition`, narrowed to the writes made outside the bodies of `owners`.
pub(crate) fn unless_running<O: AsRef<str>>(condition: Option<Expr>, owners: &[O]) -> Option<Expr> {
    match (condition, outside_owners(owners)) {
        (Some(condition), Some(outside)) => {
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(condition))),
                op: BinaryOperator::And,
                right: Box::new(outside),
            })
        }
        (condition, outside) => condition.or(outside),
    }
}

/// Rewrites a translated definer body to run as `owner`.
///
/// Every table with row-level security the body names is read and written
/// through its backing table. The body runs with `owner` on [`STACK`] when
/// some table exempts it or it writes, so the guards let its writes through
/// and a trigger they fire runs as `owner` too. The translator has already
/// held each statement to `owner`'s privileges.
///
/// # Errors
///
/// Refuses a body naming a table whose policies bind `owner`, since SQLite
/// has no way to apply another role's policies.
pub(crate) fn run_as_owner<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    owner: &Role<DB>,
    statements: Vec<Statement>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    run_as(
        ActionOwner::Declared(owner),
        statements,
        &|table: &DB::Table| {
            Some(binding_refusal::<DB>(function, table, ActionOwner::Declared(owner)))
        },
        schema,
        options,
    )
}

/// [`run_as_owner`] for the body of a trigger function whose statements run
/// under `guard`. A guard asking which body is running asks it of the one
/// whose write fired the trigger, so the frame the body pushes keeps the
/// answer for the statements run inside it.
///
/// # Errors
///
/// Fails as [`run_as_owner`] does.
pub(crate) fn run_as_fired<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    owner: &Role<DB>,
    mut statements: Vec<Statement>,
    guard: Option<&Expr>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let Some(guard) = guard.filter(|guard| uses_stack(*guard)) else {
        return run_as_owner(function, owner, statements, schema, options);
    };
    let held = running_among(&[owner.name()]);
    for statement in statements.iter_mut().filter(|statement| !ignores_the_write(statement)) {
        let _: ControlFlow<()> = walk_expressions_mut(statement, |expression| {
            if expression == guard {
                expression.clone_from(&held);
            }
            ControlFlow::Continue(())
        });
    }
    let owner = ActionOwner::Declared(owner);
    let refusal = |table: &DB::Table| Some(binding_refusal::<DB>(function, table, owner));
    let (statements, _) = backed(owner, statements, &refusal, schema, options)?;
    let frame = crate::impls::expr_helpers::case_when(
        guard.clone(),
        string_literal(owner.name()),
        Some(string_literal(BODY_SKIPPED)),
    );
    Ok(framed(&frame, statements, None))
}

/// Rewrites translated `statements` that run as `owner`, as
/// [`run_as_owner`] does for a definer body. A table whose policies bind
/// `owner` and for which `refusal` answers `None` is one the statements hold
/// to those policies themselves, so they read and write its backing table.
///
/// # Errors
///
/// Refuses with `refusal` of a table whose policies bind `owner`.
pub(crate) fn run_as<DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    statements: Vec<Statement>,
    refusal: &dyn Fn(&DB::Table) -> Option<String>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let (statements, guarded) = backed(owner, statements, refusal, schema, options)?;
    Ok(if guarded { framed(&string_literal(owner.name()), statements, None) } else { statements })
}

/// [`run_as`] for the write a view of `owner` makes, whose frame names the
/// view's owner apart from a body running as that role.
///
/// # Errors
///
/// Fails as [`run_as`] does.
pub(crate) fn run_through_view<DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    statements: Vec<Statement>,
    refusal: &dyn Fn(&DB::Table) -> Option<String>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let (statements, guarded) = through_backing(owner, statements, refusal, schema, options)?;
    let frame = string_literal(&view_frame(owner.name()));
    Ok(if guarded { framed(&frame, statements, None) } else { statements })
}

/// `statements`, the body the caller's write through a view fires, holding
/// their writes to the caller's privileges. The frame names no view owner, so
/// no guard lets it through as it does the frame of the view's write below it.
pub(crate) fn run_as_caller<DB: sql_traits::traits::DatabaseLike>(
    statements: Vec<Statement>,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Vec<Statement> {
    if writes_rows(&statements, options) {
        framed(&string_literal(VIEW_WRITE), statements, None)
    } else {
        statements
    }
}

/// Whether one of `statements` writes rows of a table of the schema.
fn writes_rows<DB: sql_traits::traits::DatabaseLike>(
    statements: &[Statement],
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    statements.iter().any(|statement| {
        row_write(statement).is_some()
            && !super::body_storage::is_internal_write(statement, options)
    })
}

/// [`through_backing`] for the statements of a body, which evaluate a view
/// they write through as `owner`.
///
/// # Errors
///
/// Fails as [`through_backing`] does, and refuses a write through a view the
/// replica cannot read as `owner`.
fn backed<DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    statements: Vec<Statement>,
    refusal: &dyn Fn(&DB::Table) -> Option<String>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(Vec<Statement>, bool), Error> {
    let (mut statements, guarded) = through_backing(owner, statements, refusal, schema, options)?;
    let running_as = options.with_running_as(owner);
    for statement in &mut statements {
        super::create_view::judge_written_view(statement, schema, &running_as)?;
    }
    Ok((statements, guarded))
}

/// `statements` reading and writing the backing tables `owner` reaches, and
/// whether they run with `owner` on [`STACK`], which they do when some table
/// exempts `owner` or they write.
///
/// # Errors
///
/// Refuses with `refusal` of a table whose policies bind `owner`.
fn through_backing<DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    mut statements: Vec<Statement>,
    refusal: &dyn Fn(&DB::Table) -> Option<String>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(Vec<Statement>, bool), Error> {
    let guarded =
        exempting(owner, schema).next().transpose()?.is_some() || writes_rows(&statements, options);
    let running_as = options.with_running_as(owner);
    for statement in &mut statements {
        super::unbound_rows::name_declared_columns(statement, schema, options)?;
        let backing = |name: &ObjectName| {
            if super::body_storage::is_internal(name, options) {
                return Ok(None);
            }
            backing_or_refusal(owner, name, refusal, schema, options)
        };
        super::target_alias::hold_names(statement, |name| Ok(backing(name)?.is_some()))?;
        let outcome = walk_relations_mut(statement, |name: &mut ObjectName| {
            match backing(name) {
                Ok(Some(backing)) => {
                    *name = backing;
                    ControlFlow::Continue(())
                }
                Ok(None) => ControlFlow::Continue(()),
                Err(error) => ControlFlow::Break(error),
            }
        });
        if let ControlFlow::Break(error) = outcome {
            return Err(error);
        }
        super::create_view::read_refused_views_in_statement(statement, schema, &running_as)?;
    }
    Ok((statements, guarded))
}

/// Rewrites the translated body of `function`, an invoker trigger function,
/// to run as `owner`, whose definer body fired it, every statement and frame
/// under `guard`, the condition that the trigger fired inside a body of
/// `owner`.
///
/// A body naming a table whose policies bind `owner` raises a refusal under
/// `guard` in place of the body, since SQLite has no way to apply another
/// role's policies, and the trigger may never fire that way.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(crate) fn run_as_firing_owner<DB: sql_traits::traits::DatabaseLike>(
    function: &ObjectName,
    owner: ActionOwner<'_, DB>,
    statements: Vec<Statement>,
    guard: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let (statements, guarded) =
        backed_for_firing_owner(function, owner, statements, guard, schema, options)?;
    Ok(if guarded {
        framed(&string_literal(owner.name()), statements, Some(guard))
    } else {
        statements
    })
}

/// [`run_as_firing_owner`] without the frame, for statements whose own writes
/// belong to the write that fired the trigger, with whether that frame is due.
///
/// # Errors
///
/// Fails as [`run_as_firing_owner`] does.
pub(crate) fn backed_for_firing_owner<DB: sql_traits::traits::DatabaseLike>(
    function: &ObjectName,
    owner: ActionOwner<'_, DB>,
    statements: Vec<Statement>,
    guard: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(Vec<Statement>, bool), Error> {
    let refusal = |table: &DB::Table| {
        format!(
            "trigger function '{function}' runs as '{}', the owner of a SECURITY DEFINER \
             function whose write fires it, and reads or writes table '{}', whose row-level \
             security policies bind that owner. The translation cannot apply another role's \
             policies, only the caller's or none. Make the owner the table's owner or a \
             BYPASSRLS role, or declare the definer function SECURITY INVOKER.",
            owner.name(),
            table.table_name()
        )
    };
    for statement in &statements {
        let outcome = walk_relations(statement, |name: &ObjectName| {
            if super::body_storage::is_internal(name, options) {
                return ControlFlow::Continue(());
            }
            match binding_table(owner, name, schema, options) {
                Ok(Some(table)) => ControlFlow::Break(Ok(table)),
                Ok(None) => ControlFlow::Continue(()),
                Err(error) => ControlFlow::Break(Err(error)),
            }
        });
        if let ControlFlow::Break(bound) = outcome {
            let mut raised = ast_builder::raise_statement("ABORT", Some(&refusal(bound?)), None);
            crate::impls::translator_impls::condition_injection::inject_condition_into_dml_statement(
                &mut raised,
                guard.clone(),
            )?;
            return Ok((vec![raised], false));
        }
    }
    backed(owner, statements, &|table: &DB::Table| Some(refusal(table)), schema, options)
}

/// [`run_as_owner`] without the frame, for statements whose own writes belong
/// to the write that fired the trigger.
///
/// # Errors
///
/// Fails as [`run_as_owner`] does.
pub(crate) fn backed_for_definer<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    owner: ActionOwner<'_, DB>,
    statements: Vec<Statement>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let refusal = |table: &DB::Table| Some(binding_refusal::<DB>(function, table, owner));
    Ok(backed(owner, statements, &refusal, schema, options)?.0)
}

/// `statements` with a frame of `owner` on [`STACK`] around those that raise
/// no `RAISE(IGNORE)`, each push and pop under `guard` when given.
fn framed(owner: &Expr, statements: Vec<Statement>, guard: Option<&Expr>) -> Vec<Statement> {
    let mut wrapped = Vec::with_capacity(statements.len() + 2);
    let mut pushed = false;
    for statement in statements {
        let ignores = ignores_the_write(&statement);
        if ignores && pushed {
            wrapped.push(pop(owner_selection(), guard));
        } else if !ignores && !pushed {
            wrapped.push(push_frame(owner.clone(), guard));
        }
        pushed = !ignores;
        wrapped.push(statement);
    }
    if pushed {
        wrapped.push(pop(owner_selection(), guard));
    }
    wrapped
}

/// The tables whose row-level security exempts `owner`, each failed lookup
/// of a table's row-level security as an error in its place.
fn exempting<'s, DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'s, DB>,
    schema: &'s DB,
) -> impl Iterator<Item = Result<&'s DB::Table, Error>> + 's {
    schema.tables().filter_map(move |table| {
        match table.has_row_level_security(schema) {
            Ok(secured) => (secured && owner.exempts(table, schema)).then_some(Ok(table)),
            Err(error) => Some(Err(error.into())),
        }
    })
}

/// The tables, folded, whose row-level security exempts `owner`.
///
/// # Errors
///
/// Returns the error looking up a table's row-level security returns.
pub(crate) fn exempting_tables<DB: sql_traits::traits::DatabaseLike>(
    owner: &Role<DB>,
    schema: &DB,
) -> Result<BTreeSet<String>, Error> {
    exempting(ActionOwner::Declared(owner), schema)
        .map(|table| Ok(folded(&stored_table_name(table?))))
        .collect()
}

/// The backing table `owner` reads and writes in place of `name`, `None` when
/// `name` is not a table with one. The owner reads past the acting role's
/// grants, and past row-level security where the policies exempt it.
pub(crate) fn backing_name<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    owner: ActionOwner<'_, DB>,
    name: &ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ObjectName>, Error> {
    let refusal = |table: &DB::Table| Some(binding_refusal::<DB>(function, table, owner));
    backing_or_refusal(owner, name, &refusal, schema, options)
}

/// [`backing_name`] for a `SECURITY INVOKER` `function` called where the
/// code calling it runs as `owner`, which its body then runs as.
pub(crate) fn invoked_backing_name<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    owner: ActionOwner<'_, DB>,
    name: &ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ObjectName>, Error> {
    let refusal = |table: &DB::Table| {
        Some(format!(
            "function '{}' runs as '{}', the owner the code calling it runs as, and reads or \
             writes table '{}' as that role, whom the table's row-level security policies bind. \
             The translation cannot apply another role's policies, only the caller's or none. \
             Make the owner the table's owner or a BYPASSRLS role.",
            target_object_name(&function.target_name()),
            owner.name(),
            table.table_name()
        ))
    };
    backing_or_refusal(owner, name, &refusal, schema, options)
}

/// As [`backing_name`], refusing with `refusal` of a table whose policies
/// bind `owner`, and reading and writing the backing table of one for which
/// it answers `None`.
fn backing_or_refusal<DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    name: &ObjectName,
    refusal: &dyn Fn(&DB::Table) -> Option<String>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ObjectName>, Error> {
    if let Some(table) = binding_table(owner, name, schema, options)?
        && let Some(refusal) = refusal(table)
    {
        return Err(Error::forward_refusal(refusal));
    }
    let Some(table) = resolve_translation_table(schema, name)? else {
        return Ok(None);
    };
    if !has_backing_table(table, schema, options)? {
        return Ok(None);
    }
    Ok(Some(append_suffix(name, options.get_rls_table_suffix())))
}

/// The table `name` names when its row-level security policies bind
/// `owner`, which SQLite cannot apply.
fn binding_table<'s, DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    name: &ObjectName,
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<&'s DB::Table>, Error> {
    let Some(table) = resolve_translation_table(schema, name)? else {
        return Ok(None);
    };
    Ok((has_backing_table(table, schema, options)?
        && table.has_row_level_security(schema)?
        && !owner.exempts(table, schema))
    .then_some(table))
}

fn binding_refusal<DB: sql_traits::traits::DatabaseLike>(
    function: &DB::Function,
    table: &DB::Table,
    owner: ActionOwner<'_, DB>,
) -> String {
    format!(
        "function '{}' is SECURITY DEFINER and reads or writes table '{}' as its owner '{}', \
         whom the table's row-level security policies bind. The translation cannot apply \
         another role's policies, only the caller's or none. Make the owner the table's owner \
         or a BYPASSRLS role, or declare the function SECURITY INVOKER.",
        target_object_name(&function.target_name()),
        table.table_name(),
        owner.name()
    )
}

/// Whether `statement` can raise `RAISE(IGNORE)`, which ends the trigger and
/// keeps what it wrote.
pub(crate) fn ignores_the_write(statement: &Statement) -> bool {
    walk_expressions(statement, |expr| {
        if let Expr::Function(function) = expr
            && function
                .name
                .0
                .last()
                .and_then(ObjectNamePart::as_ident)
                .is_some_and(|ident| ident.value.eq_ignore_ascii_case("RAISE"))
            && let sqlparser::ast::FunctionArguments::List(list) = &function.args
            && matches!(
                list.args.first(),
                Some(sqlparser::ast::FunctionArg::Unnamed(sqlparser::ast::FunctionArgExpr::Expr(
                    Expr::Identifier(action)
                ))) if action.value.eq_ignore_ascii_case("IGNORE")
            )
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break()
}

/// Pushes the active or skipped frame of one body statement.
pub(crate) fn push_body_statement(condition: Option<Expr>) -> Statement {
    let owner = condition.map_or_else(
        || string_literal(BODY_STATEMENT),
        |condition| {
            crate::impls::expr_helpers::case_when(
                condition,
                string_literal(BODY_STATEMENT),
                Some(string_literal(BODY_STATEMENT_SKIPPED)),
            )
        },
    );
    push_frame(owner, None)
}

/// Pops the frame of the completed or skipped body statement.
pub(crate) fn pop_body_statement() -> Statement {
    pop(super::rls::one_of("owner", &[BODY_STATEMENT, BODY_STATEMENT_SKIPPED]), None)
}

fn push(owner: &str) -> Statement {
    push_frame(string_literal(owner), None)
}

fn owner_selection() -> Expr {
    Expr::In {
        expr: Box::new(Expr::Identifier(Ident::new("owner"))),
        target: InTarget::List(
            [BODY_STATEMENT, BODY_STATEMENT_SKIPPED, BODY_INVOCATION, BODY_INVOCATION_CANCELLED]
                .into_iter()
                .map(string_literal)
                .collect(),
        ),
        negated: true,
        global: false,
    }
}

/// The frames of [`owner_selection`] apart from those of writes through a view.
fn body_selection() -> Expr {
    let start = simple_function_expr(
        "substr",
        vec![
            Expr::Identifier(Ident::new("owner")),
            integer_literal(1),
            integer_literal(i64::try_from(VIEW_WRITE.len()).expect("a short prefix")),
        ],
        None,
    );
    Expr::BinaryOp {
        left: Box::new(owner_selection()),
        op: BinaryOperator::And,
        right: Box::new(Expr::BinaryOp {
            left: Box::new(start),
            op: BinaryOperator::NotEq,
            right: Box::new(string_literal(VIEW_WRITE)),
        }),
    }
}

/// The identity of the innermost invocation.
pub(crate) fn invocation_frame() -> Expr {
    Expr::Subquery(Box::new(single_expr_query(
        simple_function_expr("max", vec![Expr::Identifier(Ident::new("id"))], None),
        from_relation(plain_table_factor(stack_name())),
        Some(super::rls::one_of("owner", &[BODY_INVOCATION, BODY_INVOCATION_CANCELLED])),
    )))
}

/// Pushes an invocation independently of ownership and statement frames.
pub(crate) fn push_invocation(guard: Option<&Expr>) -> Statement {
    push_frame(string_literal(BODY_INVOCATION), guard)
}

/// Allocates and pushes a frame without changing `last_insert_rowid()`.
fn push_frame(owner: Expr, guard: Option<&Expr>) -> Statement {
    let next = Expr::Subquery(Box::new(single_expr_query(
        Expr::BinaryOp {
            left: Box::new(simple_function_expr(
                "coalesce",
                vec![
                    simple_function_expr("max", vec![Expr::Identifier(Ident::new("id"))], None),
                    integer_literal(0),
                ],
                None,
            )),
            op: BinaryOperator::Plus,
            right: Box::new(integer_literal(1)),
        },
        from_relation(plain_table_factor(stack_name())),
        None,
    )));
    ast_builder::insert(
        stack_name(),
        ["id", "owner"].into_iter().map(|name| ObjectName::from(vec![Ident::new(name)])).collect(),
        make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                vec![SelectItem::UnnamedExpr(next), SelectItem::UnnamedExpr(owner)],
                Vec::new(),
                guard.cloned(),
            ))),
        ),
    )
}

fn pop(selection: Expr, guard: Option<&Expr>) -> Statement {
    let innermost = innermost_frame(Some(selection));
    let selection = match guard {
        Some(guard) => {
            Expr::BinaryOp {
                left: Box::new(innermost),
                op: BinaryOperator::And,
                right: Box::new(Expr::Nested(Box::new(guard.clone()))),
            }
        }
        None => innermost,
    };
    ast_builder::delete(stack_name(), Some(selection))
}

fn stack_name() -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(Ident::new(STACK))])
}

fn is_stack(name: &ObjectName) -> bool {
    matches!(name.0.as_slice(), [ObjectNamePart::Identifier(ident)] if ident.value == STACK)
}
