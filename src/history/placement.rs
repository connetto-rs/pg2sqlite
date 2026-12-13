//! One stage over the emitted units that decides each object's home file.
//!
//! A permanent view or trigger binds unqualified names to its own database and
//! may not name another, so whatever reads attached storage, directly or
//! through such a view, is emitted `TEMP`.

use alloc::collections::{BTreeMap, BTreeSet};
use core::ops::ControlFlow;

use sql_traits::{
    structs::ParserDB,
    traits::{DatabaseLike, TableLike, ViewLike},
    utils::walk::{Walk, walk_statements_mut},
};
use sqlparser::ast::{
    AlterTableOperation, ColumnOption, CreateTable, CreateTrigger, FromTable, Grant, GrantObjects,
    ObjectName, ObjectNamePart, ObjectType, RenameTableNameKind, Revoke, SetExpr, Statement,
    TableConstraint, TableFactor, TableObject,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{last_ident_value_or_display, quoted_ident},
        privileges::has_backing_table,
        scoped_relations::relation_occurrences,
        translator_impls::{
            drop_column_rebuild::as_declared,
            overlay::{is_overlaid, is_overlay_table},
            reentry::is_marker_table,
            rls::resolve_trigger_table_name,
            table_shape::creation,
        },
    },
    manifest::Placement,
    options::{AttachedTables, Pg2SqliteOptions, TranslationContext},
    traits::translator::TranslatorWithContext,
};

/// The database files an initialization belongs to, as a set over the main,
/// the attached and the connection-local `temp` storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Files(u8);

impl Files {
    /// The main database file.
    pub(crate) const MAIN: Self = Self(1);
    /// The attached database file.
    pub(crate) const ATTACHED: Self = Self(2);
    /// The connection-local `temp` storage.
    pub(crate) const CONNECTION: Self = Self(4);

    /// Whether `other` is a subset of `self`.
    #[must_use]
    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether the home of a `placement` is among the replayed files.
    #[must_use]
    pub(crate) fn contains_placement(self, placement: Placement) -> bool {
        match placement {
            Placement::Main => self.contains(Self::MAIN),
            Placement::Attached => self.contains(Self::ATTACHED),
            Placement::Temp => self.contains(Self::CONNECTION),
        }
    }
}

impl core::ops::BitOr for Files {
    type Output = Self;
    fn bitor(self, other: Self) -> Self::Output {
        Self(self.0 | other.0)
    }
}

/// Where each created table, view and index lives, keyed as SQLite folds
/// names.
pub(crate) type Homes = BTreeMap<HomeKey, Placement>;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HomeKey {
    main: bool,
    name: String,
}

/// Where the table, view or index named `name` lives, `Main` for an object
/// the batch does not create.
pub(crate) fn home(homes: &Homes, name: &str) -> Placement {
    homes.get(&unqualified_key(name)).copied().unwrap_or(Placement::Main)
}

/// Where the table, view or index `name` lives, `Main` for an object the
/// batch does not create.
pub(crate) fn home_of(homes: &Homes, name: &ObjectName) -> Placement {
    if name.0.len() > 1
        && name.0[0].as_ident().is_some_and(|schema| schema.value.eq_ignore_ascii_case("temp"))
    {
        Placement::Temp
    } else {
        homes.get(&key_of(name)).copied().unwrap_or(Placement::Main)
    }
}

/// The placement of every object, with the emitted statements qualified and
/// marked to match.
pub(crate) struct Placed {
    /// The home of each created object, keyed by its SQLite-folded name.
    pub(crate) homes: Homes,
    /// Whether any attached tables are configured.
    pub(crate) attached_configured: bool,
    /// The files each source unit's objects live in.
    pub(crate) unit_files: Vec<Files>,
    /// The home of each source table's logical name, for a statement that
    /// writes a table the batch does not create.
    pub(crate) logical_storage: Homes,
    /// The home of each created trigger, keyed by its SQLite-folded name.
    pub(crate) trigger_homes: Homes,
    /// The name the attached database is attached under, empty when none.
    pub(crate) attached_schema: String,
}

impl Placed {
    /// Where the table, view or index named `name` lives.
    pub(crate) fn home(&self, name: &str) -> Placement {
        home(&self.homes, name)
    }

    /// The SQLite database the table, view or index named `name` lives in,
    /// `main`, `temp` or the name the attached database is attached under.
    pub(crate) fn database(&self, name: &str) -> &str {
        match self.home(name) {
            Placement::Main => "main",
            Placement::Attached => &self.attached_schema,
            Placement::Temp => "temp",
        }
    }

