//! A view an acting role reaches a table off its replica through, held on
//! the replica as a table of the view's own columns. Where another acting
//! role receives what the view reads, a SQLite view under the view's name
//! shows each role its own rows, the table's or the ones it computes.
//!
//! The server fills the table with the rows the view shows the role and
//! applies a write landing in it through PostgreSQL's view, which runs the
//! write with the owner's rights and checks the view's check option. The
//! table's key is the primary key of every table the view joins, as the view
//! passes it through, or the outputs an aggregate view groups by. `BEFORE`
//! triggers refuse the client's writes PostgreSQL refuses through the view.

use sql_traits::{
    structs::{
        ColumnPrivilege, ExpressionContext, IdentifierCase, OperandType, TablePrivileges,
        TargetName,
    },
    traits::{ColumnLike, DataTypeLike, DatabaseLike, RoleLike, TableLike, ViewLike},
};
use sqlparser::ast::{
    ColumnDef, ColumnOption, ColumnOptionDef, DataType, Expr, GroupByExpr, Ident, IndexColumn,
    ObjectName, OrderByExpr, OrderByOptions, PrimaryKeyConstraint, Query, Select, SelectItem,
    SetExpr, SqliteTableOption, Statement, TableConstraint, TableFactor, TableWithJoins, Value,
};
use sqlparser_expr_eval::syntax::unnest;

use super::{
    plpgsql::may_raise,
    query::is_aggregate_expression,
    view_outputs::pin_outputs,
    view_triggers::{table_guards, undrawn_outputs},
    view_writes::{output_names, resolve_view},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder::blank_create_table,
        expression_type::parse_type_name,
        object_name::{
            append_suffix, last_ident_value_or_display,
            normalize_declared_relation_name_for_sqlite, resolve_translation_table,
            sqlite_unqualified_object_name, written_ident,
        },
        privileges::RoleTable,
        query_builder::{from_relation, make_simple_select, plain_table_factor},
        role_arms,
        role_set::RoleSet,
        scoped_relations::relation_occurrences,
        session_variable,
        shared_helpers::column_storage,
        type_kind::{IntegerWidth, TypeKind},
    },
    manifest::{
        ColumnManifestEntry, Placement, RolePermissions, TableManifestEntry, ViewManifestEntry,
        WrapperKind,
    },
    options::{Pg2SqliteOptions, TranslationContext},
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

type Role<DB> = <DB as DatabaseLike>::Role;

/// What the replica gives one acting role for a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewForm {
    /// The rows the view computes, from relations the role reads, or with its
    /// reader's rights.
    View,
    /// The rows the server delivers it.
    Table,
    /// Nothing, the role holding no privilege on a view that reads a table
    /// it does not receive with its owner's rights, or no privilege at all on
    /// a view whose owner the policies of a table it reads bind, since
    /// PostgreSQL refuses the role before the owner's policies run.
    Off,
}

/// Whether a role holding `privileges` on a view may read or write it.
pub(super) fn reaches(privileges: &TablePrivileges<usize>) -> bool {
    privileges.select.on_any_column()
        || privileges.insert.on_any_column()
        || privileges.update.on_any_column()
        || privileges.delete
}

impl ViewForm {
    /// The form `role` gets `view` in.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        view: &DB::View,
        role: &Role<DB>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        let owner = view.owner(schema)?.and_then(|name| schema.role(name));
        if view.is_security_invoker() || owner.is_some_and(|owner| owner.name() == role.name()) {
            return Ok(Self::View);
        }
        let privileges = view.privileges(role, schema)?;
        if reads_past(view, role, schema, options, false)? {
            return Ok(if privileges.select.on_any_column() { Self::Table } else { Self::Off });
        }
        if let Some(owner) = owner
            && !reaches(&privileges)
            && policies_bind(view, owner, schema, options)?
        {
            return Ok(Self::Off);
        }
        Ok(Self::View)
    }
}

/// What the replica holds a view as for the acting roles it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViewShape {
    /// A SQLite view.
    View,
    /// A table of the rows the server delivers the roles it holds.
    Table(RoleSet),
    /// Both, under a SQLite view choosing between them.
    Split(SplitRoles),
    /// Nothing, the view showing no role a row.
    Off,
}

