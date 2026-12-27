//! Foreign key events owned by one translated body statement.

use alloc::{collections::BTreeSet, rc::Rc};
use core::fmt::Write as _;

use sql_traits::{
    structs::ConstraintDeferral,
    traits::{ColumnLike, ForeignKeyLike, FunctionLike, TableLike},
};
use sqlparser::ast::{
    ConstraintReferenceMatchKind, FunctionSecurity, Ident, ObjectName, ReferentialAction,
    Statement, TriggerEvent,
};

use super::{Key, Names, Parts, no_sqlite_key, quoted_name, sqlite, string_literal};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address,
        object_name::{
            last_ident_value_or_display, normalize_schema_qualified_object_name_for_sqlite,
            quoted_ident, resolve_stored_table, resolve_translation_table, stored_table_name,
            target_object_name,
        },
        privileges::references_table_with_backing,
        translator_impls::{definer, off_replica::OffReplica},
    },
    options::TranslationContext,
    sqlstate::message_prefix,
};

const SUFFIX: &str = "_body_records";

const CHECKS: &str = "pg2sqlite_key_body_checks";

/// The functions the live triggers run, folded, which decide the tables
/// [`observed`] answers alongside the replica.
fn live_functions<DB: sql_traits::traits::DatabaseLike>(
    options: &TranslationContext<'_, DB>,
) -> Vec<String> {
    let mut functions: Vec<String> = options
        .live_table_triggers()
        .iter()
        .filter_map(|trigger| trigger.function.as_ref())
        .map(super::super::trigger_slots::folded)
        .collect();
    functions.sort_unstable();
    functions.dedup();
    functions
}

/// The tables, folded, the body of the function `name`, declared as
/// `declared`, writes, every table of `schema` when the body cannot be read.
fn written_by<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    declared: Option<&DB::Function>,
    schema: &DB,
) -> BTreeSet<String> {
    use super::super::plpgsql::{ReadBodies, body_reach};
    body_reach(name, declared, schema, &mut ReadBodies::default()).map_or_else(
        || schema.tables().map(|table| table.stored_table_name().into_owned()).collect(),
        |reach| reach.written,
    )
}

/// Tables written by live bodies and the foreign key actions they start,
/// each body's writes kept in the batch cache when `kept`, which the caller
/// sets only while the cache holds `schema`.
///
/// The live bodies are those of the live triggers and of the definer functions
/// some acting role may execute, every definer function when the translation
/// names no acting role. A call made outside a body needs the acting role's
/// `EXECUTE`, and the bodies a body calls count with it.
fn observed<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    kept: bool,
) -> Result<BTreeSet<String>, Error> {
    use super::super::trigger_slots::folded;
    let mut tables = BTreeSet::new();
    let mut include = |name: &ObjectName, declared: Option<&DB::Function>| {
        if !kept {
            tables.extend(written_by(name, declared, schema));
            return;
        }
        let body = (address(schema), declared.map(address), folded(name));
        let held = options.batch_cache().borrow().body_captures.written_by(&body);
        let written = held.unwrap_or_else(|| {
            let written = Rc::new(written_by(name, declared, schema));
            options
                .batch_cache()
                .borrow_mut()
                .body_captures
                .keep_written_by(body, Rc::clone(&written));
            written
        });
        tables.extend(written.iter().cloned());
    };
    for trigger in options.live_table_triggers() {
        if let Some(function) = &trigger.function {
            include(function, crate::impls::trigger_function::trigger_function(schema, function)?);
        }
    }
    let mut served = None;
    for function in schema.functions() {
        if function.security_mode() != FunctionSecurity::Definer
            || definer::returns_trigger(function, schema)
            || definer::definer_owner(function, schema)?.is_none()
        {
            continue;
        }
        let roles = match &served {
            Some(roles) => roles,
            None => served.insert(crate::impls::session_variable::served_roles(schema, options)?),
        };
        let mut called = roles.is_empty();
        for role in roles {
            called = called || function.can_execute(*role, schema)?;
        }
        if called {
            include(&target_object_name(&function.target_name()), Some(function));
        }
    }
    loop {
        let mut changed = false;
        for table in schema.tables() {
            if tables.contains(table.stored_table_name().as_ref()) {
                continue;
            }
            if table.foreign_keys(schema)?.any(|key| {
                tables.contains(&folded(&target_object_name(&key.referenced_table_name())))
                    && [key.on_delete(schema), key.on_update(schema)]
                        .into_iter()
                        .any(super::writes_rows)
            }) {
                changed |= tables.insert(table.stored_table_name().into_owned());
            }
        }
        if !changed {
            return Ok(tables);
        }
    }
}