    /// Places a rebound statement, keeping the home of the object it creates.
    pub(crate) fn place_rebound(&mut self, statement: &mut Statement) -> Result<Placement, Error> {
        place_statement(
            statement,
            &self.attached_schema,
            &self.homes,
            &self.logical_storage,
            &mut self.trigger_homes,
        )
    }

    /// Whether the object a statement creates, changes or writes lives in the
    /// connection's `temp` storage.
    pub(crate) fn is_connection_local(&self, statement: &Statement) -> bool {
        is_connection_local(statement, &self.homes, &self.logical_storage, &self.trigger_homes)
    }

    /// Where the object a statement creates, changes or writes lives.
    pub(crate) fn statement_home(&self, statement: &Statement) -> Placement {
        statement_placement(statement, &self.homes, &self.logical_storage, &self.trigger_homes)
    }
}

/// Places objects while retaining source execution order.
///
/// With attached tables, a batch translated against `earlier`, the schema the
/// database holds before it, places each earlier table and view the batch
/// reaches or `reached` names where an earlier translation put it.
pub(crate) fn place<'r>(
    sources: &[Statement],
    emitted: &mut [Vec<Statement>],
    schema: &ParserDB,
    earlier: Option<&ParserDB>,
    reached: impl IntoIterator<Item = &'r str>,
    options: &Pg2SqliteOptions,
) -> Result<Placed, Error> {
    let attached = options.get_attached_tables();
    let rebuilt = match (attached, earlier) {
        (Some(_), Some(earlier)) => {
            rebuilt_earlier(earlier, (sources, &*emitted), reached, options)?
        }
        _ => Vec::new(),
    };
    let units: Vec<(&Statement, &[Statement])> = rebuilt
        .iter()
        .map(|(source, translated)| (source, translated.as_slice()))
        .chain(sources.iter().zip(emitted.iter().map(Vec::as_slice)))
        .collect();
    let (homes, logical_storage) = layout(&units, schema, &TranslationContext::new(options))?;
    drop(units);
    let mut trigger_homes = Homes::new();
    // An earlier trigger keeps the home its object's translation gave it, so
    // the batch dropping it drops it where it lives.
    for statement in rebuilt.iter().flat_map(|(_, translated)| translated) {
        if let Statement::CreateTrigger(trigger) = statement {
            let placement =
                statement_placement(statement, &homes, &logical_storage, &trigger_homes);
            trigger_homes.insert(key_of(&trigger.name), placement);
        }
    }
    let mut placed_unit_files = Vec::with_capacity(sources.len());
    let attached_schema =
        attached.map_or_else(String::new, |attached| attached.schema().to_owned());
    for (source, statements) in sources.iter().zip(emitted.iter_mut()) {
        let files = unit_files(
            source,
            statements,
            &attached_schema,
            &homes,
            &logical_storage,
            &mut trigger_homes,
        )?;
        placed_unit_files.push(files);
    }
    Ok(Placed {
        homes,
        attached_configured: attached.is_some(),
        unit_files: placed_unit_files,
        logical_storage,
        trigger_homes,
        attached_schema,
    })
}