/// The roles a view holds rows for in each form, a role in one set at most.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SplitRoles {
    /// The roles the view computes its rows for, those holding no privilege
    /// on it included, since a body running as another role may read it for
    /// them.
    pub(crate) viewed: RoleSet,
    /// The roles the server delivers the view's rows.
    pub(crate) delivered: RoleSet,
}

impl SplitRoles {
    /// `options` for translating the body the view computes its rows from,
    /// as [`role_arms::in_force_among`] has it.
    pub(crate) fn computing<'o, DB: sql_traits::traits::DatabaseLike>(
        &self,
        options: &'o TranslationContext<'_, DB>,
    ) -> TranslationContext<'o, DB> {
        role_arms::in_force_among(&self.viewed, options)
    }

    /// The rows the view named `view` shows each role, `computed` for the
    /// roles it computes them for and those of the table holding the
    /// delivered ones for the others.
    ///
    /// # Errors
    ///
    /// Returns the lookup errors resolving the view runs into.
    pub(crate) fn rows<DB: sql_traits::traits::DatabaseLike>(
        &self,
        view: &DB::View,
        computed: Query,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Query, Error> {
        let columns = listed_names(view, schema)?
            .into_iter()
            .map(|name| SelectItem::UnnamedExpr(Expr::Identifier(Ident::with_quote('"', name))))
            .collect();
        let table = plain_table_factor(delivered_name(view, schema, options)?);
        // A view underneath may fail on a row where its text does not show.
        let mut alone = may_raise(&computed, options);
        for name in relation_occurrences(view.definition()) {
            alone |= resolve_view(&name, schema)?.is_some();
        }
        Ok(role_arms::split(
            (&self.delivered, make_simple_select(columns, from_relation(table), None)),
            (&self.viewed, computed),
            alone,
            options,
        ))
    }
}

impl ViewShape {
    /// The shape the replica holds `view` in.
    ///
    /// # Errors
    ///
    /// Fails as resolving the row-level security of a table the view reads
    /// does, returns the lookup errors resolving the view runs into, and
    /// refuses a statement translated on its own under a runtime role
    /// function.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        view: &DB::View,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        let roles = session_variable::served_roles(schema, options)?;
        let mut forms = Vec::with_capacity(roles.len());
        for role in &roles {
            forms.push(ViewForm::of(view, *role, schema, options)?);
        }
        let holding = |form| RoleSet::of(forms.iter().map(|held| *held == form));
        let (viewed, delivered) = (holding(ViewForm::View), holding(ViewForm::Table));
        Ok(match (viewed.is_none(), delivered.is_none()) {
            _ if roles.is_empty() => Self::View,
            (false, true) => Self::View,
            (true, false) => Self::Table(delivered),
            (false, false) => Self::Split(SplitRoles { viewed, delivered }),
            (true, true) => Self::Off,
        })
    }
}

/// The roles the SQLite view standing for `view` is translated for, `None`
/// where it is for every role served. One getting nothing of the view, which
/// reads a table it does not receive, is left out. One the server delivers the
/// rows counts, since it reads the same SQLite view as the roles computing
/// them, and so does one receiving every table, whose writes in a body running
/// as another role reach the rows the view shows. A temporary view is read by
/// its name in such a body, so every role counts.
///
/// # Errors
///
/// Fails as [`ViewShape::of`] does.
pub(crate) fn translated_for<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<RoleSet>, Error> {
    if view.is_temporary() {
        return Ok(None);
    }
    let roles = session_variable::served_roles(schema, options)?;
    let mut shown = RoleSet::empty(roles.len());
    for (position, role) in roles.into_iter().enumerate() {
        if ViewForm::of(view, role, schema, options)? != ViewForm::Off
            || !reads_past(view, role, schema, options, false)?
        {
            shown.insert(position);
        }
    }
    Ok(Some(shown).filter(|roles| !roles.is_none() && !roles.is_every()))
}