/// The closest body frame, absent when that frame was skipped.
fn active_frame() -> String {
    format!(
        "(SELECT CASE WHEN owner = '{}' THEN id END FROM {} WHERE owner IN ('{}', '{}') ORDER BY id DESC LIMIT 1)",
        definer::BODY_STATEMENT,
        definer::STACK,
        definer::BODY_STATEMENT,
        definer::BODY_STATEMENT_SKIPPED,
    )
}

/// Columns identifying a physical row, absent when every hidden alias is
/// shadowed.
fn identity<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
) -> Result<Option<Vec<Ident>>, Error> {
    let primary: Vec<_> = table
        .primary_key_columns(schema)?
        .map(|column| quoted_ident(column.column_name()))
        .collect();
    if !primary.is_empty() {
        return Ok(Some(primary));
    }
    let mut aliases = [Some("rowid"), Some("_rowid_"), Some("oid")];
    for column in table.columns(schema)? {
        for alias in &mut aliases {
            if alias.is_some_and(|alias| column.column_name().eq_ignore_ascii_case(alias)) {
                *alias = None;
            }
        }
    }
    Ok(aliases.into_iter().flatten().next().map(|alias| vec![quoted_ident(alias)]))
}

/// What the capture objects of one key read from the schema its bodies bind
/// against.
#[derive(Clone, PartialEq)]
struct BoundKey {
    /// The declaring table, as declared and as SQLite names it.
    table: (ObjectName, ObjectName),
    temporary: bool,
    name: String,
    constraint: KeyDefinition,
    referenced: ObjectName,
    referenced_columns: Vec<String>,
    identity: Option<Vec<Ident>>,
    /// The referenced table as declared, absent when the schema lacks it.
    parent: Option<ObjectName>,
    parent_identity: Option<Vec<Ident>>,
}

/// The catalog facts that identify a foreign key definition.
#[derive(Clone, PartialEq)]
struct KeyDefinition {
    host: Vec<String>,
    target: super::super::trigger_slots::TableKey,
    referenced: Vec<String>,
    actions: [ReferentialAction; 2],
    deferral: ConstraintDeferral,
    enforced: bool,
    match_kind: ConstraintReferenceMatchKind,
}

impl KeyDefinition {
    /// Captures a catalog key's definition.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        key: &super::ForeignKey<DB>,
        schema: &DB,
    ) -> Result<Self, Error> {
        Ok(Self {
            host: key
                .host_columns(schema)?
                .map(|column| column.stored_column_name().into_owned())
                .collect(),
            target: super::super::trigger_slots::table_key(&target_object_name(
                &key.referenced_table_name(),
            )),
            referenced: key
                .referenced_column_names()
                .map(|(name, quoted)| {
                    sql_traits::utils::identifier_resolution::stored_identifier(name, quoted)
                        .into_owned()
                })
                .collect(),
            actions: [key.on_delete(schema), key.on_update(schema)],
            deferral: key.deferral(schema),
            enforced: key.is_enforced(schema),
            match_kind: key.match_kind(schema),
        })
    }
}

