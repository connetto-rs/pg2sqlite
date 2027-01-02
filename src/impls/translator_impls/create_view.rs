//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `CreateView` type.

use alloc::{borrow::Cow, collections::BTreeMap};
use core::ops::ControlFlow;

use sql_traits::{
    errors::LookupError,
    prelude::SqlparserDialect,
    structs::{IdentifierCase, TargetName, View, WrittenRelation},
    traits::{DatabaseLike, Relation, RoleLike, TableLike, ViewLike},
    utils::walk::{Walk, WalkMut, walk_mut},
};
use sqlparser::ast::{
    CreateTableOptions, CreateView, Cte, Expr, FromTable, Ident, ObjectName, ObjectNamePart, Query,
    SelectItem, SetExpr, SqlOption, Statement, TableAlias, TableAliasColumnDef, TableFactor,
    TableWithJoins, Value, VisitorMut, WildcardAdditionalOptions, With,
    helpers::attached_token::AttachedToken,
};

use super::{
    cte::unused_cte_name,
    definer::{self, ActionOwner},
    view_table::{self, ViewShape},
    view_writes::{output_names, resolve_view, unaliased_definition, unreadable_columns},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{
            append_suffix, last_ident, normalize_declared_relation_name_for_sqlite,
            normalize_schema_qualified_object_name_for_sqlite, resolve_translation_table,
            sqlite_unqualified_object_name,
        },
        privileges::has_backing_table,
        query_builder::{
            make_query, make_simple_select, plain_table_factor, plain_table_with_joins,
        },
        relation_scope::RelationScopes,
        role_arms,
        role_set::RoleSet,
        scoped_relations::relation_occurrences,
        session_variable::served_roles,
    },
    traits::translator::TranslatorWithContext,
};

impl TranslatorWithContext for CreateView {
    type SQLiteEntry = CreateView;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        if self.materialized {
            return Err(Error::forward_refusal("MATERIALIZED VIEW is not supported in SQLite"));
        }

        if self.or_alter {
            return Err(Error::forward_refusal("CREATE OR ALTER VIEW is not supported in SQLite"));
        }

        if let Some(name) = crate::impls::object_name::last_ident(&self.name) {
            crate::impls::privileges::statement_refusals::refuse_search_name(name)?;
        }

        if self.secure {
            return Err(Error::forward_refusal("SECURE VIEW is not supported in SQLite"));
        }

        // SQLite views carry no options, so each one shapes the translation
        // instead.
        if let Some(option) = unsupported_option(&self.options) {
            return Err(Error::forward_refusal(format!(
                "VIEW options are not supported in SQLite: {option}"
            )));
        }

        if !self.cluster_by.is_empty() {
            return Err(Error::forward_refusal("CLUSTER BY is not supported in SQLite views"));
        }

        if self.to.is_some() {
            return Err(Error::forward_refusal("VIEW TO clause is not supported in SQLite"));
        }

        if self.with_no_schema_binding {
            return Err(Error::forward_refusal(
                "WITH NO SCHEMA BINDING is not supported in SQLite",
            ));
        }

        let source = Source::declared(self, options.written_schema().unwrap_or(schema), schema)?;
        let temporary = source.temporary;
        let roles = source.translated_for(schema, options)?;
        let computing = roles.as_ref().map(|roles| options.firing_for(roles, false));
        let options = computing.as_ref().unwrap_or(options);
        let owner = source.unread_owner(schema, options)?;
        let running_as = owner.map(|owner| options.with_running_as(owner));
        let query =
            body(&source, schema, running_as.as_ref().unwrap_or(options), false, emit)?.query;
        let query = shown_to_bodies(query, &source, schema, options)?;
        let name = if temporary {
            sqlite_unqualified_object_name(&self.name)
        } else {
            normalize_declared_relation_name_for_sqlite(schema, &self.name, false)?
        };

        Ok(CreateView {
            or_alter: false,
            or_replace: false,
            materialized: false,
            secure: false,
            copy_grants: false,
            name,
            name_before_not_exists: self.name_before_not_exists,
            columns: self.columns.clone(),
            query: Box::new(query),
            options: CreateTableOptions::default(),
            cluster_by: Vec::new(),
            comment: self.comment.clone(), // Comments are harmless, pass through
            if_not_exists: self.if_not_exists,
            temporary,
            to: None,
            params: None,
            with_no_schema_binding: false,
            check_option: None,
        })
    }
}