/// Where every object `units` create lives, and where each table of `schema`
/// keeps its rows under its logical name.
fn layout(
    units: &[(&Statement, &[Statement])],
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<(Homes, Homes), Error> {
    let storage = match options.get_attached_tables() {
        Some(attached) => attached_storage(units, attached, schema, options)?,
        None => BTreeSet::new(),
    };
    let mut homes = homes(units, schema, &storage);
    let mut logical_storage = Homes::new();
    for table in schema.tables() {
        let physical = resolve_trigger_table_name(table.table_name(), table, schema, options)?;
        let mut physical_key = HomeKey { main: !table.temporary, name: key(&physical) };
        if !homes.contains_key(&physical_key) {
            physical_key.main = false;
        }
        // Nothing the batch emits relocates a table it does not create.
        let placement = homes.get(&physical_key).copied().unwrap_or_else(|| {
            if table.temporary {
                Placement::Temp
            } else if storage.contains(&physical_key.name) {
                Placement::Attached
            } else {
                Placement::Main
            }
        });
        let logical_key = HomeKey { main: physical_key.main, name: key(table.table_name()) };
        homes.insert(physical_key, placement);
        logical_storage.insert(logical_key, placement);
    }
    Ok((homes, logical_storage))
}

/// The `temp` statements that recreate, on a new connection, the connection
/// objects of every persistent table, view and trigger `schema` holds once
/// `sources`, the committed statements of the batch, have run, `None` without
/// attached tables, where no such object lives in `temp`.
///
/// The creations translate as one batch declaring them would, against
/// `schema` and in `context`, so each object takes the grants, policies,
/// owners and sibling triggers `schema` gives it. Tables come first, then
/// views, then triggers, so each object exists before a trigger on it. A
/// trigger on a `TEMP` relation is left to the batch that created it.
pub(crate) fn final_connection(
    schema: &ParserDB,
    sources: &[&Statement],
    context: &TranslationContext<'_>,
) -> Result<Option<Vec<Statement>>, Error> {
    let Some(attached) = context.get_attached_tables() else { return Ok(None) };
    let temporary = temporary_relations(schema, sources.iter().copied());
    let mut creations = Vec::new();
    for table in schema.tables().filter(|table| !table.temporary) {
        creations.push(Statement::CreateTable(as_declared(table, schema)?));
    }
    creations.extend(schema.views().filter(|view| !view.is_temporary()).map(creation));
    creations.extend(
        final_triggers(schema, sources)
            .into_iter()
            .filter(|trigger| !temporary.contains(&folded(&trigger.table_name)))
            .map(Statement::CreateTrigger),
    );
    let translated = crate::pg2sqlite::translate_creations(&creations, schema, context)?;
    let units: Vec<(&Statement, &[Statement])> =
        creations.iter().zip(translated.iter().map(Vec::as_slice)).collect();
    let (homes, logical_storage) = layout(&units, schema, context)?;
    drop(units);
    let mut trigger_homes = Homes::new();
    let mut connection = Vec::new();
    for mut statement in translated.into_iter().flatten() {
        let placement = place_statement(
            &mut statement,
            attached.schema(),
            &homes,
            &logical_storage,
            &mut trigger_homes,
        )?;
        if placement == Placement::Temp {
            connection.push(statement);
        }
    }
    Ok(Some(connection))
}

/// The translations of the views and the tables a view stands for that
/// `earlier` holds and a statement of `sources` or `emitted` or `reached`
/// names, and of those the views they emit read in turn. A name the batch
/// creates, drops, alters or renames is left to the batch.
///
/// A view an earlier translation emitted reads what its translation against
/// `earlier` reads, which tells whether it lives in `temp`.
fn rebuilt_earlier<'r>(
    earlier: &ParserDB,
    (sources, emitted): (&[Statement], &[Vec<Statement>]),
    reached: impl IntoIterator<Item = &'r str>,
    options: &Pg2SqliteOptions,
) -> Result<Vec<(Statement, Vec<Statement>)>, Error> {
    let mut done = BTreeSet::new();
    let mut pending: Vec<String> = reached.into_iter().map(key).collect();
    for statement in sources {
        add_reached_names(statement, &mut pending);
    }
    for statement in emitted.iter().flatten() {
        add_changed_names(statement, &mut done);
        add_reached_names(statement, &mut pending);
    }
    let context = TranslationContext::new(options);
    let context = context.with_written_schema(earlier);
    let mut rebuilt = Vec::new();
    while let Some(name) = pending.pop() {
        if done.contains(&name) {
            continue;
        }
        let source = earlier_creation(earlier, &name, &context)?;
        done.insert(name);
        let Some(source) = source else { continue };
        let translated = source.translate_with_warnings(earlier, &context, &mut |_| {})?;
        for statement in &translated {
            if let Statement::CreateView(view) = statement {
                pending.extend(
                    relation_occurrences(&view.query)
                        .iter()
                        .map(|name| key(&last_ident_value_or_display(name))),
                );
            }
        }
        rebuilt.push((source, translated));
    }
    Ok(rebuilt)
}

/// Adds the tables, views and indexes `statement` creates, drops, alters or
/// renames to `names`, under each name they have before and after it.
fn add_changed_names(statement: &Statement, names: &mut BTreeSet<String>) {
    let mut add = |name: &ObjectName| {
        names.insert(key(&last_ident_value_or_display(name)));
    };
    match statement {
        Statement::CreateTable(CreateTable { name, .. })
        | Statement::CreateVirtualTable { name, .. } => add(name),
        Statement::CreateView(view) => add(&view.name),
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::View | ObjectType::Index,
            names: dropped,
            ..
        } => dropped.iter().for_each(add),
        Statement::AlterTable(alter) => {
            add(&alter.name);
            for operation in &alter.operations {
                if let AlterTableOperation::RenameTable {
                    table_name: RenameTableNameKind::As(to) | RenameTableNameKind::To(to),
                } = operation
                {
                    add(to);
                }
            }
        }
        Statement::RenameTable(renames) => {
            for rename in renames {
                add(&rename.old_name);
                add(&rename.new_name);
            }
        }
        _ => {}
    }
}