/// The keys a schema binds bodies against, as the capture objects read them,
/// so two schemas binding equal keys keep the same captures.
#[derive(Clone, PartialEq)]
pub(crate) struct BoundKeys(Vec<BoundKey>);

impl BoundKeys {
    /// Every key `schema` binds.
    ///
    /// # Errors
    ///
    /// Fails when the schema cannot resolve a foreign key.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(schema: &DB) -> Result<Self, Error> {
        let mut keys = Vec::new();
        for table in schema.tables() {
            keys.extend(Key::read(table, schema)?);
        }
        keys.into_iter()
            .map(|key| {
                let parent = key.parent(schema)?;
                let table = stored_table_name(key.table);
                let sqlite_table =
                    normalize_schema_qualified_object_name_for_sqlite(schema, &table)?;
                Ok(BoundKey {
                    table: (table, sqlite_table),
                    temporary: key.table.is_temporary(),
                    referenced: normalize_schema_qualified_object_name_for_sqlite(
                        schema,
                        &target_object_name(&key.constraint.referenced_table_name()),
                    )?,
                    referenced_columns: key.referenced_columns(schema)?.to_vec(),
                    identity: identity(key.table, schema)?,
                    parent: parent.map(stored_table_name),
                    parent_identity: parent.map_or(Ok(None), |parent| identity(parent, schema))?,
                    constraint: KeyDefinition::of(key.constraint, schema)?,
                    name: key.name().to_owned(),
                })
            })
            .collect::<Result<_, Error>>()
            .map(Self)
    }
}

/// How the replica keeps one key's events for the body statement writing
/// them.
#[derive(PartialEq)]
struct Capture {
    /// The table declaring the key.
    table: ObjectName,
    /// Where the key sits among the keys its table declares.
    position: usize,
    temporary: bool,
    name: String,
    names: Names,
    on_delete: ReferentialAction,
    on_update: ReferentialAction,
    parts: Parts,
    identity: Option<Vec<Ident>>,
    parent_identified: bool,
    records: String,
}

/// Whether SQLite keeps no key for a foreign key, as [`no_sqlite_key`]
/// answers.
type NoKey<'n, DB> = dyn FnMut(&super::ForeignKey<DB>) -> Result<bool, Error> + 'n;

impl Capture {
    /// The capture of `key`, the key at `position` of its table, absent when
    /// no body statement records its events. `options` is the context its
    /// table is declared in, `observed` the tables live bodies write and
    /// `no_key` whether SQLite keeps no key for a foreign key.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        (key, position): (&Key<'_, DB>, usize),
        schema: &DB,
        replica: &DB,
        options: &TranslationContext<'_, DB>,
        (observed, no_key): (&BTreeSet<String>, &mut NoKey<'_, DB>),
    ) -> Result<Option<Self>, Error> {
        let Some(parent) = key.parent(schema)? else { return Ok(None) };
        let observed_child = observed.contains(key.table.stored_table_name().as_ref());
        let observed_parent = observed.contains(parent.stored_table_name().as_ref());
        if !(observed_child || observed_parent)
            || options.is_foreign_keys_omitted()
            || key.constraint.deferral(schema) == ConstraintDeferral::InitiallyDeferred
            || match resolve_stored_table(replica, &stored_table_name(key.table))? {
                Some(child) => OffReplica::of_table(child, replica, options)?.is_some(),
                None => false,
            }
            || no_key(key.constraint)?
            || key.references_withheld(replica, options)?
        {
            return Ok(None);
        }
        let identity = if observed_child { identity(key.table, schema)? } else { None };
        let parent_identified = observed_parent && self::identity(parent, schema)?.is_some();
        let parts = Parts::of(
            key,
            schema,
            replica,
            references_table_with_backing(
                replica,
                &target_object_name(&key.constraint.referenced_table_name()),
                options,
            )?,
            options,
        )?;
        let names = key.names();
        let records = quoted_ident(&format!("{}{SUFFIX}", names.base)).to_string();
        let [(_, on_delete), (_, on_update)] = key.actions(schema);
        let capture = Self {
            table: stored_table_name(key.table),
            position,
            temporary: key.table.is_temporary(),
            name: key.name().to_owned(),
            names,
            on_delete,
            on_update,
            parts,
            identity,
            parent_identified,
            records,
        };
        if capture.identity.is_none()
            && !capture.actions().any(|action| capture.parent_side(action).is_some())
        {
            return Ok(None);
        }
        Ok(Some(capture))
    }