/// Whether the policies of a table `view` reads bind `owner`.
fn policies_bind<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    owner: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    for name in relation_occurrences(view.definition()) {
        if let Some(table) = resolve_translation_table(schema, &name)?
            && table.has_row_level_security(schema)?
            && super::rls::binds_owner(table, owner, schema, options)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a write through `view` lands past the relations the replica holds
/// as PostgreSQL holds them, for the roles it computes the view's rows for:
/// `view` reads a table left off the replica, or a view the replica holds as
/// a table or leaves off, in its definition or in a view it reads.
///
/// # Errors
///
/// Fails as [`ViewShape::of`] does.
pub(crate) fn writes_past_replica<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let roles = session_variable::served_roles(schema, options)?;
    // A view underneath takes the same shape for every role this one
    // computes its rows for.
    for role in &roles {
        if ViewForm::of(view, *role, schema, options)? == ViewForm::View {
            return writes_past_replica_as(view, *role, schema, options);
        }
    }
    match roles.first() {
        Some(role) => writes_past_replica_as(view, *role, schema, options),
        None => Ok(false),
    }
}

/// [`writes_past_replica`] for a write `role` makes.
///
/// # Errors
///
/// Fails as [`ViewShape::of`] does.
pub(crate) fn writes_past_replica_as<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    reads_past(view, role, schema, options, true)
}

