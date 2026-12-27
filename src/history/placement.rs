//! One stage over the emitted units that decides each object's home file.
//!
//! A permanent view or trigger binds unqualified names to its own database and
//! may not name another, so whatever reads attached storage, directly or
//! through such a view, is emitted `TEMP`.

use alloc::collections::{BTreeMap, BTreeSet};
use core::ops::ControlFlow;

use sql_traits::{
    traits::{TableLike, ViewLike},
    utils::walk::{Walk, walk_statements_mut},
};
use sqlparser::ast::{
    AlterTableOperation, ColumnOption, CreateTable, CreateTableOptions, CreateTrigger, CreateView,
    Expr, FromTable, Ident, ObjectName, ObjectNamePart, ObjectType, SetExpr, SqlOption, Statement,
    TableConstraint, TableFactor, TableObject, Value, ViewColumnDef,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{last_ident_value_or_display, quoted_ident, written_ident},
        privileges::has_backing_table,
        scoped_relations::relation_occurrences,
        translator_impls::{
            drop_column_rebuild::as_declared,
            overlay::{is_overlaid, is_overlay_table},
            reentry::is_marker_table,
            rls::resolve_trigger_table_name,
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
/// names, an index apart from the tables and views.
pub(crate) type Homes = BTreeMap<HomeKey, Placement>;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HomeKey {
    /// Whether the key names an index, which may share its name with a table
    /// of another schema.
    index: bool,
    /// Whether the name is qualified with `main`, or an index is permanent.
    main: bool,
    name: String,
}

/// Where the table or view named `name` lives, `Main` for an object the batch
/// does not create.
pub(crate) fn home(homes: &Homes, name: &str) -> Placement {
    homes.get(&unqualified_key(name)).copied().unwrap_or(Placement::Main)
}

/// Where the table or view `name` lives, `Main` for an object the batch does
/// not create.
pub(crate) fn home_of(homes: &Homes, name: &ObjectName) -> Placement {
    if name.0.len() > 1
        && name.0[0].as_ident().is_some_and(|schema| schema.value.eq_ignore_ascii_case("temp"))
    {
        Placement::Temp
    } else {
        homes.get(&key_of(name)).copied().unwrap_or(Placement::Main)
    }
}

/// Where the index `name` lives, an unqualified name reaching a temporary
/// index first and `Main` standing for an index the batch does not create.
pub(crate) fn index_home(homes: &Homes, name: &ObjectName) -> Placement {
    let qualifier = (name.0.len() > 1).then(|| name.0[0].as_ident()).flatten();
    let key = |main| HomeKey { index: true, main, name: key(&last_ident_value_or_display(name)) };
    let temporary = match qualifier {
        Some(schema) => {
            ["temp", "pg_temp"].iter().any(|name| schema.value.eq_ignore_ascii_case(name))
        }
        None => homes.contains_key(&key(false)),
    };
    if temporary {
        Placement::Temp
    } else {
        homes.get(&key(true)).copied().unwrap_or(Placement::Main)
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
    /// Where the table or view named `name` lives.
    pub(crate) fn home(&self, name: &str) -> Placement {
        home(&self.homes, name)
    }

    /// Where the permanent table or view named `name` lives, whether or not a
    /// temporary relation shadows it.
    pub(crate) fn permanent_home(&self, name: &str) -> Placement {
        let shadowed = HomeKey { index: false, main: true, name: key(name) };
        self.homes.get(&shadowed).copied().unwrap_or_else(|| self.home(name))
    }

    /// The SQLite database the permanent table or view named `name` lives in,
    /// `main`, the name the attached database is attached under, or `temp` for
    /// a view placed there.
    pub(crate) fn permanent_database(&self, name: &str) -> &str {
        match self.permanent_home(name) {
            Placement::Main => "main",
            Placement::Attached => &self.attached_schema,
            Placement::Temp => "temp",
        }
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
/// reaches where an earlier translation put it.
pub(crate) fn place<DB: sql_traits::traits::DatabaseLike>(
    sources: &[Statement],
    emitted: &mut [Vec<Statement>],
    schema: &DB,
    earlier: Option<&DB>,
    options: &Pg2SqliteOptions,
) -> Result<Placed, Error> {
    let attached = options.get_attached_tables();
    let rebuilt = match (attached, earlier) {
        (Some(_), Some(earlier)) => rebuilt_earlier(earlier, (sources, &*emitted), options)?,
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
fn layout<DB: sql_traits::traits::DatabaseLike>(
    units: &[(&Statement, &[Statement])],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(Homes, Homes), Error> {
    let storage = match options.get_attached_tables() {
        Some(attached) => attached_storage(units, attached, schema, options)?,
        None => BTreeSet::new(),
    };
    let mut homes = homes(units, schema, &storage);
    let mut logical_storage = Homes::new();
    let shadowing: BTreeSet<String> = schema
        .tables()
        .filter(|table| table.is_temporary())
        .map(|table| key(table.table_name()))
        .collect();
    for table in schema.tables() {
        let physical = resolve_trigger_table_name(table.table_name(), table, schema, options)?;
        let mut physical_key =
            HomeKey { index: false, main: !table.is_temporary(), name: key(&physical) };
        if !homes.contains_key(&physical_key) && !shadowing.contains(&physical_key.name) {
            physical_key.main = false;
        }
        // Nothing the batch emits relocates a table it does not create.
        let placement = homes.get(&physical_key).copied().unwrap_or_else(|| {
            if table.is_temporary() {
                Placement::Temp
            } else if storage.contains(&physical_key.name) {
                Placement::Attached
            } else {
                Placement::Main
            }
        });
        let logical_key =
            HomeKey { index: false, main: physical_key.main, name: key(table.table_name()) };
        homes.insert(physical_key, placement);
        logical_storage.insert(logical_key, placement);
    }
    Ok((homes, logical_storage))
}

/// The translations of the views and the tables a view stands for that
/// `earlier` holds and a statement of `sources` or `emitted` names, and of
/// those the views they emit read in turn. A name the batch
/// creates or alters is left to the batch.
///
/// A view an earlier translation emitted reads what its translation against
/// `earlier` reads, which tells whether it lives in `temp`.
fn rebuilt_earlier<DB: sql_traits::traits::DatabaseLike>(
    earlier: &DB,
    (sources, emitted): (&[Statement], &[Vec<Statement>]),
    options: &Pg2SqliteOptions,
) -> Result<Vec<(Statement, Vec<Statement>)>, Error> {
    let mut done = BTreeSet::new();
    let mut pending = Vec::new();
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

/// Adds the tables, views and indexes `statement` creates, drops or alters
/// to `names`.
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
        _ => {}
    }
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
fn earlier_creation<DB: sql_traits::traits::DatabaseLike>(
    earlier: &DB,
    name: &str,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Statement>, Error> {
    if let Some(table) = earlier
        .tables()
        .find(|table| !table.is_temporary() && table.table_name().eq_ignore_ascii_case(name))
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

/// The `CREATE VIEW` declaring `view` as its schema holds it.
fn creation<T: ViewLike>(view: &T) -> Statement {
    let spelled = written_ident;
    let mut name = Vec::with_capacity(2);
    if let Some(qualifier) = view.view_schema() {
        name.push(spelled(qualifier, view.view_schema_is_quoted()));
    }
    name.push(spelled(view.view_name(), view.view_name_is_quoted()));
    let options = if view.is_security_invoker() {
        CreateTableOptions::With(vec![SqlOption::KeyValue {
            key: ObjectName::from(vec![Ident::new("security_invoker")]),
            value: Expr::Value(Value::Boolean(true).with_empty_span()),
        }])
    } else {
        CreateTableOptions::None
    };
    Statement::CreateView(CreateView {
        or_alter: false,
        or_replace: false,
        materialized: false,
        secure: false,
        name: ObjectName::from(name),
        name_before_not_exists: false,
        columns: view
            .declared_column_names()
            .iter()
            .map(|(column, quoted)| {
                ViewColumnDef { name: spelled(column, *quoted), data_type: None, options: None }
            })
            .collect(),
        query: Box::new(view.definition().clone()),
        options,
        cluster_by: Vec::new(),
        comment: None,
        with_no_schema_binding: false,
        if_not_exists: false,
        temporary: view.is_temporary(),
        to: None,
        params: None,
        copy_grants: false,
        check_option: None,
    })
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
pub(crate) fn is_transaction_control(statement: &Statement) -> bool {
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
fn attached_storage<DB: sql_traits::traits::DatabaseLike>(
    units: &[(&Statement, &[Statement])],
    attached: &AttachedTables,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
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
        if table.is_temporary() {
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

/// Where every created table, view and index lives, with views closed over
/// `temp`.
fn homes<DB: sql_traits::traits::DatabaseLike>(
    units: &[(&Statement, &[Statement])],
    schema: &DB,
    storage: &BTreeSet<String>,
) -> Homes {
    let mut homes = Homes::new();
    let mut views = Vec::new();
    for &(input, emitted) in units {
        let temporary = match input {
            Statement::CreateTable(create) => create.temporary,
            // The emitted names tell which of two tables of one name it is on.
            Statement::CreateIndex(_) => false,
            _ => {
                subject_table(input).is_some_and(|subject| {
                    schema.tables().any(|table| {
                        table.table_name().eq_ignore_ascii_case(&subject) && table.is_temporary()
                    })
                })
            }
        };
        for statement in emitted {
            let table = match statement {
                // The bare name of an object named in `temp` stays with a
                // permanent one the batch creates.
                Statement::CreateTable(CreateTable { name, .. })
                | Statement::CreateVirtualTable { name, .. }
                    if home_of(&Homes::new(), name) == Placement::Temp =>
                {
                    homes.entry(key_of(name)).or_insert(Placement::Temp);
                    continue;
                }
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
            let placement = home_of(&homes, &index.table_name);
            let name = key(&last_ident_value_or_display(name));
            let main = placement != Placement::Temp;
            homes.insert(HomeKey { index: true, main, name }, placement);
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
            // Placing an index moves its table's qualifier onto its name.
            match &index.name {
                Some(name) if name.0.len() > 1 => index_home(homes, name),
                _ => home(&index.table_name),
            }
        }
        Statement::AlterTable(alter) => home(&alter.name),
        Statement::CreateView(view) => home(&view.name),
        Statement::Drop { object_type: ObjectType::Index, names, .. } => {
            names.first().map_or(Placement::Main, |name| index_home(homes, name))
        }
        Statement::Drop { object_type: ObjectType::Table | ObjectType::View, names, .. } => {
            names.first().map_or(Placement::Main, home)
        }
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
        index: false,
        main: (name.0.len() == 1 && is_marker_table(name))
            || (name.0.len() > 1
                && name.0[0]
                    .as_ident()
                    .is_some_and(|identifier| identifier.value.eq_ignore_ascii_case("main"))),
        name: key(&last_ident_value_or_display(name)),
    }
}

fn unqualified_key(name: &str) -> HomeKey {
    HomeKey { index: false, main: false, name: key(name) }
}

fn relation_names<Node: Walk>(node: &Node) -> Vec<HomeKey> {
    relation_occurrences(node).iter().map(key_of).collect()
}

fn unusable(reason: String) -> Error {
    Error::UnusableAttachedTables { reason }
}