/// The folded names of the `TEMP` relations `schema` holds or `sources`
/// create, and of the indexes `sources` create on them.
pub(crate) fn temporary_relations<'s>(
    schema: &ParserDB,
    sources: impl IntoIterator<Item = &'s Statement>,
) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = schema
        .tables()
        .filter(|table| table.temporary)
        .map(|table| key(table.table_name()))
        .chain(schema.views().filter(|view| view.is_temporary()).map(|view| key(view.view_name())))
        .collect();
    for statement in sources {
        match statement {
            Statement::CreateTable(create) if create.temporary || in_pg_temp(&create.name) => {
                names.insert(folded(&create.name));
            }
            Statement::CreateView(view) if view.temporary || in_pg_temp(&view.name) => {
                names.insert(folded(&view.name));
            }
            Statement::CreateIndex(index) if names.contains(&folded(&index.table_name)) => {
                names.extend(index.name.as_ref().map(folded));
            }
            _ => {}
        }
    }
    names
}

/// The triggers `schema` holds and those `sources` create, less those a later
/// statement of `sources` drops or takes with its relation, each on the name
/// its relation has once `sources` have run. The translation schema holds
/// none of the batch's own triggers.
fn final_triggers(schema: &ParserDB, sources: &[&Statement]) -> Vec<CreateTrigger> {
    let same = |left: &ObjectName, right: &ObjectName| folded(left) == folded(right);
    let mut triggers: Vec<CreateTrigger> = schema.triggers().cloned().collect();
    for statement in sources {
        match statement {
            Statement::CreateTrigger(create) => {
                triggers.retain(|kept| {
                    !same(&kept.name, &create.name) || !same(&kept.table_name, &create.table_name)
                });
                triggers.push(create.clone());
            }
            Statement::DropTrigger(drop) => {
                triggers.retain(|kept| {
                    !same(&kept.name, &drop.trigger_name)
                        || drop
                            .table_name
                            .as_ref()
                            .is_some_and(|table| !same(&kept.table_name, table))
                });
            }
            Statement::Drop {
                object_type: ObjectType::Table | ObjectType::View, names, ..
            } => {
                triggers.retain(|kept| !names.iter().any(|name| same(&kept.table_name, name)));
            }
            Statement::AlterTable(alter) => {
                for operation in &alter.operations {
                    if let AlterTableOperation::RenameTable {
                        table_name: RenameTableNameKind::As(to) | RenameTableNameKind::To(to),
                    } = operation
                    {
                        for kept in &mut triggers {
                            if same(&kept.table_name, &alter.name) {
                                kept.table_name = to.clone();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    triggers
}

/// The SQLite-folded last part of `name`.
fn folded(name: &ObjectName) -> String {
    key(&last_ident_value_or_display(name))
}

/// Whether `name` is qualified by PostgreSQL's `pg_temp` schema.
fn in_pg_temp(name: &ObjectName) -> bool {
    name.0.len() > 1
        && name.0[0].as_ident().is_some_and(|schema| schema.value.eq_ignore_ascii_case("pg_temp"))
}

/// Whether `statement` changes relations of `relations` alone, creating,
/// dropping or altering them or a trigger, index, policy or grant on them,
/// or reads and writes rows without changing any relation.
pub(crate) fn changes_only(statement: &Statement, relations: &BTreeSet<String>) -> bool {
    let mut changed = BTreeSet::new();
    add_changed_names(statement, &mut changed);
    let mut add = |name: &ObjectName| {
        changed.insert(key(&last_ident_value_or_display(name)));
    };
    match statement {
        Statement::CreateTrigger(trigger) => add(&trigger.table_name),
        Statement::DropTrigger(drop) => {
            let Some(table) = &drop.table_name else { return false };
            add(table);
        }
        Statement::CreateIndex(index) => add(&index.table_name),
        Statement::CreatePolicy(policy) => add(&policy.table_name),
        Statement::AlterPolicy(policy) => add(&policy.table_name),
        Statement::DropPolicy(policy) => add(&policy.table_name),
        Statement::Grant(Grant {
            objects: Some(GrantObjects::Tables(names) | GrantObjects::Views(names)),
            ..
        })
        | Statement::Revoke(Revoke {
            objects: Some(GrantObjects::Tables(names) | GrantObjects::Views(names)),
            ..
        }) => names.iter().for_each(add),
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Query(_)
        | Statement::Merge(_) => {}
        _ if changed.is_empty() => return false,
        _ => {}
    }
    changed.iter().all(|name| relations.contains(name))
}

/// Adds the relations `statement` reads, writes, or creates or drops a
/// trigger on to `names`.
fn add_reached_names(statement: &Statement, names: &mut Vec<String>) {
    let trigger_table = match statement {
        Statement::CreateTrigger(trigger) => Some(&trigger.table_name),
        Statement::DropTrigger(drop) => drop.table_name.as_ref(),
        _ => None,
    };
    names.extend(
        relation_occurrences(statement)
            .iter()
            .chain(trigger_table)
            .chain(primary_write_target(statement))
            .map(|name| key(&last_ident_value_or_display(name))),
    );
}

/// The `CREATE VIEW` `earlier` holds for the persistent view named `name`,
/// or the `CREATE TABLE` declaring the persistent table a view stands for.
///
/// # Errors
///
/// Returns the lookup errors deciding whether a view stands for the table.
fn earlier_creation(
    earlier: &ParserDB,
    name: &str,
    options: &TranslationContext<'_>,
) -> Result<Option<Statement>, Error> {
    if let Some(table) = earlier
        .tables()
        .find(|table| !table.temporary && table.table_name().eq_ignore_ascii_case(name))
    {
        if !has_backing_table(table, earlier, options)? && !is_overlaid(table, options) {
            return Ok(None);
        }
        return Ok(Some(Statement::CreateTable(as_declared(table, earlier)?)));
    }
    Ok(earlier
        .views()
        .find(|view| !view.is_temporary() && view.view_name().eq_ignore_ascii_case(name))
        .map(creation))
}

/// The fresh-file selections that replay a source unit.
///
/// A fresh-file initialization replays a unit only when it creates or writes
/// no storage of the file that stays in place, so a definition or a seed
/// write aimed at the other file is not run a second time.
fn unit_files(
    source: &Statement,
    emitted: &mut [Statement],
    attached_schema: &str,
    homes: &Homes,
    logical_storage: &Homes,
    trigger_homes: &mut Homes,
) -> Result<Files, Error> {
    if is_transaction_control(source) {
        return Ok(Files::MAIN | Files::ATTACHED);
    }
    let mut touches_main = false;
    let mut touches_attached = false;
    for statement in emitted.iter_mut() {
        match place_statement(statement, attached_schema, homes, logical_storage, trigger_homes)? {
            Placement::Main => touches_main = true,
            Placement::Attached => touches_attached = true,
            Placement::Temp => {}
        }
    }
    let mut files = Files::default();
    if !touches_attached {
        files = files | Files::MAIN;
    }
    if !touches_main {
        files = files | Files::ATTACHED;
    }
    Ok(files)
}

/// Whether `source` is a transaction control statement.
fn is_transaction_control(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::ReleaseSavepoint { .. }
    )
}

/// The SQLite names of each listed table's storage and its generated virtual
/// tables.
fn attached_storage(
    units: &[(&Statement, &[Statement])],
    attached: &AttachedTables,
    schema: &ParserDB,
    options: &TranslationContext<'_>,
) -> Result<BTreeSet<String>, Error> {
    let name = attached.schema();
    if name.is_empty() || name.eq_ignore_ascii_case("main") || name.eq_ignore_ascii_case("temp") {
        return Err(unusable(format!(
            "`{name}` cannot name an attached database, since SQLite reserves `main` and `temp` \
             and an attached database needs a name"
        )));
    }

    let mut storage = BTreeSet::new();
    for listed in attached.tables() {
        let table = schema
            .tables()
            .find(|table| table.table_name().eq_ignore_ascii_case(listed))
            .ok_or_else(|| {
            unusable(format!(
                "`{listed}` is listed for the attached schema `{name}`, but the input \
                     declares no table by that name"
            ))
        })?;
        if table.temporary {
            return Err(unusable(format!(
                "`{listed}` is temporary and cannot store its rows in attached schema `{name}`"
            )));
        }
        storage.insert(key(&resolve_trigger_table_name(
            table.table_name(),
            table,
            schema,
            options,
        )?));
    }

    for &(input, emitted) in units {
        reject_rename(input, attached)?;
        let Some(subject) = subject_table(input) else {
            continue;
        };
        if !attached.contains(&subject) {
            continue;
        }
        for statement in emitted {
            match statement {
                // The overlay holds one connection's rows, so it stays in
                // `main`, and a `TEMP` table stays in the connection.
                Statement::CreateTable(create) => {
                    let created = last_ident_value_or_display(&create.name);
                    if !create.temporary && !is_overlay_table(&created) {
                        storage.insert(key(&created));
                    }
                }
                Statement::CreateVirtualTable { name, .. } => {
                    storage.insert(key(&last_ident_value_or_display(name)));
                }
                Statement::CreateIndex(_)
                | Statement::CreateView(_)
                | Statement::CreateTrigger(_)
                | Statement::AlterTable(_)
                | Statement::Drop { .. }
                | Statement::DropTrigger(_)
                | Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_) => {}
                other => {
                    return Err(unusable(format!(
                        "`{input}` on the listed table `{subject}` translates to `{other}`, which \
                         names the table in a way the attached schema `{name}` cannot qualify"
                    )));
                }
            }
        }
    }
    Ok(storage)
}

/// The source table whose storage an input statement creates or extends.
fn subject_table(input: &Statement) -> Option<String> {
    match input {
        Statement::CreateTable(create) => Some(last_ident_value_or_display(&create.name)),
        Statement::CreateIndex(index) => Some(last_ident_value_or_display(&index.table_name)),
        Statement::AlterTable(alter) => Some(last_ident_value_or_display(&alter.name)),
        _ => None,
    }
}

/// Refuses renaming a table to or from a listed name.
fn reject_rename(input: &Statement, attached: &AttachedTables) -> Result<(), Error> {
    let renames: Vec<(&ObjectName, &ObjectName)> = match input {
        Statement::AlterTable(alter) => {
            alter
                .operations
                .iter()
                .filter_map(|operation| {
                    match operation {
                        AlterTableOperation::RenameTable {
                            table_name: RenameTableNameKind::As(to) | RenameTableNameKind::To(to),
                        } => Some((&alter.name, to)),
                        _ => None,
                    }
                })
                .collect()
        }
        Statement::RenameTable(renames) => {
            renames.iter().map(|rename| (&rename.old_name, &rename.new_name)).collect()
        }
        _ => return Ok(()),
    };
    for (from, to) in renames {
        let (from, to) = (last_ident_value_or_display(from), last_ident_value_or_display(to));
        if attached.contains(&from) || attached.contains(&to) {
            return Err(unusable(format!(
                "`{from}` is renamed to `{to}`, and the list for the attached schema `{}` names \
                 the table by one of the two. Create the table under its final name",
                attached.schema()
            )));
        }
    }
    Ok(())
}

/// Where every created table, view and index lives, with views closed over
/// `temp`.
fn homes(
    units: &[(&Statement, &[Statement])],
    schema: &ParserDB,
    storage: &BTreeSet<String>,
) -> Homes {
    let mut homes = Homes::new();
    let mut views = Vec::new();
    for &(input, emitted) in units {
        let temporary = match input {
            Statement::CreateTable(create) => create.temporary,
            _ => {
                subject_table(input).is_some_and(|subject| {
                    schema.tables().any(|table| {
                        table.table_name().eq_ignore_ascii_case(&subject) && table.temporary
                    })
                })
            }
        };
        for statement in emitted {
            let table = match statement {
                Statement::CreateTable(create) => {
                    if create.temporary {
                        homes.insert(key_of(&create.name), Placement::Temp);
                        continue;
                    }
                    &create.name
                }
                Statement::CreateVirtualTable { name, .. } => name,
                Statement::CreateView(view) => {
                    let placement = if view.temporary { Placement::Temp } else { Placement::Main };
                    homes.insert(key_of(&view.name), placement);
                    views.push((key_of(&view.name), relation_names(&view.query)));
                    continue;
                }
                _ => continue,
            };
            let name = key_of(table);
            let placement = if temporary {
                Placement::Temp
            } else if storage.contains(&name.name) {
                Placement::Attached
            } else {
                Placement::Main
            };
            homes.insert(name, placement);
        }
    }
    for statement in units.iter().flat_map(|(_, emitted)| emitted.iter()) {
        if let Statement::CreateIndex(index) = statement
            && let Some(name) = &index.name
        {
            let placement = homes.get(&key_of(&index.table_name)).copied();
            homes.insert(key_of(name), placement.unwrap_or(Placement::Main));
        }
    }
    // A listed table no unit creates, an earlier batch's, is attached too.
    for name in storage {
        homes.entry(unqualified_key(name)).or_insert(Placement::Attached);
    }

    loop {
        let mut grew = false;
        for (name, reads) in &views {
            if homes.get(name) != Some(&Placement::Temp) && reads_placed(reads, &homes) {
                homes.insert(name.clone(), Placement::Temp);
                grew = true;
            }
        }
        if !grew {
            return homes;
        }
    }
}

/// The home of the object a statement creates, changes or writes.
fn statement_placement(
    statement: &Statement,
    homes: &Homes,
    logical_storage: &Homes,
    trigger_homes: &Homes,
) -> Placement {
    let home = |name: &ObjectName| home_of(homes, name);
    match statement {
        Statement::CreateTrigger(trigger) => {
            let reads = relation_names(trigger);
            let table = home(&trigger.table_name);
            if table == Placement::Main && !trigger.temporary && !reads_placed(&reads, homes) {
                Placement::Main
            } else {
                Placement::Temp
            }
        }
        Statement::CreateTable(create) => home(&create.name),
        Statement::CreateVirtualTable { name, .. } => home(name),
        Statement::CreateIndex(index) => {
            index.name.as_ref().map_or_else(|| home(&index.table_name), home)
        }
        Statement::AlterTable(alter) => home(&alter.name),
        Statement::CreateView(view) => home(&view.name),
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::View | ObjectType::Index,
            names,
            ..
        } => names.first().map_or(Placement::Main, home),
        Statement::DropTrigger(drop) => {
            trigger_homes.get(&key_of(&drop.trigger_name)).copied().unwrap_or(Placement::Main)
        }
        other => {
            primary_write_target(other).map_or(Placement::Main, |name| {
                logical_storage.get(&key_of(name)).copied().unwrap_or_else(|| home(name))
            })
        }
    }
}

/// Whether the object a statement creates, changes or writes lives in the
/// connection's `temp` storage, which is all a connection program replays.
pub(crate) fn is_connection_local(
    statement: &Statement,
    homes: &Homes,
    logical_storage: &Homes,
    trigger_homes: &Homes,
) -> bool {
    statement_placement(statement, homes, logical_storage, trigger_homes) == Placement::Temp
}

/// Places one statement, qualifying or marking `TEMP` the object it creates.
fn place_statement(
    statement: &mut Statement,
    schema: &str,
    homes: &Homes,
    logical_storage: &Homes,
    trigger_homes: &mut Homes,
) -> Result<Placement, Error> {
    let placement = statement_placement(statement, homes, logical_storage, trigger_homes);
    let home = |name: &ObjectName| home_of(homes, name);
    Ok(match statement {
        Statement::CreateTrigger(trigger) => {
            let name = key_of(&trigger.name);
            if placement == Placement::Temp {
                trigger.temporary = true;
                trigger.name.0.drain(..trigger.name.0.len().saturating_sub(1));
                match home(&trigger.table_name) {
                    Placement::Main => trigger.table_name = qualified(&trigger.table_name, "main"),
                    Placement::Attached => {
                        trigger.table_name = qualified(&trigger.table_name, schema);
                    }
                    Placement::Temp => {}
                }
            }
            unqualify_trigger_writes(trigger, placement)?;
            trigger_homes.entry(name).or_insert(placement);
            placement
        }
        Statement::CreateTable(create) => {
            reject_foreign_keys_across(create, schema, homes)?;
            qualify_if_attached(&mut create.name, placement, schema);
            create.temporary |= placement == Placement::Temp;
            placement
        }
        Statement::CreateVirtualTable { name, .. } => {
            match placement {
                Placement::Attached => *name = qualified(name, schema),
                Placement::Temp => *name = qualified(name, "temp"),
                Placement::Main => {}
            }
            placement
        }
        Statement::CreateIndex(index) => {
            if let Some(name) = &mut index.name {
                match placement {
                    Placement::Attached => *name = qualified(name, schema),
                    Placement::Temp => *name = qualified(name, "temp"),
                    Placement::Main => {}
                }
            }
            if index.table_name.0.len() > 1 {
                index.table_name.0.drain(..index.table_name.0.len() - 1);
            }
            placement
        }
        Statement::AlterTable(alter) => {
            for operation in &alter.operations {
                if let AlterTableOperation::AddColumn { column_def, .. } = operation {
                    for option in &column_def.options {
                        if let ColumnOption::ForeignKey(foreign) = &option.option
                            && (home(&foreign.foreign_table) == Placement::Attached)
                                != (placement == Placement::Attached)
                        {
                            return Err(unusable(format!(
                                "the foreign key from `{}` to `{}` crosses database boundaries",
                                alter.name, foreign.foreign_table
                            )));
                        }
                    }
                }
            }
            qualify_if_attached(&mut alter.name, placement, schema);
            placement
        }
        Statement::CreateView(view) => {
            if placement == Placement::Temp {
                view.temporary = true;
            }
            placement
        }
        Statement::DropTrigger(drop) => {
            if placement == Placement::Temp {
                drop.trigger_name = qualified(&drop.trigger_name, "temp");
            }
            placement
        }
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::View | ObjectType::Index,
            names,
            ..
        } => {
            for name in names.iter_mut() {
                qualify_if_attached(name, placement, schema);
            }
            placement
        }
        _ => placement,
    })
}

/// Removes trigger write qualifiers only when the trigger's database preserves
/// their target.
fn unqualify_trigger_writes(
    trigger: &mut CreateTrigger,
    placement: Placement,
) -> Result<(), Error> {
    let result = walk_statements_mut(&mut trigger.statements, |statement| {
        let target = match statement {
            Statement::Insert(insert) => {
                match &mut insert.table {
                    TableObject::TableName(name) => Some(name),
                    _ => None,
                }
            }
            Statement::Update(update) => {
                match &mut update.table.relation {
                    TableFactor::Table { name, .. } => Some(name),
                    _ => None,
                }
            }
            Statement::Delete(delete) => {
                let tables = match &mut delete.from {
                    FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => {
                        tables
                    }
                };
                tables.first_mut().and_then(|table| {
                    match &mut table.relation {
                        TableFactor::Table { name, .. } => Some(name),
                        _ => None,
                    }
                })
            }
            _ => None,
        };
        let Some(target) = target.filter(|target| target.0.len() > 1) else {
            return ControlFlow::Continue(());
        };
        let preserves_target = target.0[0].as_ident().is_some_and(|database| {
            (placement == Placement::Main && database.value.eq_ignore_ascii_case("main"))
                || (placement == Placement::Temp && database.value.eq_ignore_ascii_case("temp"))
        });
        if !preserves_target {
            let kind = if placement == Placement::Temp { "temporary" } else { "permanent" };
            return ControlFlow::Break(Error::forward_refusal(format!(
                "cannot write to qualified relation \"{target}\" from a {kind} trigger"
            )));
        }
        target.0.remove(0);
        ControlFlow::Continue(())
    });
    match result {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn primary_write_target(statement: &Statement) -> Option<&ObjectName> {
    fn factor(factor: &TableFactor) -> Option<&ObjectName> {
        match factor {
            TableFactor::Table { name, .. } => Some(name),
            _ => None,
        }
    }
    match statement {
        Statement::Insert(insert) => {
            match &insert.table {
                TableObject::TableName(name) => Some(name),
                _ => None,
            }
        }
        Statement::Update(update) => factor(&update.table.relation),
        Statement::Delete(delete) => {
            let tables = match &delete.from {
                FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => tables,
            };
            tables.first().and_then(|table| factor(&table.relation))
        }
        Statement::Query(query) => {
            match query.body.as_ref() {
                SetExpr::Insert(statement)
                | SetExpr::Update(statement)
                | SetExpr::Delete(statement)
                | SetExpr::Merge(statement) => primary_write_target(statement),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Refuses a foreign key across databases, which SQLite would leave unenforced.
fn reject_foreign_keys_across(
    create: &CreateTable,
    schema: &str,
    homes: &Homes,
) -> Result<(), Error> {
    let attached = |name: &ObjectName| homes.get(&key_of(name)) == Some(&Placement::Attached);
    let child_attached = attached(&create.name);
    let parents = create
        .columns
        .iter()
        .flat_map(|column| &column.options)
        .filter_map(|option| {
            match &option.option {
                ColumnOption::ForeignKey(key) => Some(&key.foreign_table),
                _ => None,
            }
        })
        .chain(create.constraints.iter().filter_map(|constraint| {
            match constraint {
                TableConstraint::ForeignKey(key) => Some(&key.foreign_table),
                _ => None,
            }
        }));
    for parent in parents {
        if attached(parent) != child_attached {
            let (inside, outside) =
                if child_attached { (&create.name, parent) } else { (parent, &create.name) };
            return Err(unusable(format!(
                "`{}` references `{parent}` with a foreign key, and `{inside}` lives in the \
                 attached schema `{schema}` while `{outside}` lives in `main`. SQLite looks a \
                 parent up in the child's own database, so the key would go unenforced. List \
                 both tables or neither",
                create.name
            )));
        }
    }
    Ok(())
}

fn qualify_if_attached(name: &mut ObjectName, placement: Placement, schema: &str) {
    if placement == Placement::Attached {
        *name = qualified(name, schema);
    }
}

/// `name` written in `schema`.
fn qualified(name: &ObjectName, schema: &str) -> ObjectName {
    let mut parts = vec![ObjectNamePart::Identifier(quoted_ident(schema))];
    parts.extend(name.0.last().cloned());
    ObjectName(parts)
}

/// Whether any of `reads` lives in the attached database or in `temp`.
fn reads_placed(reads: &[HomeKey], homes: &Homes) -> bool {
    reads.iter().any(|name| homes.get(name).is_some_and(|placement| *placement != Placement::Main))
}

fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn key_of(name: &ObjectName) -> HomeKey {
    HomeKey {
        main: (name.0.len() == 1 && is_marker_table(name))
            || (name.0.len() > 1
                && name.0[0]
                    .as_ident()
                    .is_some_and(|identifier| identifier.value.eq_ignore_ascii_case("main"))),
        name: key(&last_ident_value_or_display(name)),
    }
}

fn unqualified_key(name: &str) -> HomeKey {
    HomeKey { main: false, name: key(name) }
}

fn relation_names<Node: Walk>(node: &Node) -> Vec<HomeKey> {
    relation_occurrences(node).iter().map(key_of).collect()
}

fn unusable(reason: String) -> Error {
    Error::UnusableAttachedTables { reason }
}