/// Whether `view` reads a table `role` does not receive, a view it gets
/// nothing of, or, when `tables_past` holds, a view the replica holds as a
/// table alone, in its definition or in a view it reads.
fn reads_past<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    role: &Role<DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    tables_past: bool,
) -> Result<bool, Error> {
    for name in relation_occurrences(view.definition()) {
        if let Some(table) = resolve_translation_table(schema, &name)?
            && !RoleTable::kept(table, role, schema, options)?.reads_any()
        {
            return Ok(true);
        }
        if let Some(inner) = resolve_view(&name, schema)? {
            let past = match ViewForm::of(inner, role, schema, options)? {
                ViewForm::View => reads_past(inner, role, schema, options, tables_past)?,
                ViewForm::Table => {
                    tables_past
                        && matches!(ViewShape::of(inner, schema, options)?, ViewShape::Table(_))
                }
                ViewForm::Off => true,
            };
            if past {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// What each acting role `options` translate for holds on `view`.
fn permissions<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Vec<RolePermissions>, Error> {
    let names = output_names(view, schema)?;
    session_variable::served_roles(schema, options)?
        .into_iter()
        .map(|role| {
            let held = view.privileges(role, schema)?;
            let columns = |privilege: &ColumnPrivilege<usize>| {
                names
                    .iter()
                    .enumerate()
                    .filter(|(position, _)| privilege.on_column(*position))
                    .filter_map(|(_, name)| name.clone())
                    .collect()
            };
            Ok(RolePermissions {
                role: role.name().to_owned(),
                select: columns(&held.select),
                insert: columns(&held.insert),
                update: columns(&held.update),
                delete: held.delete,
                truncate: held.truncate,
            })
        })
        .collect()
}

/// The manifest entry of each view of `schema` the replica holds as a table
/// for the acting roles `options` name, and of each it holds as a view, `home`
/// answering where an object lives. A view held as both has both, each with
/// the roles it holds rows for, those the view shows none beside the view.
///
/// # Errors
///
/// Fails as [`ViewShape::of`] and [`ViewTable::of`] do, and refuses a column
/// whose storage the translation cannot settle.
pub(crate) fn manifest_entries<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &Pg2SqliteOptions,
    home: impl Fn(&str) -> Placement,
) -> Result<(Vec<TableManifestEntry>, Vec<ViewManifestEntry>), Error> {
    let context = TranslationContext::new(options);
    let mut entries = Vec::new();
    let mut views = Vec::new();
    for view in schema.views() {
        let logical = view.stored_view_name().into_owned();
        let shape = ViewShape::of(view, schema, &context)?;
        if shape == ViewShape::Off {
            continue;
        }
        let mut held = permissions(view, schema, options)?;
        let viewed = match &shape {
            ViewShape::Split(roles) => {
                let mut position = 0;
                let (table, rest) = held.into_iter().partition(|_| {
                    position += 1;
                    roles.delivered.holds(position - 1)
                });
                held = table;
                Some(rest)
            }
            ViewShape::View => Some(core::mem::take(&mut held)),
            ViewShape::Table(_) | ViewShape::Off => None,
        };
        if let Some(permissions) = viewed {
            views.push(ViewManifestEntry {
                placement: home(&logical),
                name: logical.clone(),
                permissions,
            });
        }
        let name = match shape {
            ViewShape::View | ViewShape::Off => continue,
            ViewShape::Table(_) => sqlite_name(view, schema)?,
            ViewShape::Split(_) => delivered_name(view, schema, options)?,
        };
        let physical = last_ident_value_or_display(&name);
        let columns = ViewTable::of(view, schema)?
            .columns
            .iter()
            .map(|column| {
                Ok(ColumnManifestEntry {
                    name: column.name.value.clone(),
                    storage: column_storage(
                        crate::impls::type_kind::declared_column_type(&column.data_type, schema)
                            .as_ref(),
                        schema,
                        options,
                    )?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        entries.push(TableManifestEntry {
            logical_placement: home(&logical),
            physical_placement: home(&physical),
            logical,
            physical,
            overlay: None,
            shared_write: None,
            wrapper: WrapperKind::ViewTable,
            columns,
            markers: Vec::new(),
            permissions: held,
        });
    }
    Ok((entries, views))
}

/// The SQLite name of the table holding `view`.
///
/// # Errors
///
/// Refuses a schema qualifier the schema does not declare.
pub(crate) fn sqlite_name<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
) -> Result<ObjectName, Error> {
    let mut parts = Vec::with_capacity(2);
    if let Some(qualifier) = view.view_schema() {
        parts.push(written_ident(qualifier, view.view_schema_is_quoted()));
    }
    parts.push(written_ident(view.view_name(), view.view_name_is_quoted()));
    let name = ObjectName::from(parts);
    if view.is_temporary() {
        Ok(sqlite_unqualified_object_name(&name))
    } else {
        normalize_declared_relation_name_for_sqlite(schema, &name, false)
    }
}

/// The SQLite name of the table holding the rows the server delivers of a
/// view split between the roles it computes them for and the others.
///
/// # Errors
///
/// Fails as [`sqlite_name`] does.
pub(crate) fn delivered_name<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<ObjectName, Error> {
    Ok(append_suffix(&sqlite_name(view, schema)?, options.get_rls_table_suffix()))
}

/// The columns of the table holding a view, with its key.
pub(crate) struct ViewTable {
    /// One per output column, typed as PostgreSQL types the output.
    pub(crate) columns: Vec<ColumnDef>,
    /// The positions of the key's columns among
    /// [`columns`](Self::columns).
    pub(crate) key: Vec<usize>,
}

impl ViewTable {
    /// The table holding `view`.
    ///
    /// # Errors
    ///
    /// Refuses a view whose rows the table cannot key, an output of a type
    /// the translation cannot settle, and a view whose outputs cannot be
    /// listed, and returns the lookup errors resolving the view runs into.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        view: &DB::View,
        schema: &DB,
    ) -> Result<Self, Error> {
        let names = listed_names(view, schema)?;
        let pinned =
            crate::impls::scope_context::stored_spelling(pin_outputs(view.definition(), schema)?);
        let select = plain_select(view, &pinned)?;
        let context = ExpressionContext::new(&pinned, schema, IdentifierCase::AsWritten)?;
        let outputs = output_expressions(view, select)?;
        let key = key(view, select, &outputs, &names, &context, schema)?;
        let mut columns = Vec::with_capacity(outputs.len());
        for (expression, name) in outputs.iter().zip(&names) {
            columns.push(column(view, name, expression, &context, schema)?);
        }
        Ok(Self { columns, key })
    }

    /// The statements creating the table holding `view` under `sqlite_name`,
    /// for the roles `delivered` holds, with the guards refusing the client's
    /// writes PostgreSQL refuses through the view. Where `split`, a SQLite
    /// view stands in front, whose triggers hold the caller to its grants. A
    /// key the acting role may not draw is no rowid alias, in a table
    /// `WITHOUT ROWID`, so its guard sees a key the insert leaves out as
    /// `NULL`.
    ///
    /// # Errors
    ///
    /// Returns a refused translation of the table or of its guards.
    pub(crate) fn statements<DB: sql_traits::traits::DatabaseLike>(
        &self,
        view: &DB::View,
        sqlite_name: &ObjectName,
        (delivered, split): (&RoleSet, bool),
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Vec<Statement>, Error> {
        let mut undrawn_key: Vec<usize> = Vec::new();
        for (position, sequence, refused) in undrawn_outputs(view, schema, options)? {
            let Some(position) = position.filter(|position| self.key.contains(position)) else {
                continue;
            };
            let drawing = delivered.without(&refused);
            if drawing == *delivered {
                continue;
            }
            // SQLite draws the key of every connection or of none.
            if !drawing.is_none() {
                return Err(Error::forward_refusal(format!(
                    "view {} is a table on the replica, whose key draws from sequence {sequence}, \
                     which only some of the acting roles may advance. Grant USAGE on it to every \
                     acting role the table holds rows for or to none.",
                    view.stored_view_name()
                )));
            }
            undrawn_key.push(position);
        }
        let mut create = blank_create_table(sqlite_name.clone());
        create.columns.clone_from(&self.columns);
        for position in &undrawn_key {
            let column = &mut create.columns[*position];
            column.data_type = integer_of(&column.data_type);
        }
        create.constraints.push(TableConstraint::PrimaryKey(PrimaryKeyConstraint {
            name: None,
            index_name: None,
            index_type: None,
            columns: self
                .key
                .iter()
                .map(|position| {
                    IndexColumn {
                        column: OrderByExpr {
                            expr: Expr::Identifier(self.columns[*position].name.clone()),
                            options: OrderByOptions::default(),
                            with_fill: None,
                        },
                        operator_class: None,
                    }
                })
                .collect(),
            include: Vec::new(),
            index_options: Vec::new(),
            characteristics: None,
            on_conflict: None,
        }));
        let names: Vec<String> =
            self.columns.iter().map(|column| column.name.value.clone()).collect();
        let mut table = create.translate_with_warnings(schema, options, emit)?;
        if !undrawn_key.is_empty() {
            table.sqlite_table_options.options.push(SqliteTableOption::WithoutRowid);
        }
        let mut statements = vec![Statement::CreateTable(table)];
        statements.extend(table_guards(view, sqlite_name, &names, split, schema, options)?);
        Ok(statements)
    }
}

/// The name of each output column of `view`.
///
/// # Errors
///
/// Refuses a view with a wildcard whose columns cannot be listed.
fn listed_names<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
) -> Result<Vec<String>, Error> {
    output_names(view, schema)?.into_iter().collect::<Option<Vec<String>>>().ok_or_else(|| {
        Error::forward_refusal(format!(
            "view {} selects a wildcard whose columns cannot be listed, so the replica cannot \
             hold the view as a table of its columns. List the columns the view selects.",
            view.stored_view_name()
        ))
    })
}

/// The select `pinned`, the definition of `view`, consists of.
///
/// # Errors
///
/// Refuses a definition combining queries, listing rows or holding common
/// table expressions, whose rows the table cannot key.
fn plain_select<'q, T: ViewLike>(view: &T, pinned: &'q Query) -> Result<&'q Select, Error> {
    match pinned.body.as_ref() {
        SetExpr::Select(select) if pinned.with.is_none() => Ok(select),
        _ => Err(unkeyed(view, "is not a single SELECT without a WITH clause")),
    }
}

/// The expression each output of `select`, the leading select of `view`,
/// selects.
///
/// # Errors
///
/// Refuses a wildcard the pinned select list keeps, whose columns cannot be
/// listed.
fn output_expressions<'q, T: ViewLike>(
    view: &T,
    select: &'q Select,
) -> Result<Vec<&'q Expr>, Error> {
    select
        .projection
        .iter()
        .map(|item| {
            match item {
                SelectItem::UnnamedExpr(expression)
                | SelectItem::ExprWithAlias { expr: expression, .. }
                | SelectItem::ExprWithAliases { expr: expression, .. } => Ok(expression),
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                    Err(Error::forward_refusal(format!(
                        "view {} selects a wildcard whose columns cannot be listed, so the \
                         replica cannot hold the view as a table of its columns. List the \
                         columns the view selects.",
                        view.stored_view_name()
                    )))
                }
            }
        })
        .collect()
}