    /// The actions the key takes on a delete and on an update of its
    /// referenced row.
    fn actions(&self) -> impl Iterator<Item = ReferentialAction> {
        [self.on_delete, self.on_update].into_iter()
    }

    fn parent_side(&self, action: ReferentialAction) -> Option<u8> {
        if !self.parent_identified {
            return None;
        }
        match action {
            ReferentialAction::NoAction => Some(1),
            ReferentialAction::Restrict if self.parts.references_itself() => Some(2),
            _ => None,
        }
    }

    fn identity_fields(&self) -> Vec<String> {
        (0..self.identity.as_ref().map_or(0, Vec::len))
            .map(|index| format!("identity_{index}"))
            .collect()
    }

    fn key_fields(&self) -> Vec<String> {
        (0..self.parts.columns.len()).map(|index| format!("key_{index}")).collect()
    }

    fn create(&self) -> Result<Vec<Statement>, Error> {
        let fields =
            self.identity_fields().into_iter().chain(self.key_fields()).collect::<Vec<_>>();
        let mut statements = sqlite(
            &format!(
                "CREATE {}TABLE IF NOT EXISTS {} (frame INTEGER NOT NULL, side INTEGER NOT NULL, {});",
                if self.temporary { "TEMP " } else { "" },
                self.records,
                fields.join(", "),
            ),
            |parser| parser.parse_statements(),
        )?;
        statements.extend(self.create_index()?);
        Ok(statements)
    }

    fn create_index(&self) -> Result<Vec<Statement>, Error> {
        sqlite(
            &format!(
                "CREATE INDEX IF NOT EXISTS {} ON {} (frame, side);",
                quoted_ident(&format!("{}{SUFFIX}_frame", self.names.base)),
                self.records,
            ),
            |parser| parser.parse_statements(),
        )
    }