/// A view's definition as its body is translated.
struct Source<'a, DB: sql_traits::traits::DatabaseLike> {
    /// The view's name, for a refusal.
    name: &'a dyn core::fmt::Display,
    query: Cow<'a, Query>,
    /// The view the schema records, which names its owner.
    stored: Option<&'a DB::View>,
    /// Whether the view lives in the temporary schema.
    temporary: bool,
    /// Whether the view reads with its caller's rights.
    security_invoker: bool,
    /// Whether the view's body is fenced from its readers' conditions.
    security_barrier: bool,
}

impl<'a, DB: sql_traits::traits::DatabaseLike> Source<'a, DB> {
    /// The definition `view` writes, as `written` records it.
    fn declared(view: &'a CreateView, written: &'a DB, schema: &'a DB) -> Result<Self, Error> {
        let stored = declared_view(written, view)?;
        let security_barrier = match stored {
            Some(view) => view.is_security_barrier(),
            None => {
                View::from_node(view.clone(), SqlparserDialect::PostgreSql)?.is_security_barrier()
            }
        };
        Ok(Self {
            name: &view.name,
            query: Cow::Borrowed(&view.query),
            stored: stored
                .map(|view| schema.view_by_target(view.target_name(), IdentifierCase::AsWritten))
                .transpose()?
                .flatten(),
            temporary: view.temporary || stored.is_some_and(ViewLike::is_temporary),
            security_invoker: reads_as_the_invoker(&view.options),
            security_barrier,
        })
    }

    /// The definition of `view`, called `name`, as the schema stores it, read
    /// from the temporary schema when `temporary`, without the aliases
    /// [`unaliased_definition`] drops.
    ///
    /// # Errors
    ///
    /// Fails as [`unaliased_definition`] does.
    fn stored(
        view: &'a DB::View,
        name: &'a dyn core::fmt::Display,
        temporary: bool,
        schema: &DB,
    ) -> Result<Self, Error> {
        Ok(Self {
            name,
            query: Cow::Owned(unaliased_definition(view, schema)?),
            stored: Some(view),
            temporary,
            security_invoker: view.is_security_invoker(),
            security_barrier: view.is_security_barrier(),
        })
    }