/// The `FROM` item and column a reference reaches, by the item's address.
type Entry = (usize, usize);

/// The `FROM` item and column `expression` reads when it is a column
/// reference reaching one.
///
/// # Errors
///
/// Returns the lookup errors resolving the reference runs into.
fn entry_of<DB: sql_traits::traits::DatabaseLike>(
    expression: &Expr,
    context: &ExpressionContext<'_, '_, DB>,
) -> Result<Option<Entry>, Error> {
    let expression = unnest(expression);
    if !matches!(expression, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
        return Ok(None);
    }
    Ok(context
        .reference(expression)?
        .and_then(|(_, binding)| binding.entry())
        .map(|entry| (core::ptr::from_ref(entry.factor()).addr(), entry.ordinal())))
}

/// The positions of the outputs keying the rows of `view`: those its
/// `GROUP BY` groups by, or else the primary key of every relation it joins.
///
/// # Errors
///
/// Refuses a key the view does not pass through, naming the missing column,
/// and returns the lookup errors resolving the view runs into.
fn key<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    select: &Select,
    outputs: &[&Expr],
    names: &[String],
    context: &ExpressionContext<'_, '_, DB>,
    schema: &DB,
) -> Result<Vec<usize>, Error> {
    let entries = outputs
        .iter()
        .map(|output| entry_of(output, context))
        .collect::<Result<Vec<Option<Entry>>, Error>>()?;
    let mut key = Vec::new();
    match &select.group_by {
        GroupByExpr::Expressions(grouped, modifiers) if modifiers.is_empty() => {
            for expression in grouped {
                let position = grouped_output(expression, outputs, &entries, names, context)?
                    .ok_or_else(|| {
                        unkeyed(
                            view,
                            &format!("groups by {expression}, which is not one of its outputs"),
                        )
                    })?;
                if !key.contains(&position) {
                    key.push(position);
                }
            }
        }
        _ => return Err(unkeyed(view, "groups its rows by sets or by every column")),
    }
    if !key.is_empty() {
        return Ok(key);
    }
    if select.having.is_some() || outputs.iter().any(|output| is_aggregate_expression(output)) {
        return Err(unkeyed(view, "aggregates its rows without GROUP BY"));
    }
    let mut factors = Vec::new();
    for from in &select.from {
        joined_factors(from, &mut factors);
    }
    if factors.is_empty() {
        return Err(unkeyed(view, "reads no relation"));
    }
    for factor in factors {
        let address = core::ptr::from_ref(factor).addr();
        for (ordinal, column) in factor_key(view, factor, schema)? {
            let position = entries
                .iter()
                .position(|entry| *entry == Some((address, ordinal)))
                .ok_or_else(|| {
                    Error::forward_refusal(format!(
                        "view {} does not pass through column {column}, which keys the rows \
                         of {factor}, so the replica cannot key the rows of the table holding \
                         the view. Select {column} in the view.",
                        view.stored_view_name()
                    ))
                })?;
            if !key.contains(&position) {
                key.push(position);
            }
        }
    }
    Ok(key)
}