    fn record(
        &self,
        side: u8,
        values: &[String],
        identities: &[String],
        condition: &str,
    ) -> String {
        let fields =
            self.key_fields().into_iter().chain(self.identity_fields()).collect::<Vec<_>>();
        let values = values.iter().cloned().chain(identities.iter().cloned()).collect::<Vec<_>>();
        let same = fields
            .iter()
            .zip(&values)
            .map(|(field, value)| format!("{field} IS NOT DISTINCT FROM {value}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        format!(
            "INSERT INTO {records} (frame, side, {fields}) SELECT {frame}, {side}, {values} WHERE {frame} IS NOT NULL AND ({condition}) AND NOT EXISTS (SELECT 1 FROM {records} WHERE frame = {frame} AND side = {side} AND {same});",
            records = self.records,
            fields = fields.join(", "),
            frame = active_frame(),
            values = values.join(", "),
        )
    }

    fn child_write(&self, event: &TriggerEvent) -> String {
        let Some(identity) = &self.identity else { return String::new() };
        let mut body = String::new();
        let old_identity = self
            .identity_fields()
            .iter()
            .zip(identity)
            .map(|(field, column)| format!("{field} IS NOT DISTINCT FROM OLD.{column}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let old_key = self
            .key_fields()
            .iter()
            .zip(&self.parts.columns)
            .map(|(field, column)| format!("{field} IS NOT DISTINCT FROM OLD.{column}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let changed = self
            .parts
            .columns
            .iter()
            .map(|column| format!("OLD.{column} IS DISTINCT FROM NEW.{column}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        match event {
            TriggerEvent::Delete => {
                return format!(
                    "DELETE FROM {} WHERE side = 0 AND {old_identity} AND {old_key};",
                    self.records
                );
            }
            TriggerEvent::Update(_) => {
                let _ = write!(
                    body,
                    "DELETE FROM {} WHERE side = 0 AND {old_identity} AND {old_key} AND ({changed});",
                    self.records
                );
                let assignments = self
                    .identity_fields()
                    .iter()
                    .zip(identity)
                    .map(|(field, column)| format!("{field} = NEW.{column}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = write!(
                    body,
                    "UPDATE {} SET {assignments} WHERE side = 0 AND {old_identity} AND {old_key};",
                    self.records
                );
            }
            TriggerEvent::Insert => {}
            TriggerEvent::Truncate => return body,
        }
        let nonnull = self
            .parts
            .columns
            .iter()
            .map(|column| format!("NEW.{column} IS NOT NULL"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let condition = if matches!(event, TriggerEvent::Update(_)) {
            format!("{nonnull} AND ({changed})")
        } else {
            nonnull
        };
        let values =
            self.parts.columns.iter().map(|column| format!("NEW.{column}")).collect::<Vec<_>>();
        let identities = identity.iter().map(|column| format!("NEW.{column}")).collect::<Vec<_>>();
        body.push_str(&self.record(0, &values, &identities, &condition));
        body
    }

    fn parent_write(&self, event: &TriggerEvent) -> String {
        let action = match event {
            TriggerEvent::Delete => self.on_delete,
            TriggerEvent::Update(_) => self.on_update,
            _ => return String::new(),
        };
        let Some(side) = self.parent_side(action) else { return String::new() };
        let values = self
            .parts
            .referenced_columns
            .iter()
            .map(|column| format!("OLD.{column}"))
            .collect::<Vec<_>>();
        let mut condition = values
            .iter()
            .map(|value| format!("{value} IS NOT NULL"))
            .collect::<Vec<_>>()
            .join(" AND ");
        if matches!(event, TriggerEvent::Update(_)) {
            let changed = self
                .parts
                .referenced_columns
                .iter()
                .map(|column| format!("OLD.{column} IS DISTINCT FROM NEW.{column}"))
                .collect::<Vec<_>>()
                .join(" OR ");
            let _ = write!(condition, " AND ({changed})");
        }
        self.record(
            side,
            &values,
            &vec!["NULL".to_string(); self.identity_fields().len()],
            &condition,
        )
    }

    /// Appends to `checks` the statements checking and clearing this key's
    /// events of the frame `NEW.frame`, in the body of the trigger on
    /// [`CHECKS`].
    fn checks(&self, checks: &mut String) {
        let keys = self.key_fields();
        let referenced = self
            .parts
            .referenced_columns
            .iter()
            .zip(&keys)
            .map(|(column, field)| format!("parent.{column} = captured.{field}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let referencing = self
            .parts
            .columns
            .iter()
            .zip(&keys)
            .map(|(column, field)| format!("child.{column} = captured.{field}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let missing = format!(
            "NOT EXISTS (SELECT 1 FROM {} AS parent WHERE {referenced})",
            self.parts.referenced
        );
        let names = &self.names;
        for (side, sqlstate, setting) in [
            (2, sqlstate::pg::RESTRICT_VIOLATION, "RESTRICT setting of "),
            (1, sqlstate::pg::FOREIGN_KEY_VIOLATION, ""),
        ] {
            if !self.actions().any(|action| self.parent_side(action) == Some(side)) {
                continue;
            }
            let message = format!(
                "{}update or delete on table \"{}\" violates {setting}foreign key constraint \"{}\" on table \"{}\"",
                message_prefix(sqlstate),
                names.parent,
                self.name,
                names.child
            );
            let _ = write!(
                checks,
                "SELECT RAISE(ABORT, {}) WHERE EXISTS (SELECT 1 FROM {} AS captured WHERE captured.frame = NEW.frame AND captured.side = {side} AND {missing} AND EXISTS (SELECT 1 FROM {} AS child WHERE {referencing}));",
                string_literal(&message),
                self.records,
                self.parts.referencing
            );
        }
        if let Some(identity) = &self.identity {
            let identities = identity
                .iter()
                .zip(self.identity_fields())
                .map(|(column, field)| {
                    format!("child.{column} IS NOT DISTINCT FROM captured.{field}")
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let message = format!(
                "{}insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                message_prefix(sqlstate::pg::FOREIGN_KEY_VIOLATION),
                names.child,
                self.name
            );
            let _ = write!(
                checks,
                "SELECT RAISE(ABORT, {}) WHERE EXISTS (SELECT 1 FROM {} AS captured WHERE captured.frame = NEW.frame AND captured.side = 0 AND {missing} AND EXISTS (SELECT 1 FROM {} AS child WHERE {identities} AND {referencing}));",
                string_literal(&message),
                self.records,
                self.parts.referencing
            );
        }
        let _ = write!(checks, "DELETE FROM {} WHERE frame = NEW.frame;", self.records);
    }
}

impl Capture {
    fn recording(&self, table: &ObjectName, event: &TriggerEvent) -> String {
        let mut body = String::new();
        let name = quoted_name(table);
        if name == self.parts.referencing {
            body.push_str(&self.child_write(event));
        }
        if name == quoted_name(&self.parts.referenced) {
            body.push_str(&self.parent_write(event));
        }
        body
    }

    fn observers(&self) -> Result<Vec<Statement>, Error> {
        let mut observers = String::new();
        let parent = self.parts.referenced.to_string();
        for (side, table) in [("child", &self.parts.referencing), ("parent", &parent)] {
            for (label, event) in [
                ("insert", TriggerEvent::Insert),
                ("update", TriggerEvent::Update(Vec::new())),
                ("delete", TriggerEvent::Delete),
            ] {
                let body = if side == "child" {
                    self.child_write(&event)
                } else {
                    self.parent_write(&event)
                };
                if body.is_empty() {
                    continue;
                }
                let name = quoted_ident(&format!("{}_body_{side}_{label}", self.names.base));
                let _ = write!(
                    observers,
                    "CREATE {}TRIGGER {name} AFTER {event} ON {table} FOR EACH ROW WHEN EXISTS (SELECT 1 FROM {} WHERE owner = '{}') BEGIN {body} END;",
                    if self.temporary { "TEMP " } else { "" },
                    definer::STACK,
                    definer::BODY_STATEMENT,
                );
            }
        }
        sqlite(&observers, |parser| parser.parse_statements())
    }
}

/// Every capture the replica keeps in one state.
#[derive(Default, PartialEq)]
pub(crate) struct Captures(Vec<Capture>);

impl Captures {
    /// The captures of the keys `options` binds bodies against with the
    /// replica in `schema`, decided under the context the keys' tables are
    /// declared in, once for each state of the replica: its shape, the class
    /// of the keys bodies bind against, the tables live bodies write and the
    /// triggers the batch leaves.
    ///
    /// # Errors
    ///
    /// Fails when the schema cannot resolve a foreign key.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Rc<Self>, Error> {
        let options = options.declaring();
        let written = options.body_key_schema().unwrap_or(schema);
        let (replica, bound) = (address(schema), address(written));
        let cache = options.batch_cache();
        let held = {
            let cache = cache.borrow();
            cache.holds(replica) && cache.holds(bound)
        };
        if !held {
            let observed = observed(schema, &options, false)?;
            return Ok(Rc::new(Self::decided(schema, written, &options, &observed)?));
        }
        let class = cache.borrow().key_classes.class(bound);
        let class = if let Some(class) = class {
            class
        } else {
            let keys = BoundKeys::of(written)?;
            cache.borrow_mut().key_classes.classify(bound, keys)
        };
        let functions = live_functions(&options);
        let kept = cache.borrow().body_captures.observed(replica, &functions);
        let observed = if let Some(observed) = kept {
            observed
        } else {
            let observed = Rc::new(observed(schema, &options, true)?);
            cache.borrow_mut().body_captures.keep_observed(
                replica,
                functions,
                Rc::clone(&observed),
            );
            observed
        };
        let state = (replica, class);
        let batch = options.batch_triggers();
        let kept = cache.borrow().body_captures.of(state, &observed, batch);
        if let Some(kept) = kept {
            return Ok(kept);
        }
        let captures = Rc::new(Self::decided(schema, written, &options, &observed)?);
        cache.borrow_mut().body_captures.keep(state, observed, batch, Rc::clone(&captures));
        Ok(captures)
    }

    /// The captures of the keys `written` binds, with the replica in
    /// `schema`, under `options`, the context their tables are declared in,
    /// live bodies writing `observed`.
    fn decided<DB: sql_traits::traits::DatabaseLike>(
        schema: &DB,
        written: &DB,
        options: &TranslationContext<'_, DB>,
        observed: &BTreeSet<String>,
    ) -> Result<Self, Error> {
        if options.is_foreign_keys_omitted() {
            return Ok(Self::default());
        }
        let replica = address(schema);
        let batch = options.batch_triggers();
        let cache = options.batch_cache();
        let held = cache.borrow().holds(replica);
        let mut no_key = |key: &super::ForeignKey<DB>| {
            let table = super::super::trigger_slots::table_key(&target_object_name(
                &key.referenced_table_name(),
            ));
            // The columns decide only where the acting roles read different
            // ones.
            let columns = if options.get_runtime_role_function().is_some() {
                key.referenced_column_names().map(|(name, _)| name.to_owned()).collect()
            } else {
                Vec::new()
            };
            let name = (table, columns);
            let kept = held.then(|| cache.borrow().body_captures.no_key(replica, batch, &name));
            if let Some(Some(answer)) = kept {
                return Ok(answer);
            }
            let answer = no_sqlite_key(
                &target_object_name(&key.referenced_table_name()),
                key.referenced_column_names(),
                schema,
                options,
            )?;
            if held {
                cache.borrow_mut().body_captures.keep_no_key(replica, batch, name, answer);
            }
            Ok(answer)
        };
        let mut captures = Vec::new();
        for table in written.tables() {
            for (position, key) in Key::of(table, written, options)?.iter().enumerate() {
                captures.extend(Capture::of(
                    (key, position),
                    written,
                    schema,
                    options,
                    (observed, &mut no_key),
                )?);
            }
        }
        Ok(Self(captures))
    }

    /// Whether no key is captured, so no body statement checks one.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The captures of the keys `table` declares.
    fn of_table<'c, T: TableLike>(&'c self, table: &'c T) -> impl Iterator<Item = &'c Capture> {
        let table = stored_table_name(table);
        self.0.iter().filter(move |capture| capture.table == table)
    }

    /// The tables declaring the key of a capture one of `self` and `other`
    /// keeps and the other does not, whose translation creates its objects.
    pub(crate) fn moved<'c>(&'c self, other: &'c Self) -> impl Iterator<Item = &'c ObjectName> {
        let only = |kept: &'c Self, other: &'c Self| {
            kept.0.iter().filter(move |capture| !other.0.contains(capture))
        };
        only(self, other).chain(only(other, self)).map(|capture| &capture.table)
    }
}

/// Records the row before any user body can change it again.
///
/// # Errors
///
/// Fails when the schema cannot resolve a foreign key.
pub(crate) fn record<DB: sql_traits::traits::DatabaseLike>(
    table: &ObjectName,
    event: &TriggerEvent,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let mut body = String::new();
    for capture in &Captures::of(schema, options)?.0 {
        body.push_str(&capture.recording(table, event));
    }
    sqlite(&body, |parser| parser.parse_statements())
}

/// Checks and clears the key events of the active body statement, through
/// the trigger [`KeyChecks`] keeps on [`CHECKS`].
///
/// # Errors
///
/// Fails when the schema cannot resolve a foreign key.
pub(crate) fn checks<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    if Captures::of(schema, options)?.is_empty() {
        return Ok(Vec::new());
    }
    sqlite(&format!("INSERT INTO {CHECKS} (frame) VALUES ({});", active_frame()), |parser| {
        parser.parse_statements()
    })
}

/// The trigger every body statement's key checks run in, as the statements
/// translated so far leave it.
#[derive(Clone, Default)]
pub(crate) struct KeyChecks {
    /// The captures it checks, absent before the batch emits it.
    installed: Option<Rc<Captures>>,
    view_created: bool,
}

impl KeyChecks {
    /// The statements moving the trigger to check `captures`, absent when it
    /// already does. The drop runs before the capture storage changes and
    /// the creation after it, which is empty when no capture is left.
    ///
    /// # Errors
    ///
    /// Fails when a generated statement does not parse.
    pub(crate) fn follow(
        &mut self,
        captures: &Rc<Captures>,
    ) -> Result<Option<(Statement, Vec<Statement>)>, Error> {
        let held = self.installed.replace(Rc::clone(captures));
        let unchanged = match &held {
            Some(held) => Rc::ptr_eq(held, captures) || **held == **captures,
            None => captures.0.is_empty(),
        };
        if unchanged {
            return Ok(None);
        }
        let drop = Statement::DropTrigger(sqlparser::ast::DropTrigger {
            if_exists: true,
            trigger_name: ObjectName::from(vec![Ident::new(CHECKS)]),
            table_name: None,
            option: None,
        });
        if captures.0.is_empty() {
            return Ok(Some((drop, Vec::new())));
        }
        let mut text = String::new();
        if !core::mem::replace(&mut self.view_created, true) {
            let _ =
                write!(text, "CREATE VIEW IF NOT EXISTS {CHECKS} AS SELECT NULL AS frame WHERE 0;");
        }
        let _ = write!(
            text,
            "CREATE TRIGGER {CHECKS} INSTEAD OF INSERT ON {CHECKS} FOR EACH ROW WHEN NEW.frame IS NOT NULL BEGIN "
        );
        for capture in &captures.0 {
            capture.checks(&mut text);
        }
        text.push_str(" END;");
        Ok(Some((drop, sqlite(&text, |parser| parser.parse_statements())?)))
    }
}

/// Declares the capture tables and row observers for the keys of `table`.
///
/// # Errors
///
/// Fails when the schema cannot resolve a foreign key.
pub(crate) fn declared<DB: sql_traits::traits::DatabaseLike>(
    table: &ObjectName,
    added: Option<usize>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let captures = Captures::of(schema, options)?;
    let written = options.body_key_schema().unwrap_or(schema);
    let Some(declared) = resolve_translation_table(written, table)? else { return Ok(Vec::new()) };
    let skipped = match added {
        Some(added) => Key::of(declared, written, options)?.len().saturating_sub(added),
        None => 0,
    };
    let mut statements = Vec::new();
    for capture in captures.of_table(declared).filter(|capture| capture.position >= skipped) {
        statements.extend(capture.create()?);
        statements.extend(capture.observers()?);
    }
    Ok(statements)
}

/// Whether a table holds internal body-statement key events.
pub(crate) fn is_capture_table(name: &ObjectName) -> bool {
    let name = last_ident_value_or_display(name);
    name.contains(super::MARKER) && name.ends_with(SUFFIX)
}