    /// The roles the view is translated for, as [`view_table::translated_for`]
    /// answers them.
    ///
    /// # Errors
    ///
    /// Fails as [`view_table::translated_for`] does.
    fn translated_for(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<RoleSet>, Error> {
        let Some(view) = self.stored else { return Ok(None) };
        view_table::translated_for(view, schema, options)
    }

    /// The owner of a view no acting role may read or write, the role
    /// PostgreSQL then evaluates it as whenever a body reads it. `None` for a
    /// view an acting role reaches itself, and for one reading as its caller.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    fn unread_owner(
        &self,
        schema: &'a DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<ActionOwner<'a, DB>>, Error> {
        let Some(view) = self.stored.filter(|_| !self.security_invoker && !self.temporary) else {
            return Ok(None);
        };
        let roles = served_roles(schema, options)?;
        if roles.is_empty() {
            return Ok(None);
        }
        for role in roles {
            if view_table::reaches(&view.privileges(role, schema)?) {
                return Ok(None);
            }
        }
        let owner = view.owner(schema)?.and_then(|name| schema.role(name));
        Ok(Some(owner.map_or(ActionOwner::Undeclared, ActionOwner::Declared)))
    }
}

/// A view's body as SQLite reads it.
struct Body {
    query: Query,
    /// Whether the relation the view writes is read past the policies binding
    /// the owner of the view or of a view underneath.
    unfiltered: bool,
}

/// The body of `source`, reading each table whose policies bind the view's
/// owner through them. Where `checked` says so, the relation the view writes
/// is read past the policies binding its owner, and past those binding the
/// owner of each view underneath that it writes through.
///
/// # Errors
///
/// Fails as translating the query and the owner's policies does.
fn body<DB: sql_traits::traits::DatabaseLike>(
    source: &Source<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    checked: bool,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Body, Error> {
    let written = options.written_schema().unwrap_or(schema);
    let pinned = crate::impls::scope_context::stored_spelling(super::view_outputs::pin_outputs(
        &source.query,
        written,
    )?);
    let catalog_options = options.with_catalog_expression();
    let mut query = pinned.translate_with_warnings(schema, &catalog_options, emit)?;
    let unfiltered = retarget_reads(&mut query, source, schema, options, checked, emit)?;
    if source.security_barrier {
        query = super::cte::fenced(query);
    }
    Ok(Body { query, unfiltered })
}

/// `query`, the rows of `source` the acting role reads, with the rows a body
/// writing through the view reads as its owner while it runs, where those
/// differ. SQLite evaluates a view for the write of a body as it does for a
/// read of the acting role.
///
/// # Errors
///
/// Fails as [`definer::owners_reaching`] does.
fn shown_to_bodies<DB: sql_traits::traits::DatabaseLike>(
    query: Query,
    source: &Source<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Query, Error> {
    let Some(view) = source.stored.filter(|_| !source.temporary) else { return Ok(query) };
    if served_roles(schema, options)?.is_empty() {
        return Ok(query);
    }
    let owners = definer::owners_reaching(&view.stored_view_name(), schema, options)?;
    let mut read_by: Vec<(Vec<&str>, Query)> = Vec::new();
    for owner in &owners {
        let Some(rows) = rows_as(*owner, source, schema, options)? else { continue };
        if rows == query {
            continue;
        }
        match read_by.iter_mut().find(|(_, listed)| *listed == rows) {
            Some((names, _)) => names.push(owner.name()),
            None => read_by.push((vec![owner.name()], rows)),
        }
    }
    let names: Vec<&str> = read_by.iter().flat_map(|(names, _)| names).copied().collect();
    let Some(outside) = definer::outside_bodies(&names) else { return Ok(query) };
    let bodies = read_by.into_iter().map(|(names, rows)| (definer::running_among(&names), rows));
    Ok(role_arms::gated(core::iter::once((outside, query)).chain(bodies)))
}

/// The rows a body running as `owner` reads of `source`, for the acting roles
/// the replica can answer it for. `None` where it can for none, whose writes
/// through the view [`judge_written_view`] refuses.
///
/// # Errors
///
/// Propagates a lookup failure.
fn rows_as<DB: sql_traits::traits::DatabaseLike>(
    owner: ActionOwner<'_, DB>,
    source: &Source<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Query>, Error> {
    let running = options.with_running_as(owner);
    let read = |options: &crate::options::TranslationContext<'_, DB>| {
        body(source, schema, options, false, &mut |_| {}).ok().map(|body| body.query)
    };
    if let Some(rows) = read(&running) {
        return Ok(Some(rows));
    }
    let roles = served_roles(schema, options)?;
    let mut answered = RoleSet::empty(roles.len());
    for (position, role) in roles.into_iter().enumerate() {
        if runs_body(position, options) && read(&running.settled_for(Some(role.name()))).is_some() {
            answered.insert(position);
        }
    }
    if answered.is_none() {
        return Ok(None);
    }
    Ok(read(&role_arms::in_force_among(&answered, &running).firing_for(&answered, false)))
}

/// Refuses an `UPDATE` or a `DELETE` of `statement`, run with its owner's
/// rights, through a view whose rows the replica cannot read as that owner for
/// a role running the body.
///
/// # Errors
///
/// Fails as translating the view does.
pub(super) fn judge_written_view<DB: sql_traits::traits::DatabaseLike>(
    statement: &mut Statement,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(owner) = options.running_as() else { return Ok(()) };
    let Some(TableFactor::Table { name, .. }) = written_target(statement) else { return Ok(()) };
    if let Some(view) = resolve_view(name, schema)?
        && !view.is_temporary()
    {
        let declaring = options.declaring_for_body();
        view_rows(view, false, schema, &declaring.with_running_as(owner), false)?;
    }
    Ok(())
}

/// The body of `view` its check option reads a new row back through, where
/// the policies binding its owner, or the owner of a view underneath it
/// writes through, hide rows of the relation it writes. That relation is
/// read in full there, since PostgreSQL checks a new row against a view's
/// conditions apart from row-level security, while a subquery of those
/// conditions reads through the owner's policies as it does. `None` where
/// the view itself serves.
///
/// The view's own translation reports the warnings the body raises.
///
/// # Errors
///
/// Fails as translating the view does.
pub(super) fn checked_body<DB: sql_traits::traits::DatabaseLike>(
    view: &CreateView,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Query>, Error> {
    let source = Source::declared(view, options.written_schema().unwrap_or(schema), schema)?;
    let roles = source.translated_for(schema, options)?;
    let computing = roles.as_ref().map(|roles| options.firing_for(roles, false));
    let body = body(&source, schema, computing.as_ref().unwrap_or(options), true, &mut |_| {})?;
    Ok(body.unfiltered.then_some(body.query))
}

/// [`checked_body`] of `view` as the schema stores it.
///
/// # Errors
///
/// Fails as translating the view does.
pub(super) fn stored_checked_body<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Query>, Error> {
    let name = view.view_name();
    let source = Source::stored(view, &name, view.is_temporary(), schema)?;
    let roles = source.translated_for(schema, options)?;
    let computing = roles.as_ref().map(|roles| options.firing_for(roles, false));
    let body = body(&source, schema, computing.as_ref().unwrap_or(options), true, &mut |_| {})?;
    Ok(body.unfiltered.then_some(body.query))
}

/// [`checked_body`] for `view`, a view another view writes through, as a
/// relation that view's body reads in its place under the names of its
/// outputs. `None` where the view itself serves, or where the replica holds
/// it in another form.
///
/// # Errors
///
/// Fails as translating the view does.
fn checked_rows<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Query>, Error> {
    if view.is_security_invoker() {
        return Ok(None);
    }
    view_rows(view, view.is_temporary(), schema, options, true)
}

/// The rows of `view` as a relation a body running with its owner's rights
/// reads in place of the view, when an acting role the replica serves may not
/// `SELECT` some column of it, or when the view answers the role the body runs
/// as differently. SQLite tells its authorizer the name of a view a body reads
/// and not whose rights the body runs with, so the refusal of the role would
/// refuse that body too, and the replica's view answers the acting role.
/// `None` where the view itself serves, or where the replica holds it in
/// another form.
///
/// `temporary` says whether the body lives in the temporary schema.
///
/// # Errors
///
/// Fails as translating the view does, and refuses a view held as a table
/// alone which a role running the body may not `SELECT` in full.
fn refused_view_rows<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    temporary: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Box<Query>>, Error> {
    if view.is_temporary() {
        return Ok(None);
    }
    let declaring = options.declaring_for_body();
    let running_as = options.running_as().map(|owner| declaring.with_running_as(owner));
    let reading = running_as.as_ref().unwrap_or(&declaring);
    for (position, role) in served_roles(schema, options)?.into_iter().enumerate() {
        if !unreadable_columns(view, role, schema)?.is_empty() {
            if let ViewShape::Table(_) = ViewShape::of(view, schema, &declaring)? {
                if !runs_body(position, options) {
                    continue;
                }
                return Err(Error::forward_refusal(format!(
                    "a body running with its owner's rights reads view {name}, which the replica \
                     holds as a table of the rows the server delivers, and the acting role '{}' \
                     may not SELECT every column of it. SQLite would refuse that role the body \
                     too. Grant SELECT on {name} to every acting role, or have the body read \
                     what {name} reads.",
                    role.name(),
                    name = view.stored_view_name()
                )));
            }
            let rows = view_rows(view, temporary, schema, reading, false)?;
            return Ok(rows.map(Box::new));
        }
    }
    if running_as.is_none() {
        return Ok(None);
    }
    let rows = view_rows(view, temporary, schema, reading, false)?;
    let shown = view_rows(view, temporary, schema, &declaring, false)?;
    Ok(if rows == shown { None } else { rows.map(Box::new) })
}

/// Whether the role at `position` among the ones served runs the body being
/// translated.
fn runs_body<DB: sql_traits::traits::DatabaseLike>(
    position: usize,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    if options.is_settled() {
        return options.position_in_force() == Some(position);
    }
    options.firing_roles().is_none_or(|roles| roles.holds(position))
}

/// Points each read `statement`, translated to run with its owner's rights,
/// makes of a view an acting role may not read at the rows of that view. The
/// relation an `UPDATE` or a `DELETE` writes keeps its name.
///
/// # Errors
///
/// Fails as translating the view does.
pub(super) fn read_refused_views_in_statement<DB: sql_traits::traits::DatabaseLike>(
    statement: &mut Statement,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let nameless = || plain_table_factor(ObjectName(Vec::new()));
    let target = written_target(statement).map(|target| core::mem::replace(target, nameless()));
    let read = read_refused_views(statement, schema, options);
    if let Some(target) = target
        && let Some(place) = written_target(statement)
    {
        *place = target;
    }
    read
}

/// The relation `statement` updates or deletes from.
fn written_target(statement: &mut Statement) -> Option<&mut TableFactor> {
    let table = match statement {
        Statement::Update(update) => &mut update.table,
        Statement::Delete(delete) => {
            match &mut delete.from {
                FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => {
                    tables.first_mut()?
                }
            }
        }
        _ => return None,
    };
    Some(&mut table.relation)
}

/// [`read_refused_views_in_statement`] for `node`, which writes no relation.
///
/// # Errors
///
/// Fails as translating the view does.
pub(super) fn read_refused_views<N: Walk + WalkMut, DB: sql_traits::traits::DatabaseLike>(
    node: &mut N,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let mut owned_rows = BTreeMap::new();
    for name in relation_occurrences(&*node) {
        if !name.0.is_empty()
            && !owned_rows.contains_key(&name)
            && let Some(view) = resolve_view(&name, schema)?
            && let Some(rows) = refused_view_rows(view, false, schema, options)?
        {
            owned_rows.insert(name, rows);
        }
    }
    if !owned_rows.is_empty() {
        read_rows(node, owned_rows);
    }
    Ok(())
}

/// Points each read `node` makes of a relation `rows` names at its rows there.
pub(super) fn read_rows<N: WalkMut>(node: &mut N, rows: BTreeMap<ObjectName, Box<Query>>) {
    let _: ControlFlow<()> = walk_mut(
        node,
        &mut BoundReads {
            replacements: BTreeMap::new(),
            owned_rows: rows,
            scopes: RelationScopes::default(),
        },
    );
}

/// The rows of `view` as a relation named by its outputs, read in a body
/// living in the temporary schema when `temporary`. Where `checked` says so,
/// they are [`checked_body`]'s, `None` where that is the view's own. `None`
/// too where the replica holds the view in another form.
///
/// # Errors
///
/// Fails as translating the view does.
pub(super) fn view_rows<DB: sql_traits::traits::DatabaseLike>(
    view: &DB::View,
    temporary: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    checked: bool,
) -> Result<Option<Query>, Error> {
    let split = match ViewShape::of(view, schema, options)? {
        ViewShape::View => None,
        ViewShape::Split(roles) => Some(roles),
        ViewShape::Table(_) | ViewShape::Off => return Ok(None),
    };
    let name = view.view_name();
    let source = Source::stored(view, &name, temporary, schema)?;
    let computing = split.as_ref().map(|roles| roles.computing(options));
    let mut body =
        body(&source, schema, computing.as_ref().unwrap_or(options), checked, &mut |_| {})?;
    if checked && !body.unfiltered {
        return Ok(None);
    }
    if let Some(roles) = split {
        body.query = roles.rows(view, body.query, schema, options)?;
    }
    let Some(columns) = output_names(view, schema)?.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let name = Ident::new(unused_cte_name(&body.query));
    let columns = columns
        .into_iter()
        .map(|column| TableAliasColumnDef { name: Ident::with_quote('"', column), data_type: None })
        .collect();
    let with = With {
        with_token: AttachedToken::empty(),
        recursive: false,
        cte_tables: vec![Cte {
            alias: TableAlias { explicit: false, name: name.clone(), columns, at: None },
            query: Box::new(body.query),
            from: None,
            materialized: None,
            closing_paren_token: AttachedToken::empty(),
        }],
    };
    let rows = make_simple_select(
        vec![SelectItem::Wildcard(WildcardAdditionalOptions::default())],
        vec![plain_table_with_joins(ObjectName::from(vec![name]))],
        None,
    );
    Ok(Some(make_query(Some(with), SetExpr::Select(Box::new(rows)))))
}

/// True when the view declares `security_invoker = true`.
fn reads_as_the_invoker(options: &CreateTableOptions) -> bool {
    let CreateTableOptions::With(pairs) = options else { return false };
    pairs.iter().any(|pair| {
        matches!(pair, SqlOption::KeyValue { key, value }
            if option_named(key, "security_invoker")
                && matches!(value, Expr::Value(literal) if literal.value == Value::Boolean(true)))
    })
}

/// The first option the replica has no counterpart for, past
/// `security_invoker`, which picks the relations the view reads, a
/// `check_option` of `local` or `cascaded`, which its triggers apply, and
/// `security_barrier`, which fences the view's body.
fn unsupported_option(options: &CreateTableOptions) -> Option<&SqlOption> {
    let pairs: &[SqlOption] = match options {
        CreateTableOptions::None => &[],
        CreateTableOptions::With(pairs)
        | CreateTableOptions::Options(pairs)
        | CreateTableOptions::Plain(pairs)
        | CreateTableOptions::TableProperties(pairs) => pairs,
    };
    let with = matches!(options, CreateTableOptions::With(_));
    pairs.iter().find(|pair| !with || !supported(pair))
}

/// Whether the replica carries the `WITH` option `pair` of a view, whose
/// value the schema has already read as PostgreSQL does. A bare
/// `security_barrier` turns the barrier on.
fn supported(pair: &SqlOption) -> bool {
    matches!(pair, SqlOption::KeyValue { key, .. }
        if ["security_invoker", "check_option", "security_barrier"]
            .into_iter()
            .any(|name| option_named(key, name)))
        || matches!(pair, SqlOption::Ident(key) if option_named(key, "security_barrier"))
}

fn option_named(key: &ObjectName, name: &str) -> bool {
    matches!(key.0.as_slice(), [ObjectNamePart::Identifier(ident)] if ident.value.eq_ignore_ascii_case(name))
}

/// Binds every relation the view body reads to the database PostgreSQL bound
/// it to when the view was created, so a temporary table created later under
/// the same name does not capture the read.
///
/// Also points the view body at the backing table of every table it reads
/// that has one, which is how the view's owner reads a table whose policies
/// exempt it, or whose columns the acting role reads only in part. The same
/// retarget a foreign key referencing such a table already gets, so a declared
/// view and a declared reference agree about which relation holds the rows. A
/// plain view reads as its owner, named by `OWNER TO` or else the schema owner.
/// An owner the policies bind reads the backing table through its own `SELECT`
/// policies, as PostgreSQL shows that owner's rows.
///
/// Where `checked` says so, the relation the view writes, the single item of
/// its `FROM`, is read past the policies binding the owner, its backing table
/// for a table and [`checked_rows`] for a view. Answers whether it is.
fn retarget_reads<DB: sql_traits::traits::DatabaseLike>(
    query: &mut Query,
    source: &Source<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    checked: bool,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<bool, Error> {
    let written = options.written_schema().unwrap_or(schema);
    let mut replacements = BTreeMap::new();
    let mut owned_rows = BTreeMap::new();
    let mut backings = BTreeMap::new();
    for name in relation_occurrences(&*source.query) {
        let Some(identifier) = last_ident(&name) else { continue };
        let Some(target) = crate::impls::object_name::lookup_target(&name) else { continue };
        let (is_temporary, namespace, quoted) =
            match written.resolve_target_relation(target, IdentifierCase::AsWritten)? {
                Some(Relation::Table(table)) => {
                    (table.is_temporary(), table.table_schema(), table.table_schema_is_quoted())
                }
                Some(Relation::View(view)) => {
                    (view.is_temporary(), view.view_schema(), view.view_schema_is_quoted())
                }
                _ => continue,
            };
        let namespace = if is_temporary {
            Ident::new("pg_temp")
        } else if quoted {
            Ident::with_quote('"', namespace.unwrap_or("public"))
        } else {
            Ident::new(namespace.unwrap_or("public"))
        };
        let qualified = ObjectName::from(vec![namespace, identifier.clone()]);
        let translated = normalize_schema_qualified_object_name_for_sqlite(schema, &name)?;
        let mut replacement = if source.temporary {
            ObjectName::from(vec![
                Ident::new(if is_temporary { "temp" } else { "main" }),
                identifier.clone(),
            ])
        } else {
            normalize_schema_qualified_object_name_for_sqlite(schema, &qualified)?
        };
        if !source.security_invoker
            && let Some(table) = resolve_translation_table(schema, &qualified)?
        {
            let backing = append_suffix(&replacement, options.get_rls_table_suffix());
            match owner_reads(source, table, backing, schema, options, &mut *emit)? {
                OwnerReads::Relation => {}
                OwnerReads::Backing(backing) => replacement = backing,
                OwnerReads::Rows { rows, backing } => {
                    if checked {
                        backings.insert(translated.clone(), backing);
                    }
                    owned_rows.insert(translated, rows);
                    continue;
                }
            }
        }
        if !source.security_invoker
            && let Some(view) = resolve_view(&qualified, schema)?
            && let Some(rows) = refused_view_rows(view, source.temporary, schema, options)?
        {
            owned_rows.insert(translated, rows);
            continue;
        }
        if translated != replacement {
            replacements.insert(translated, replacement);
        }
    }
    let mut unfiltered = false;
    if checked
        && let Some(TableFactor::Table { name, alias, args: None, .. }) = written_factor(query)
    {
        if alias.is_none() {
            *alias = own_alias(name);
        }
        if let Some(backing) = backings.remove(name) {
            *name = backing;
            unfiltered = true;
        }
    }
    if !replacements.is_empty() || !owned_rows.is_empty() {
        let _: ControlFlow<()> = walk_mut(
            query,
            &mut BoundReads { replacements, owned_rows, scopes: RelationScopes::default() },
        );
    }
    if checked
        && !unfiltered
        && let Some(stored) = source.stored
        && let Some(base) = stored.updatable_base(schema)?
        && let WrittenRelation::View { view: inner, .. } = base.relation
        && let Some(rows) = checked_rows(inner, schema, options)?
        && let Some(factor) = written_factor(query)
        && let TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. } = factor
    {
        let alias = alias.take();
        *factor =
            TableFactor::Derived { lateral: false, subquery: Box::new(rows), alias, sample: None };
        unfiltered = true;
    }
    Ok(unfiltered)
}

/// The single item of the `FROM` of `query`'s own select, which an updatable
/// view writes.
fn written_factor(query: &mut Query) -> Option<&mut TableFactor> {
    let SetExpr::Select(select) = query.body.as_mut() else { return None };
    match select.from.as_mut_slice() {
        [TableWithJoins { relation, joins }] if joins.is_empty() => Some(relation),
        _ => None,
    }
}

/// The alias naming a relation read in place of `name` as `name` itself.
fn own_alias(name: &ObjectName) -> Option<TableAlias> {
    last_ident(name).map(|identifier| {
        TableAlias { explicit: true, name: identifier.clone(), columns: Vec::new(), at: None }
    })
}

struct BoundReads {
    replacements: BTreeMap<ObjectName, ObjectName>,
    /// The rows the owner reads of a table whose policies bind it, or of a
    /// view an acting role may not read, each standing for the relation as a
    /// derived table.
    owned_rows: BTreeMap<ObjectName, Box<Query>>,
    scopes: RelationScopes,
}

impl BoundReads {
    /// Whether `name` is a name a common table expression in scope binds.
    fn shadowed(&self, name: &ObjectName) -> bool {
        name.0.len() == 1
            && last_ident(name).is_some_and(|identifier| self.scopes.binding(identifier).is_some())
    }
}

impl VisitorMut for BoundReads {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Self::Break> {
        self.scopes.enter(query);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Self::Break> {
        self.scopes.exit();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Self::Break> {
        if let TableFactor::Table { name, alias, args: None, .. } = factor
            && !self.shadowed(name)
            && let Some(replacement) = self.replacements.get(name)
        {
            if alias.is_none() && last_ident(replacement) != last_ident(name) {
                *alias = own_alias(name);
            }
            name.clone_from(replacement);
        }
        ControlFlow::Continue(())
    }

    /// Replaced once its own name is visited, so the walk does not descend
    /// into the policies' reads, which stay the caller's.
    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Self::Break> {
        if let TableFactor::Table { name, alias, args: None, .. } = factor
            && !self.shadowed(name)
            && let Some(rows) = self.owned_rows.get(name)
        {
            let alias = alias.take().or_else(|| own_alias(name));
            *factor = TableFactor::Derived {
                lateral: false,
                subquery: rows.clone(),
                alias,
                sample: None,
            };
        }
        ControlFlow::Continue(())
    }
}

/// What the view body reads in place of a table it names.
enum OwnerReads {
    /// The relation the name translates to.
    Relation,
    /// The backing table, which the owner reads in full.
    Backing(ObjectName),
    /// The backing table's rows the owner's `SELECT` policies admit, and the
    /// backing table holding them.
    Rows { rows: Box<Query>, backing: ObjectName },
}

/// What the owner of the view `source` defines reads of `table`, whose
/// backing table is `backing` where it has one. The owner reads past the
/// acting role's grants, past row-level security where the policies exempt
/// it, and through its own `SELECT` policies where they bind it.
///
/// # Errors
///
/// Refuses an owner the schema never names, and fails as translating the
/// owner's policies does.
fn owner_reads<DB: sql_traits::traits::DatabaseLike>(
    source: &Source<'_, DB>,
    table: &DB::Table,
    backing: ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<OwnerReads, Error> {
    if !table.has_row_level_security(schema)? {
        return Ok(if has_backing_table(table, schema, options)? {
            OwnerReads::Backing(backing)
        } else {
            OwnerReads::Relation
        });
    }
    let owner = source
        .stored
        .map(|stored| stored.owner(schema))
        .transpose()?
        .flatten()
        .and_then(|name| schema.role(name));
    let Some(owner) = owner else {
        return Err(Error::forward_refusal(format!(
            "view '{}' reads table '{}', which has row-level security, as the view's owner, and \
             the schema never names that owner. Name it with ALTER VIEW {} OWNER TO, call \
             with_schema_owner_role with the role that runs the schema, or declare the view \
             WITH (security_invoker = true).",
            source.name,
            table.table_name(),
            source.name
        )));
    };
    Ok(match super::rls::owner_read_rows(table, owner, &backing, schema, options, emit)? {
        Some(rows) => OwnerReads::Rows { rows: Box::new(rows), backing },
        None => OwnerReads::Backing(backing),
    })
}

/// The stored view `view` declares.
pub(super) fn declared_view<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    view: &CreateView,
) -> Result<Option<&'a <DB as DatabaseLike>::View>, LookupError> {
    let idents: Vec<&Ident> = view.name.0.iter().filter_map(ObjectNamePart::as_ident).collect();
    let Some((last, qualifier)) = idents.split_last() else { return Ok(None) };
    let target = TargetName::new(&last.value, last.quote_style.is_some());
    let target = match qualifier.last() {
        Some(schema_name) => {
            target.with_schema(&schema_name.value, schema_name.quote_style.is_some())
        }
        None if view.temporary => target.with_schema("pg_temp", false),
        None => {
            let temporary = schema.view_by_target(
                target.clone().with_schema("pg_temp", false),
                IdentifierCase::AsWritten,
            )?;
            if temporary.is_some()
                && (schema.view_by_target(target.clone(), IdentifierCase::AsWritten)?.is_none()
                    || reads_temporary_relation(schema, &view.query)?)
            {
                return Ok(temporary);
            }
            target
        }
    };
    schema.view_by_target(target, IdentifierCase::AsWritten)
}

/// Whether a query binds to a temporary table or view.
fn reads_temporary_relation<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    query: &Query,
) -> Result<bool, LookupError> {
    let names = relation_occurrences(query);
    for target in names.iter().filter_map(crate::impls::object_name::lookup_target) {
        let temporary = match schema.resolve_target_relation(target, IdentifierCase::AsWritten)? {
            Some(Relation::Table(table)) => table.is_temporary(),
            Some(Relation::View(view)) => view.is_temporary(),
            _ => false,
        };
        if temporary {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use sql_traits::{
        prelude::ParserDBDialect,
        structs::{ParserDB, ParserDBBuilder, ViewMetadata},
    };
    use sqlparser::dialect::PostgreSqlDialect;

    use super::*;

    #[test]
    fn declared_view_refuses_ambiguous_destination() -> Result<(), sql_traits::errors::Error> {
        let written = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE VIEW public.visible AS SELECT 1 AS value",
        )?;
        let view = Arc::new(
            written
                .views()
                .next()
                .ok_or(sqlparser::parser::ParserError::ParserError(
                    "Expected a stored view".to_owned(),
                ))?
                .clone(),
        );
        let query = Box::new(view.declaration().query().clone());
        let schema: ParserDB =
            ParserDBBuilder::new("translation_db".to_owned(), ParserDBDialect::default())
                .add_view(Arc::clone(&view), ViewMetadata::default())
                .add_view(view, ViewMetadata::default())
                .into();
        let declaration = CreateView {
            or_alter: false,
            or_replace: false,
            materialized: false,
            secure: false,
            copy_grants: false,
            name: ObjectName::from(vec![Ident::new("public"), Ident::new("visible")]),
            name_before_not_exists: false,
            columns: Vec::new(),
            query,
            options: CreateTableOptions::default(),
            cluster_by: Vec::new(),
            comment: None,
            if_not_exists: false,
            temporary: false,
            to: None,
            params: None,
            with_no_schema_binding: false,
            check_option: None,
        };

        assert!(matches!(
            Source::declared(&declaration, &written, &schema),
            Err(Error::LookupError(LookupError::AmbiguousTableLookup { .. }))
        ));
        Ok(())
    }
}