/// The output `expression`, a `GROUP BY` expression, groups by: the one at
/// the position a number names, the one reading the same column, the one
/// selecting the same expression, or the one an otherwise unresolved name
/// names.
///
/// # Errors
///
/// Returns the lookup errors resolving the expression runs into.
fn grouped_output<DB: sql_traits::traits::DatabaseLike>(
    expression: &Expr,
    outputs: &[&Expr],
    entries: &[Option<Entry>],
    names: &[String],
    context: &ExpressionContext<'_, '_, DB>,
) -> Result<Option<usize>, Error> {
    if let Expr::Value(value) = expression
        && let Value::Number(digits, _) = &value.value
    {
        return Ok(digits.parse::<usize>().ok().and_then(|number| number.checked_sub(1)));
    }
    if let Some(entry) = entry_of(expression, context)? {
        return Ok(entries.iter().position(|output| *output == Some(entry)));
    }
    if let Some(position) = outputs.iter().position(|output| *output == expression) {
        return Ok(Some(position));
    }
    Ok(match expression {
        Expr::Identifier(name) => {
            names.iter().position(|output| {
                if name.quote_style.is_some() {
                    *output == name.value
                } else {
                    output.eq_ignore_ascii_case(&name.value)
                }
            })
        }
        _ => None,
    })
}

/// Pushes the relations `from` joins onto `factors`, those of a
/// parenthesized join included.
fn joined_factors<'q>(from: &'q TableWithJoins, factors: &mut Vec<&'q TableFactor>) {
    for factor in
        core::iter::once(&from.relation).chain(from.joins.iter().map(|join| &join.relation))
    {
        match factor {
            TableFactor::NestedJoin { table_with_joins, .. } => {
                joined_factors(table_with_joins, factors);
            }
            other => factors.push(other),
        }
    }
}

/// The name PostgreSQL prints for a subquery in `FROM` written without an
/// alias.
const UNNAMED_SUBQUERY: &str = "unnamed_subquery";

/// The key of the relation `factor` reads, each column by its position
/// among the relation's columns and its name.
///
/// # Errors
///
/// Refuses a relation without a key, and returns the lookup errors resolving
/// it runs into.
fn factor_key<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    factor: &TableFactor,
    schema: &DB,
) -> Result<Vec<(usize, String)>, Error> {
    let TableFactor::Table { name, args: None, .. } = factor else {
        let source = match factor {
            TableFactor::Derived { alias, .. } => {
                let name = alias.as_ref().map(|alias| &alias.name);
                format!("derived table {}", name.map_or(UNNAMED_SUBQUERY.into(), Ident::to_string))
            }
            other => other.to_string(),
        };
        return Err(unkeyed(view, &format!("reads {source}, which declares no primary key")));
    };
    if let Some(table) = resolve_translation_table(schema, name)? {
        let ordinals = table.primary_key_column_ids(schema)?;
        if ordinals.is_empty() {
            let name = crate::impls::object_name::diagnostic_relation_target(
                schema,
                &crate::impls::object_name::stored_table_target(table),
            )?;
            return Err(unkeyed(
                view,
                &format!("reads table {name}, which declares no primary key"),
            ));
        }
        let columns: Vec<String> =
            table.columns(schema)?.map(|column| column.column_name().to_owned()).collect();
        return Ok(ordinals
            .into_iter()
            .map(|ordinal| (ordinal, format!("{name}.{}", columns[ordinal])))
            .collect());
    }
    if let Some(inner) = resolve_view(name, schema)? {
        let inner_table = ViewTable::of(inner, schema)?;
        return Ok(inner_table
            .key
            .iter()
            .map(|position| {
                (*position, format!("{name}.{}", inner_table.columns[*position].name.value))
            })
            .collect());
    }
    Err(unkeyed(view, &format!("reads {name}, which declares no primary key")))
}

/// The column of the table holding `view` for the output `name`, which
/// selects `expression`. A column of a table the output passes through takes
/// its declared type and default, a column drawing its default from a
/// sequence the serial type of its width, which the table translates as it
/// translates a serial column of a table, and any other output the type
/// PostgreSQL resolves for it.
///
/// # Errors
///
/// Refuses an output of a type the translation cannot settle, naming it, and
/// returns the lookup errors resolving it runs into.
fn column<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    name: &str,
    expression: &Expr,
    context: &ExpressionContext<'_, '_, DB>,
    schema: &DB,
) -> Result<ColumnDef, Error> {
    let ident = Ident::with_quote('"', name);
    if let Some((_, binding)) = context.reference(expression)?
        && let Some(entry) = binding.entry()
        && let TableFactor::Table { name: relation, .. } = entry.factor()
        && let Some(table) = resolve_translation_table(schema, relation)?
        && let Some(declared) = table.columns(schema)?.nth(entry.ordinal())
    {
        let default = crate::impls::type_kind::column_default(declared, schema);
        let declared_type = crate::impls::type_kind::column_type(declared, schema);
        let (data_type, options) = match default {
            Some(default) if is_nextval(default) => (serial_of(declared_type, schema), Vec::new()),
            Some(default) => {
                (
                    declared_type.spelled(schema).into_owned(),
                    vec![ColumnOptionDef {
                        name: None,
                        option: ColumnOption::Default(default.clone()),
                    }],
                )
            }
            None => (declared_type.spelled(schema).into_owned(), Vec::new()),
        };
        return Ok(ColumnDef { name: ident, data_type, options });
    }
    let data_type = match context.type_of(expression)? {
        OperandType::Known { type_name, typmod } => catalog_type(view, name, &type_name, typmod)?,
        OperandType::UntypedLiteral => DataType::Text,
        // The schema's views read PostgreSQL's types, so a SQLite type tells
        // no more of the column than an unknown one.
        OperandType::Sqlite { .. } | OperandType::Unknown => {
            return Err(Error::forward_refusal(format!(
                "the type of column {name} of view {} is not known, so the replica cannot hold \
                 the view as a table of its columns. Cast the column to its type in the view.",
                view.stored_view_name()
            )));
        }
    };
    Ok(ColumnDef { name: ident, data_type, options: Vec::new() })
}

/// Whether `default` draws from a sequence.
fn is_nextval(default: &Expr) -> bool {
    matches!(default, Expr::Function(function)
        if function.name.0.last().and_then(|part| part.as_ident())
            .is_some_and(|part| part.value.eq_ignore_ascii_case("nextval")))
}

/// The serial type of the width of the integer type `data_type`.
fn serial_of<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> DataType {
    let serial = match TypeKind::of(data_type, schema) {
        TypeKind::Integer(IntegerWidth::Small) => "smallserial",
        TypeKind::Integer(IntegerWidth::Big) => "bigserial",
        _ => "serial",
    };
    DataType::Custom(ObjectName::from(vec![Ident::new(serial)]), Vec::new())
}

/// The integer type of the width of the serial type `data_type`, which
/// [`serial_of`] answers, and any other type as it is.
fn integer_of(data_type: &DataType) -> DataType {
    let DataType::Custom(name, modifiers) = data_type else { return data_type.clone() };
    match name.0.as_slice() {
        [part] if modifiers.is_empty() => {
            match part.as_ident().map(|ident| ident.value.as_str()) {
                Some("smallserial") => DataType::SmallInt(None),
                Some("bigserial") => DataType::BigInt(None),
                Some("serial") => DataType::Integer(None),
                _ => data_type.clone(),
            }
        }
        _ => data_type.clone(),
    }
}

/// The data type `type_name` carrying `typmod` spells, a type of the
/// catalog under its SQL name.
///
/// # Errors
///
/// Refuses a modifier the translation cannot spell, naming column `column`
/// of `view`.
fn catalog_type<T: ViewLike>(
    view: &T,
    column: &str,
    type_name: &TargetName<'_>,
    typmod: Option<i32>,
) -> Result<DataType, Error> {
    let unspelled = || {
        Error::forward_refusal(format!(
            "column {column} of view {} is of type {type_name} with modifier {}, which the \
             replica cannot spell for the table holding the view. Cast the column to a type \
             without that modifier in the view.",
            view.stored_view_name(),
            typmod.unwrap_or_default()
        ))
    };
    if type_name.schema().is_some_and(|schema| schema != "pg_catalog") {
        if typmod.is_some() {
            return Err(unspelled());
        }
        let schema = type_name.schema().unwrap_or_default();
        return Ok(DataType::Custom(
            ObjectName::from(vec![
                written_ident(schema, type_name.schema_is_quoted()),
                written_ident(type_name.name(), type_name.name_is_quoted()),
            ]),
            Vec::new(),
        ));
    }
    let (element, array) = match type_name.name().strip_prefix('_') {
        Some(element) => (element, true),
        None => (type_name.name(), false),
    };
    let sql_name = match element {
        "int2" => "smallint",
        "int4" => "integer",
        "int8" => "bigint",
        "float4" => "real",
        "float8" => "double precision",
        "bool" => "boolean",
        "bpchar" => "char",
        "timestamptz" => "timestamp with time zone",
        "timetz" => "time with time zone",
        other => other,
    };
    let modified = match (element, typmod) {
        (_, None) => sql_name.to_owned(),
        ("numeric", Some(modifier)) if modifier >= 4 => {
            let packed = modifier - 4;
            format!("numeric({},{})", packed >> 16, packed & 0xffff)
        }
        ("varchar" | "bpchar", Some(modifier)) if modifier >= 4 => {
            format!("{sql_name}({})", modifier - 4)
        }
        ("timestamp" | "time", Some(precision)) => format!("{sql_name}({precision})"),
        ("timestamptz", Some(precision)) => format!("timestamp({precision}) with time zone"),
        ("timetz", Some(precision)) => format!("time({precision}) with time zone"),
        _ => return Err(unspelled()),
    };
    let text = if array { format!("{modified}[]") } else { modified };
    parse_type_name(&text).ok_or_else(unspelled)
}

/// The refusal of `view`, whose rows the table holding it cannot key because
/// it `reason`.
fn unkeyed<T: sql_traits::traits::ViewLike>(view: &T, reason: &str) -> Error {
    Error::forward_refusal(format!(
        "view {} reads a table off the acting role's replica with its owner's rights, so the \
         replica holds it as a table keyed by the rows it shows, but it {reason}. Grant the \
         role a privilege on the tables the view reads, or key the view by the primary key of \
         every table it joins.",
        view.stored_view_name()
    ))
}
