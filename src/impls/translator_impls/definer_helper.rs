//! A call to a `SECURITY DEFINER` SQL helper, written as the set it returns.
//!
//! A policy compares a column to what a helper returns, as
//! `x IN (SELECT authz.f('admin'))`, `x = ANY (ARRAY(SELECT
//! authz.f('admin')))` or `x = (SELECT authz.f('admin'))`, or reads the
//! helper's rows where a table goes, as
//! `(a, b) IN (SELECT * FROM authz.f('admin'))`. SQLite has no functions of
//! the schema's own to call, so the call reads the rows of a helper function
//! the replica registers, one per helper and arguments, whose body is the
//! query `FunctionLike::helper_set` reads out of the helper's body, one
//! `SELECT` per arm joined by `UNION`. A set the body reads from an item of
//! its `WITH` is one item of the query's `WITH`, which every arm naming it
//! reads. Each arm reads the backing table of a table that has one, because
//! the helper runs as an owner that this reading has checked is exempt from
//! every policy it reads past, and the owner reads past the acting role's
//! grants. A table on which the acting role holds no privilege is left out
//! of the replica, so a helper reading one is refused.

use alloc::{borrow::Cow, collections::BTreeMap, sync::Arc};
use core::{cell::RefCell, convert::Infallible, ops::ControlFlow, ptr};

use sql_traits::{
    errors::HelperSetError,
    structs::{
        AntiJoin, BodyItem, CalledArm, CallerGate, CapOperand, ComparisonOperands, ExcludedSet,
        GrantArm, GrantedTo, HelperArm, HelperSet, JoinedRow, ParentArm, RequestNormalization,
        Restriction, Returned, RowCap, RowField, SessionSetting, SetCapOperand, SetColumn,
        SetPacking, SetSetting, SetSource, SettingArm, SettingComparison, SettingContent,
        SettingRows, SettingValue, TableTest, TimeBound, TimeComparison, UnsetSetting, WalkArm,
        WalkDirection,
    },
    traits::{DatabaseLike, FunctionLike, TableLike},
    utils::{
        identifier_resolution::SearchPath,
        walk::{walk, walk_expressions, walk_mut},
    },
};
use sqlparser::ast::{
    ArrayElemTypeDef, BinaryOperator, CaseWhen, CastKind, Cte, CteAsMaterialized, DataType,
    Distinct, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList,
    FunctionArguments, Ident, InTarget, Join, JoinConstraint, JoinOperator, ObjectName,
    ObjectNamePart, Query, SelectItem, SetExpr, SetOperator, SetQuantifier, TableAlias,
    TableAliasColumnDef, TableFactor, TableFunctionArgs, TableWithJoins, Value, ValueWithSpan,
    Visitor, VisitorMut, WildcardAdditionalOptions, With, helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address,
        column_access::{from_names, holds},
        expr_helpers::{is_not_null, is_null},
        function_helpers::{
            number_literal, query_projection, simple_function_expr, string_literal,
        },
        helper_functions::relations,
        object_name::{declared_column_ident, last_ident, stored_table_name, written_ident},
        privileges::{RoleTable, has_backing_table},
        query_builder::{
            aliased_table_factor, from_relation, make_query, make_simple_select,
            plain_table_factor, single_expr_query, table_function_factor,
        },
        role_arms, session_variable,
        shared_helpers::leaf_factors,
        translator_impls::{
            definer::ActionOwner,
            expr::raised_error,
            helper_answers::CONDITIONS,
            sql_helper::{self, Lookup, declared_helper, hidden_read, inlined_rows},
        },
    },
    options::{InlinedBody, TranslationContext},
    traits::TranslatorWithContext,
    warnings::{DowngradeLocation, TranslationWarning, WarningSink},
};

/// The SQLite query answering `subquery`, when `subquery` is `SELECT f(...)`
/// and `f` is a function the schema declares.
///
/// `None` leaves the subquery to the ordinary translation, for a call the
/// schema does not declare and for one the destination registers under
/// `with_user_defined_functions`.
///
/// # Errors
///
/// Refuses the call when no deployment is configured, when
/// `FunctionLike::helper_set` cannot answer the helper, when the helper or a
/// set it excludes reads a table the acting role holds no privilege on, which
/// the translation leaves out of the replica, and when the query over its
/// tables does not translate.
pub(crate) fn helper_membership<DB: sql_traits::traits::DatabaseLike>(
    subquery: &Query,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Query>, Error> {
    let Some((call, helper)) = set_call(subquery, schema, options)? else { return Ok(None) };
    let arguments = call_arguments(call, helper, &call_search_path(schema, options)?, schema);
    let arms = role_arms::per_role(None, options, emit, |options, emit| {
        helper_query(helper, &call.name, arguments.clone(), &[], schema, options, emit)
    })?;
    Ok(Some(role_arms::united(arms, options)))
}

/// The SQLite expression answering the scalar subquery `subquery`, when
/// `subquery` is `SELECT f(...)` and `f` is a set-returning function the
/// schema declares: `NULL` for a set holding no row, the value of its one
/// row, and an error past one row, where PostgreSQL raises `21000`.
///
/// `None` is as for [`helper_membership`].
///
/// # Errors
///
/// Refuses the call as [`helper_membership`] does, and a helper returning rows
/// of several columns, each of which the subquery answers as one record.
pub(crate) fn helper_value<DB: sql_traits::traits::DatabaseLike>(
    subquery: &Query,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Expr>, Error> {
    let Some((call, helper)) = set_call(subquery, schema, options)? else { return Ok(None) };
    let name = &call.name;
    let columns = returned_columns(helper, schema);
    if columns.len() > 1 {
        return Err(Error::forward_refusal(format!(
            "(SELECT {name}(...)) answers each row of {name}() as one record of its {} columns, \
             which the replica holds no type for. Compare the columns with (a, b) IN (SELECT * \
             FROM {name}(...)).",
            columns.len()
        )));
    }
    let value = Ident::new(VALUE);
    let arguments = call_arguments(call, helper, &call_search_path(schema, options)?, schema);
    let arms = role_arms::per_role(None, options, emit, |options, emit| {
        let names = core::slice::from_ref(&value);
        helper_query(helper, name, arguments.clone(), names, schema, options, emit)
            .map(|set| one_value(set, &value))
    })?;
    Ok(Some(role_arms::chosen(arms, options)))
}

/// The one value of the column `value` of `set`, `NULL` where it holds no
/// row, failing the statement where it holds several.
fn one_value(set: Query, value: &Ident) -> Expr {
    let rows =
        TableFactor::Derived { lateral: false, subquery: Box::new(set), alias: None, sample: None };
    let answer = Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![CaseWhen {
            condition: Expr::BinaryOp {
                left: Box::new(simple_function_expr("count", vec![number_literal("1")], None)),
                op: BinaryOperator::Gt,
                right: Box::new(number_literal("1")),
            },
            result: raised_error(
                sqlstate::pg::CARDINALITY_VIOLATION,
                "more than one row returned by a subquery used as an expression",
            ),
        }],
        else_result: Some(Box::new(simple_function_expr(
            "min",
            vec![Expr::Identifier(value.clone())],
            None,
        ))),
    };
    Expr::Subquery(Box::new(single_expr_query(answer, from_relation(rows), None)))
}

/// The call `subquery` makes and the set-returning function the schema
/// declares under its name, when `subquery` is `SELECT f(...)`.
///
/// # Errors
///
/// Propagates a lookup failure, an overloaded name among them.
fn set_call<'q, 's, DB: sql_traits::traits::DatabaseLike>(
    subquery: &'q Query,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(&'q Function, &'s <DB as DatabaseLike>::Function)>, Error> {
    let Some(Expr::Function(call)) = query_projection(subquery) else { return Ok(None) };
    // A helper returning one value stands for its body, which the call's
    // ordinary translation writes in place of it.
    let helper = declared_helper(call, schema, options)?;
    Ok(helper.filter(|helper| helper.returns_set()).map(|helper| (call, helper)))
}

/// The literals `call` passes to `helper`, read on `search_path`, or the
/// refusal of the first argument that is none.
fn call_arguments<DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    helper: &<DB as DatabaseLike>::Function,
    search_path: &SearchPath<'_>,
    schema: &DB,
) -> Result<Vec<Value>, HelperSetError> {
    match &call.args {
        FunctionArguments::List(list) if list.clauses.is_empty() => {
            arguments(helper, &list.args, search_path, schema)
        }
        other => Err(unsupported_argument(&call.name, other)),
    }
}

/// The derived table answering `FROM f(...) [AS alias [(columns)]]`, when `f`
/// is a function the schema declares, under the relation and column names
/// PostgreSQL gives the call's rows.
///
/// The relation is the alias, or the function's name without one. The
/// columns are the ones `RETURNS TABLE (...)` declares, or the relation's name
/// for the one column of `RETURNS SETOF` a scalar type, the alias's columns
/// renaming the leading ones. A `LANGUAGE sql` helper running as its caller
/// reads the rows of its body, as [`inlined_rows`] writes them, and any other
/// the set `helper_set` reads. `None` is as for [`helper_membership`].
///
/// # Errors
///
/// Refuses the call as [`helper_membership`] or [`inlined_rows`] does, and an
/// alias carrying a data type or naming more columns than the helper
/// returns, both of which PostgreSQL refuses too.
pub(crate) fn helper_rows<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    arguments: &[FunctionArg],
    alias: Option<&TableAlias>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<TableFactor>, Error> {
    let Some(helper) = declared_helper(
        &crate::impls::function_helpers::relation_function(name, arguments),
        schema,
        options,
    )?
    else {
        return Ok(None);
    };
    let Some(function) = last_ident(name) else { return Ok(None) };
    let relation = alias.map_or(function, |alias| &alias.name).clone();
    let mut columns = returned_columns(helper, schema);
    if columns.is_empty() {
        columns.push(relation.clone());
    }
    if let Some(alias) = alias {
        if let Some(typed) = alias.columns.iter().find(|column| column.data_type.is_some()) {
            return Err(Error::forward_refusal(format!(
                "{name}() AS {} ({} ...) carries a data type in the column alias list, which \
                 PostgreSQL accepts only on a function returning record. Name the columns alone.",
                alias.name, typed.name
            )));
        }
        if alias.columns.len() > columns.len() {
            return Err(Error::forward_refusal(format!(
                "The alias {} names {} columns for {name}(), which returns {}. PostgreSQL refuses \
                 the longer list too. Name at most the columns the function returns.",
                alias.name,
                alias.columns.len(),
                columns.len()
            )));
        }
        for (column, renamed) in columns.iter_mut().zip(&alias.columns) {
            column.clone_from(&renamed.name);
        }
    }
    let arms = role_arms::per_role(None, options, emit, |options, emit| {
        if let Some(rows) = inlined_rows(name, arguments, helper, &columns, schema, options, emit)?
        {
            return Ok(rows);
        }
        let search_path = call_search_path(schema, options)?;
        let arguments = self::arguments(helper, arguments, &search_path, schema);
        helper_query(helper, name, arguments, &columns, schema, options, emit)
    })?;
    let rows = role_arms::united(arms, options);
    Ok(Some(TableFactor::Derived {
        lateral: false,
        subquery: Box::new(rows),
        alias: Some(TableAlias { explicit: true, name: relation, columns: Vec::new(), at: None }),
        sample: None,
    }))
}

/// Refuses a call in the FROM list `from` to a function the schema declares
/// that is passed a column another item of that list may hold.
///
/// PostgreSQL reads such a call `LATERAL`, in the FROM list of a `SELECT` or
/// an `UPDATE` and the `USING` list of a `DELETE` alike, so a bare column or
/// one qualified by the name an item of the list exposes reads that item, and
/// SQLite reads the derived table written in place of the call only against
/// the queries around it, where the same name may read another relation. A
/// column qualified by a name no item exposes reads an enclosing query in
/// both. A PL/pgSQL variable, a field of one, and a field of a trigger's
/// `NEW` or `OLD` are no item of the list and pass.
///
/// # Errors
///
/// Refuses the first such call, naming it.
pub(crate) fn check_lateral_calls<DB: sql_traits::traits::DatabaseLike>(
    from: &[TableWithJoins],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let factors = leaf_factors(from);
    if factors.len() < 2 {
        return Ok(());
    }
    let mut exposed = Vec::new();
    for item in from {
        from_names(item, &mut exposed);
    }
    for factor in factors {
        let (name, arguments) = match factor {
            TableFactor::Table { name, args: Some(arguments), .. } => (name, &arguments.args),
            TableFactor::Function { name, args, .. } => (name, args),
            _ => continue,
        };
        let reads_column = walk_expressions(arguments, |expr| {
            let reaches = match expr {
                Expr::Identifier(ident) => !options.is_variable(&ident.value),
                Expr::CompoundIdentifier(parts) => {
                    match parts.as_slice() {
                        [first, ..]
                            if options.is_variable(&first.value)
                                || options
                                    .trigger_row(&Expr::Identifier(first.clone()))
                                    .is_some() =>
                        {
                            false
                        }
                        parts => {
                            parts
                                .iter()
                                .rev()
                                .nth(1)
                                .is_none_or(|qualifier| holds(&exposed, qualifier))
                        }
                    }
                }
                _ => false,
            };
            if reaches { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .is_break();
        if reads_column
            && declared_helper(
                &crate::impls::function_helpers::relation_function(name, arguments),
                schema,
                options,
            )?
            .is_some()
        {
            return Err(Error::forward_refusal(format!(
                "{name}() is passed a column beside another item of the FROM list, which \
                 PostgreSQL reads LATERAL, reaching that item, and SQLite has no LATERAL. Call \
                 it alone in the FROM list of a subquery, as EXISTS (SELECT 1 FROM {name}(...))."
            )));
        }
    }
    Ok(())
}

/// The refusal of a call to `name` that `helper_set` cannot answer.
fn untranslatable(name: &ObjectName, error: &HelperSetError) -> Error {
    Error::forward_refusal(format!("{name}() cannot be translated as the set it returns: {error}"))
}

/// The SQLite query returning the set `helper` returns for `arguments` under
/// `names`, or the refusal of the reason they cannot be read, the role
/// lacking `EXECUTE` on `helper` among them. A call
/// repeating one [`HelperQueries`] kept answers the query that one
/// translated to, raising its warnings again.
///
/// The set is the body of a helper function taking no parameter, one per
/// helper and arguments, answering the columns the helper returns, or one
/// named as the helper for a set of a scalar type, and the query reads them
/// by `names`, a column past the end of `names` by its own. A set reading
/// the table the enclosing `INSERT` writes is written in place, so SQLite
/// copies the source before writing a row of it, and one reading the table
/// whose stored row the enclosing guard judges is an item of the guard's
/// `WITH`.
fn helper_query<DB: sql_traits::traits::DatabaseLike>(
    helper: &<DB as DatabaseLike>::Function,
    name: &ObjectName,
    arguments: Result<Vec<Value>, HelperSetError>,
    names: &[Ident],
    schema: &DB,
    caller: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Query, Error> {
    sql_helper::check_call_privileges(name, helper, Lookup::of_context(caller), schema, caller)?;
    let call = helper_call(helper, name, arguments.as_deref().ok(), names, schema, caller);
    if let Some(kept) = call.as_deref().and_then(|call| kept_query(call, caller, emit)) {
        return Ok(kept);
    }
    let options = &*caller.helper_body();
    let Some(deployment) = options.get_deployment() else {
        return Err(Error::forward_refusal(format!(
            "{name}() is a function the schema declares, and a call to it translates as the set \
             it returns for the caller, which takes the deployment declaring the caller's \
             setting. Pass it with with_deployment(...)."
        )));
    };
    let role = options.role_in_force();
    let set = arguments
        .and_then(|arguments| {
            options
                .helper_sets()
                .and_then(|sets| sets.answer(helper, &arguments, role, schema))
                .unwrap_or_else(|| {
                    helper
                        .helper_set(&arguments, deployment, role, schema, &CONDITIONS)
                        .map(Arc::new)
                })
        })
        .map_err(|error| untranslatable(name, &error))?;
    // A set is answered for a `SECURITY DEFINER` helper alone, so the calls
    // its body makes are its owner's.
    let owned = match session_variable::first_served(schema, options)? {
        Some(_) => {
            let owner = sql_helper::owner(name, helper, schema)?;
            Some(options.with_running_as(ActionOwner::Declared(owner)))
        }
        None => None,
    };
    let body = owned.as_ref().unwrap_or(options);
    let mut warnings = Vec::new();
    let declared = returned_types(helper, schema);
    let lowered =
        lower(&set, name, &declared, &[], schema, body, &mut |warning| warnings.push(warning))?;
    let reads_the_written_table = options.reads_written(&lowered);
    if reads_the_written_table && options.shared_sets().is_none() {
        let in_place = lower(&set, name, &declared, names, schema, body, &mut |_| {})?;
        raise(warnings, caller, emit);
        return Ok(in_place);
    }
    let mut columns = returned_columns(helper, schema);
    if columns.is_empty() {
        columns.extend(last_ident(name).cloned());
    }
    if reads_the_written_table && let Some(shared) = options.shared_sets() {
        let query = sql_helper::shared_call(shared, &columns, names, lowered);
        if let Some(call) = call {
            shared.queries.borrow_mut().keep(call, &query, &warnings);
        }
        raise(warnings, caller, emit);
        return Ok(query);
    }
    let query = sql_helper::helper_call(helper, &columns, names, Vec::new(), lowered, options);
    if let Some(call) = call {
        let mut cache = options.batch_cache().borrow_mut();
        if cache.holds(call.schema) {
            cache.helper_queries.keep(call, &query, &warnings);
        }
    }
    raise(warnings, caller, emit);
    Ok(query)
}

/// The SQLite query answering `set`, the set a call to `name` returns in
/// columns of the `declared` types, under `names`.
fn lower<'db, DB: sql_traits::traits::DatabaseLike>(
    set: &HelperSet<'db, DB>,
    name: &ObjectName,
    declared: &[&DB::DataType],
    names: &[Ident],
    schema: &'db DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Query, Error> {
    let mut lowering =
        Lowering { helper: name, schema, read: Vec::new(), named: 0, items: Vec::new() };
    let mut lowered = lowering.set(set, declared, names)?;
    if !lowering.items.is_empty() {
        // Items go ahead of any walk the set already names.
        let mut cte_tables: Vec<Cte> = lowering.items.into_iter().map(|item| item.cte).collect();
        let recursive = lowered.with.as_ref().is_some_and(|with| with.recursive);
        cte_tables.extend(lowered.with.take().into_iter().flat_map(|with| with.cte_tables));
        lowered.with = Some(With { with_token: AttachedToken::empty(), recursive, cte_tables });
    }
    let acting = session_variable::acting_role(schema, options)?;
    let mut guarded = Vec::new();
    for table in lowering.read {
        if let Some(acting) = acting
            && !RoleTable::in_batch(table, Some(acting), schema, options)?.reads_any()
        {
            return Err(Error::forward_refusal(format!(
                "{name}() cannot be translated as the set it returns: it {}.",
                hidden_read(
                    &crate::impls::object_name::diagnostic_relation_target(
                        schema,
                        &crate::impls::object_name::stored_table_target(table),
                    )?,
                    acting,
                )
            )));
        }
        let table_name = table.table_name();
        if !guarded.contains(&table_name) && has_backing_table(table, schema, options)? {
            guarded.push(table_name);
        }
    }
    let mut lowered = lowered.translate_with_warnings(schema, options, emit)?;
    let ControlFlow::Continue(()) = walk_mut(
        &mut lowered,
        &mut BackingTables { guarded: &guarded, suffix: options.get_rls_table_suffix() },
    );
    Ok(lowered)
}

/// The columns `RETURNS TABLE (...)` declares on `helper`, none for a
/// function returning a scalar type or a set of one.
fn returned_columns<DB: sql_traits::traits::DatabaseLike>(
    helper: &<DB as DatabaseLike>::Function,
    schema: &DB,
) -> Vec<Ident> {
    helper
        .returned_columns(schema)
        .map(|(column, _)| written_ident(column.name(), column.name_is_quoted()))
        .collect()
}

/// The type `helper` declares each column it returns in, or the one type of
/// a set of a scalar type.
fn returned_types<'db, DB: sql_traits::traits::DatabaseLike>(
    helper: &'db <DB as DatabaseLike>::Function,
    schema: &'db DB,
) -> Vec<&'db DB::DataType> {
    let mut declared: Vec<&DB::DataType> =
        helper.returned_columns(schema).map(|(_, declared)| declared).collect();
    if declared.is_empty() {
        declared.extend(helper.return_type(schema));
    }
    declared
}

/// The query kept for `call`, raising the warnings its translation raised.
/// The enclosing guard's own come first, and one the batch keeps does not
/// answer a call whose set reads the table `caller` writes.
fn kept_query<DB: sql_traits::traits::DatabaseLike>(
    call: &HelperCall,
    caller: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Option<Query> {
    let mut answer = |kept: &TranslatedSet| {
        raise(kept.warnings.iter().cloned(), caller, emit);
        copied(&kept.query, kept.nesting)
    };
    if let Some(shared) = caller.shared_sets()
        && let Some(kept) = shared.queries.borrow().get(call)
    {
        return Some(answer(kept));
    }
    let cache = caller.batch_cache().borrow();
    let kept = cache.helper_queries.get(call)?;
    (!caller.reads_written(&kept.query)).then(|| answer(kept))
}

/// The sets of the helpers reading the table whose stored row a guard judges,
/// one item of the guard's `WITH` each, however many calls read it.
#[derive(Default)]
pub(crate) struct SharedSets {
    items: RefCell<Vec<Cte>>,
    /// The queries reading them, by the call each answers.
    queries: RefCell<HelperQueries>,
}

impl SharedSets {
    /// The name of the item answering the rows of `body` as `columns`.
    pub(crate) fn item(&self, columns: &[Ident], body: Query) -> Ident {
        let mut items = self.items.borrow_mut();
        let answers = |item: &&Cte| {
            item.alias.columns.iter().map(|column| &column.name).eq(columns) && *item.query == body
        };
        if let Some(item) = items.iter().find(answers) {
            return item.alias.name.clone();
        }
        let name = Ident::new(format!("pg2sqlite_set_{}", items.len()));
        items.push(with_item(name.clone(), columns, body, None));
        name
    }

    /// Whether one of the items is called `name`.
    pub(crate) fn holds(&self, name: &str) -> bool {
        self.items.borrow().iter().any(|item| item.alias.name.value == name)
    }

    /// The columns and the query of the item called `name`.
    pub(crate) fn set(&self, name: &str) -> Option<(Vec<Ident>, Query)> {
        let items = self.items.borrow();
        let item = items.iter().find(|item| item.alias.name.value == name)?;
        let columns = item.alias.columns.iter().map(|column| column.name.clone()).collect();
        Some((columns, (*item.query).clone()))
    }

    /// Whether `query` reads one of the items.
    pub(crate) fn is_read_by(&self, query: &Query) -> bool {
        let mut read = Vec::new();
        relations(query, &mut read);
        self.items.borrow().iter().any(|item| read.contains(&item.alias.name.value))
    }

    /// The items, each after those it reads.
    pub(crate) fn into_items(self) -> Vec<Cte> {
        self.items.into_inner()
    }
}

/// The `WITH` item `name` answering the rows of `query` as `columns`, or under
/// the query's own names when there are none.
pub(crate) fn with_item(
    name: Ident,
    columns: &[Ident],
    query: Query,
    materialized: Option<CteAsMaterialized>,
) -> Cte {
    let columns = columns
        .iter()
        .map(|column| TableAliasColumnDef { name: column.clone(), data_type: None })
        .collect();
    Cte {
        alias: TableAlias { explicit: false, name, columns, at: None },
        query: Box::new(query),
        from: None,
        materialized,
        closing_paren_token: AttachedToken::empty(),
    }
}

/// Raises `warnings`, collected translating the body of a helper, through
/// `emit`, an expression of the body counting as one of the object `caller`
/// translates.
fn raise<DB: sql_traits::traits::DatabaseLike>(
    warnings: impl IntoIterator<Item = TranslationWarning>,
    caller: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) {
    for mut warning in warnings {
        if let TranslationWarning::LossyDowngrade {
            location: DowngradeLocation::Expression { object: object @ None, .. },
            ..
        } = &mut warning
        {
            *object = caller.declared_object();
        }
        emit(warning);
    }
}

/// The helper sets translated against the schemas a batch's translation
/// holds alive, so a call repeated across its policies translates once.
#[derive(Default, Clone)]
pub(crate) struct HelperQueries(BTreeMap<Box<HelperCall>, TranslatedSet>);

impl HelperQueries {
    fn get(&self, call: &HelperCall) -> Option<&TranslatedSet> {
        self.0.get(call)
    }

    /// Keeps `query` and `warnings` for `call`.
    #[cfg_attr(feature = "std", recursive::recursive)]
    fn keep(&mut self, call: Box<HelperCall>, query: &Query, warnings: &[TranslationWarning]) {
        let mut nesting = Nesting { depth: 0, deepest: 0 };
        let ControlFlow::Continue(()) = walk(query, &mut nesting);
        self.0.insert(
            call,
            TranslatedSet {
                query: copied(query, nesting.deepest),
                nesting: nesting.deepest,
                warnings: warnings.to_vec(),
            },
        );
    }
}

/// The stack copying one nested query takes, about 40 KiB in a debug build.
#[cfg(feature = "std")]
const QUERY_STACK: usize = 64 * 1024;

/// A copy of `query`, which nests `nesting` queries, made on a stack grown to
/// the recursion through them, since the copy runs outside the translator's
/// stack growth.
#[cfg(feature = "std")]
fn copied(query: &Query, nesting: usize) -> Query {
    let stack = nesting.saturating_add(1).saturating_mul(QUERY_STACK);
    stacker::maybe_grow(stack, stack, || query.clone())
}

/// A copy of `query`.
#[cfg(not(feature = "std"))]
fn copied(query: &Query, _nesting: usize) -> Query {
    query.clone()
}

/// The depth of the query a walk is in and the deepest it reached.
struct Nesting {
    depth: usize,
    deepest: usize,
}

impl Visitor for Nesting {
    type Break = Infallible;

    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<Infallible> {
        self.depth += 1;
        self.deepest = self.deepest.max(self.depth);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Infallible> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

/// The call of `helper` as `name` with `arguments` under `names`, which a
/// translation in `context` can keep, boxed so the recursion through a
/// helper's set holds no copy of it.
fn helper_call<DB: sql_traits::traits::DatabaseLike>(
    helper: &<DB as DatabaseLike>::Function,
    name: &ObjectName,
    arguments: Option<&[Value]>,
    names: &[Ident],
    schema: &DB,
    context: &TranslationContext<'_, DB>,
) -> Option<Box<HelperCall>> {
    if context.inlined_body().is_some() {
        return None;
    }
    Some(Box::new(HelperCall {
        schema: address(schema),
        helper: address(helper),
        name: name.clone(),
        arguments: arguments?.to_vec(),
        names: names.to_vec(),
        schema_is_complete: context.schema_is_complete(),
        subqueries_allowed: context.allows_subqueries(),
        running_as: context.running_as().map(|role| role.name().to_owned()),
        role: context.role_in_force().map(str::to_owned),
    }))
}

/// A helper call, by what its translation reads.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HelperCall {
    /// The address of the schema it translates against.
    schema: usize,
    /// The address of the helper it calls.
    helper: usize,
    /// The name the call writes, which refusals and warnings name.
    name: ObjectName,
    arguments: Vec<Value>,
    /// The names its rows take.
    names: Vec<Ident>,
    schema_is_complete: bool,
    subqueries_allowed: bool,
    /// The role the body holding the call runs as, if not the acting role.
    running_as: Option<String>,
    /// The role its translation settles role-dependent answers for.
    role: Option<String>,
}

/// A helper call's query and the warnings its translation raised.
#[derive(Clone)]
struct TranslatedSet {
    query: Query,
    /// The most queries `query` nests.
    nesting: usize,
    warnings: Vec<TranslationWarning>,
}

/// The literals a call to `helper` passes, one per argument, as
/// `FunctionLike::helper_argument` reads each on `search_path`.
fn arguments<DB: sql_traits::traits::DatabaseLike>(
    helper: &<DB as DatabaseLike>::Function,
    arguments: &[FunctionArg],
    search_path: &SearchPath<'_>,
    schema: &DB,
) -> Result<Vec<Value>, HelperSetError> {
    arguments
        .iter()
        .enumerate()
        .map(|(position, argument)| helper.helper_argument(position, argument, search_path, schema))
        .collect()
}

/// The path an unqualified name a call writes resolves on, the `search_path`
/// of the innermost function translated in place of a call that sets one,
/// and the session's otherwise.
fn call_search_path<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    context: &'s TranslationContext<'_, DB>,
) -> Result<SearchPath<'s>, Error> {
    for function in context.inlined_body().into_iter().flat_map(InlinedBody::chain) {
        if let Some(path) = function.search_path(schema)? {
            return Ok(path);
        }
    }
    Ok(schema.search_path().map(|(name, exact)| (Cow::Borrowed(name), exact)).collect())
}

/// The refusal of `argument`, which is no literal a helper set can bind.
fn unsupported_argument(name: &ObjectName, argument: &dyn ToString) -> HelperSetError {
    HelperSetError::UnsupportedArgument {
        function: name.to_string(),
        argument: argument.to_string(),
    }
}

/// The alias of the table a grant or parent arm reads, and of a walk's edges.
const ARM: &str = "arm";
/// The alias of the table an anti-join reads.
const BLOCKING: &str = "blocking";
/// The alias of the table a table test reads.
const TESTED: &str = "tested";
/// The walk's columns, one per column of the key it walks, numbered from 0.
const NODE: &str = "node";
/// The alias of the edges a walk follows, and their columns, a next and a
/// previous one per column of the key, numbered as the walk's.
const EDGE: &str = "edge";
const NEXT: &str = "next";
const PREVIOUS: &str = "previous";

/// The alias of the row an edge adds.
const ADDED: &str = "added";

/// The alias of the rows a called arm reads.
const CALLED: &str = "called";
/// The one column of a list of labels.
const LABEL: &str = "label";
/// The alias of the rows a set or a set of rows the request carries unpacks
/// to.
const REQUEST_ROWS: &str = "request_rows";
const VALUE: &str = "value";

/// Writes a helper's set as a PostgreSQL query over the tables its arms read,
/// under their declared names so the translation resolves their columns.
struct Lowering<'h, 'db, DB: sql_traits::traits::DatabaseLike> {
    /// The helper, as refusals name it.
    helper: &'h ObjectName,
    schema: &'db DB,
    /// Every table the query reads, in the order it reads them.
    read: Vec<&'db DB::Table>,
    /// How many walks and items the query names so far.
    named: usize,
    /// The body items the query reads, each ahead of the items reading it.
    items: Vec<LoweredItem>,
}

/// A body item, written as one item of the lowered query's `WITH`.
struct LoweredItem {
    name: String,
    name_is_quoted: bool,
    cte: Cte,
}

impl<'db, DB: sql_traits::traits::DatabaseLike> Lowering<'_, 'db, DB> {
    /// The set as one query: its arms joined by `UNION`, grown along its
    /// walks, and kept to the rows its selection keeps, projecting its
    /// columns, of the `declared` types, under `names`, or unnamed where
    /// `names` is empty.
    #[cfg_attr(feature = "std", recursive::recursive)]
    fn set(
        &mut self,
        set: &HelperSet<'db, DB>,
        declared: &[&DB::DataType],
        names: &[Ident],
    ) -> Result<Query, Error> {
        let tables = walked_tables(set);
        // A walk reads the arms' rows as its own column and names what it
        // keeps.
        let walked = set.selection().is_some()
            || !tables.is_empty()
            || set.arms().iter().any(|arm| matches!(arm, HelperArm::Walk(_)));
        let arm_names = if walked { &[] } else { names };
        let mut arms = Vec::new();
        let mut edges = Vec::new();
        let mut merged = vec![false; set.arms().len()];
        for (index, arm) in set.arms().iter().enumerate() {
            if merged[index] {
                continue;
            }
            if let Some(membership) = Membership::of(arm) {
                let mut columns = vec![membership.column];
                for (later, other) in set.arms().iter().enumerate().skip(index + 1) {
                    if let Some(other) = Membership::of(other)
                        && membership.reads_like(&other)
                    {
                        merged[later] = true;
                        if !columns.iter().any(|column| ptr::eq(*column, other.column)) {
                            columns.push(other.column);
                        }
                    }
                }
                if columns.len() > 1 {
                    let read = self.memberships(&membership, &columns, arm_names)?;
                    arms.push(numbering(read, &tables, [arm.keyed_table()], &[]));
                    continue;
                }
            }
            let read = match arm {
                HelperArm::Grant(grant) => self.grant(grant, declared, arm_names)?,
                HelperArm::Parent(parent) => self.parent(parent, arm_names)?,
                HelperArm::Called(called) => self.called(called, declared, arm_names)?,
                HelperArm::Setting(setting) => setting_rows(setting, arm_names),
                HelperArm::Walk(walk) => {
                    let ends = [Some(walk.tree()), Some(walk.start())];
                    let after_key = walk.key().len();
                    let columns = [numbered(NEXT, after_key), numbered(PREVIOUS, after_key)];
                    edges.push(numbering(self.edge(walk)?, &tables, ends, &columns));
                    continue;
                }
            };
            arms.push(numbering(read, &tables, [arm.keyed_table()], &[]));
        }
        let selection = match set.selection() {
            Some(selection) => {
                let mut kept = Vec::new();
                for arm in selection {
                    kept.push(self.grant(arm, &[], &[])?);
                }
                // A selection none of whose arms keeps a row keeps no value.
                let Some(kept) = union(kept, SetQuantifier::None) else {
                    return Ok(empty_set(names));
                };
                Some(kept)
            }
            None => None,
        };
        // A helper keeping no row for these arguments returns the empty set.
        let Some(arms) = union(arms, SetQuantifier::None) else { return Ok(empty_set(names)) };
        if !walked {
            return Ok(make_query(None, arms));
        }
        // A walk holds its key's columns, and a selection reselects one.
        let walked_key = set.arms().iter().find_map(|arm| {
            match arm {
                HelperArm::Walk(walk) => Some(walk.key().len()),
                _ => None,
            }
        });
        let arity = match (walked_key, set.kept_table()) {
            (Some(arity), _) => arity,
            (None, Some(kept)) => kept.primary_key_columns(self.schema)?.count(),
            (None, None) => 1,
        };
        let edges = union(edges, SetQuantifier::All);
        Ok(self.reached(arms, edges, selection, arity, !tables.is_empty(), names))
    }

    /// The name and arguments of a call to `function` with `arguments`.
    ///
    /// The call is written as PostgreSQL makes it from the body calling it,
    /// and the translation reads it through the helper function holding the
    /// called set.
    fn call(
        function: &<DB as DatabaseLike>::Function,
        arguments: &[Value],
    ) -> (ObjectName, Vec<FunctionArg>) {
        let target = function.target_name();
        let ident = written_ident;
        let mut name = Vec::new();
        if let Some(schema) = target.schema() {
            name.push(ObjectNamePart::Identifier(ident(schema, target.schema_is_quoted())));
        }
        name.push(ObjectNamePart::Identifier(ident(target.name(), target.name_is_quoted())));
        let arguments = arguments
            .iter()
            .map(|value| FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::value(value.clone()))))
            .collect();
        (ObjectName(name), arguments)
    }

    /// The set a call to `function` with `arguments` returns for a membership
    /// test, `SELECT f(...)` for a set of a scalar type and `SELECT * FROM
    /// f(...)` for rows of declared columns.
    fn called_set(&self, function: &<DB as DatabaseLike>::Function, arguments: &[Value]) -> Query {
        if function.returned_columns(self.schema).next().is_some() {
            return every_row(Self::called_relation(function, arguments, None));
        }
        let (name, arguments) = Self::call(function, arguments);
        let call = Expr::Function(Function {
            name,
            uses_odbc_syntax: false,
            keep: None,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: arguments,
                clauses: Vec::new(),
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: Vec::new(),
        });
        single_expr_query(call, Vec::new(), None)
    }

    /// The set `source` returns for a membership test, `set` holding its
    /// arms.
    fn source_set(
        &mut self,
        source: &SetSource<'db, DB>,
        set: &HelperSet<'db, DB>,
    ) -> Result<Query, Error> {
        match source {
            SetSource::Helper(call) => Ok(self.called_set(call.function(), call.arguments())),
            SetSource::Item(item) => {
                let name = self.item(item, set)?;
                Ok(every_row(plain_table_factor(ObjectName::from(vec![name]))))
            }
        }
    }

    /// The rows `source` returns as a `FROM` item named `called`, `set`
    /// holding its arms, under `columns`, which number the columns as an
    /// item's own are.
    fn source_relation(
        &mut self,
        source: &SetSource<'db, DB>,
        set: &HelperSet<'db, DB>,
        columns: &[Ident],
    ) -> Result<TableFactor, Error> {
        match source {
            SetSource::Helper(call) => {
                Ok(Self::called_relation(
                    call.function(),
                    call.arguments(),
                    Some((CALLED, columns)),
                ))
            }
            SetSource::Item(item) => {
                let name = self.item(item, set)?;
                Ok(aliased_table_factor(ObjectName::from(vec![name]), Some(Ident::new(CALLED))))
            }
        }
    }

    /// The name of the item of the query's `WITH` holding the rows of
    /// `item`, whose arms are `set`, written once with its columns numbered
    /// as a called arm reads them.
    fn item(&mut self, item: &BodyItem<'db, DB>, set: &HelperSet<'db, DB>) -> Result<Ident, Error> {
        let key = item_key(item);
        if let Some(held) = self.items.iter().find(|held| held.key() == key) {
            return Ok(held.cte.alias.name.clone());
        }
        let columns: Vec<Ident> = (0..item.columns().len()).map(called_column).collect();
        // An item this one reads is written ahead of it as it lowers, and an
        // item's arms return no list of labels.
        let query = self.set(set, &[], &columns)?;
        let name = self.fresh_name("item");
        self.items.push(LoweredItem {
            name: item.name().to_owned(),
            name_is_quoted: item.name_is_quoted(),
            cte: Cte {
                alias: TableAlias {
                    explicit: false,
                    name: name.clone(),
                    columns: columns
                        .into_iter()
                        .map(|name| TableAliasColumnDef { name, data_type: None })
                        .collect(),
                    at: None,
                },
                query: Box::new(query),
                from: None,
                materialized: None,
                closing_paren_token: AttachedToken::empty(),
            },
        });
        Ok(name)
    }

    /// `f(...) [AS <alias> (<columns>)]`, the rows a call to `function` with
    /// `arguments` returns as a `FROM` item.
    fn called_relation(
        function: &<DB as DatabaseLike>::Function,
        arguments: &[Value],
        alias: Option<(&str, &[Ident])>,
    ) -> TableFactor {
        let (name, arguments) = Self::call(function, arguments);
        TableFactor::Table {
            name,
            alias: alias.map(|(name, columns)| {
                TableAlias {
                    explicit: true,
                    name: Ident::new(name),
                    columns: columns
                        .iter()
                        .map(|column| TableAliasColumnDef { name: column.clone(), data_type: None })
                        .collect(),
                    at: None,
                }
            }),
            args: Some(TableFunctionArgs { args: arguments, settings: None }),
            with_hints: Vec::new(),
            version: None,
            with_ordinality: false,
            partitions: Vec::new(),
            json_path: None,
            sample: None,
            index_directives: Vec::new(),
            inheritance: None,
        }
    }

    /// `WITH [RECURSIVE] <walk> (node_0, ...) AS (<arms> [UNION <step>])
    /// SELECT node_0 [AS <name>], ... FROM <walk> [WHERE (node_0, ...) IN
    /// (<selection>)]`, a walk of a key of `arity` columns, one step adding the
    /// next row along every edge from a row the walk holds.
    ///
    /// Where `numbered_tables`, the column after the key holds the number of
    /// the key's table, and the query keeps the keys of table 0.
    ///
    /// The step joins the walk once, to the union of the edges, on every
    /// column, since both engines read a recursive reference in only one
    /// place.
    fn reached(
        &mut self,
        arms: SetExpr,
        edges: Option<SetExpr>,
        selection: Option<SetExpr>,
        arity: usize,
        numbered_tables: bool,
        names: &[Ident],
    ) -> Query {
        let held_columns = arity + usize::from(numbered_tables);
        let walk = self.fresh_name("walk");
        let recursive = edges.is_some();
        let body = match edges {
            Some(edges) => {
                let reached = (0..held_columns).map(|position| {
                    equals(
                        qualified(EDGE, numbered(PREVIOUS, position)),
                        qualified(&walk.value, numbered(NODE, position)),
                    )
                });
                let step = make_simple_select(
                    (0..held_columns)
                        .map(|position| {
                            SelectItem::UnnamedExpr(qualified(EDGE, numbered(NEXT, position)))
                        })
                        .collect(),
                    vec![TableWithJoins {
                        relation: plain_table_factor(ObjectName::from(vec![walk.clone()])),
                        joins: vec![Join {
                            relation: TableFactor::Derived {
                                lateral: false,
                                subquery: Box::new(make_query(None, edges)),
                                alias: Some(alias(EDGE)),
                                sample: None,
                            },
                            global: false,
                            join_operator: JoinOperator::Join(
                                conjunction(reached)
                                    .map_or(JoinConstraint::None, JoinConstraint::On),
                            ),
                        }],
                    }],
                    None,
                );
                set_operation(arms, SetExpr::Select(Box::new(step)), SetQuantifier::None)
            }
            None => arms,
        };
        let cte = Cte {
            alias: TableAlias {
                explicit: false,
                name: walk.clone(),
                columns: (0..held_columns)
                    .map(|position| {
                        TableAliasColumnDef { name: numbered(NODE, position), data_type: None }
                    })
                    .collect(),
                at: None,
            },
            query: Box::new(make_query(None, body)),
            from: None,
            materialized: None,
            closing_paren_token: AttachedToken::empty(),
        };
        let nodes = || (0..arity).map(|position| Expr::Identifier(numbered(NODE, position)));
        let selected = selection
            .map(|selection| in_query(row(nodes().collect()), make_query(None, selection)));
        let of_kept_table = numbered_tables
            .then(|| equals(Expr::Identifier(numbered(NODE, arity)), number_literal("0")));
        let kept = conjunction(selected.into_iter().chain(of_kept_table));
        let with = With { with_token: AttachedToken::empty(), recursive, cte_tables: vec![cte] };
        let walked = make_simple_select(
            projection(nodes(), names),
            from_relation(plain_table_factor(ObjectName::from(vec![walk]))),
            kept,
        );
        make_query(Some(with), SetExpr::Select(Box::new(walked)))
    }

    /// `<stem>_<n>` for the next `n` naming no table, so it reaches no
    /// backing table either.
    fn fresh_name(&mut self, stem: &str) -> Ident {
        loop {
            let name = format!("{stem}_{}", self.named);
            self.named += 1;
            if !self.schema.tables().any(|table| table.table_name() == name) {
                return Ident::new(name);
            }
        }
    }

    /// The edges of one walk, `SELECT <next> AS next_0, ..., <previous> AS
    /// previous_0, ... FROM <table> [JOIN <tree> AS added ON <key>] [WHERE
    /// <conditions>]`, each from the row the walk holds to the row it adds by
    /// every column of the key, kept to the rows the walk's term follows.
    fn edge(&mut self, walk: &WalkArm<'db, DB>) -> Result<SetExpr, Error> {
        self.read.push(walk.table());
        let (next, previous) = match walk.direction() {
            WalkDirection::Down => (walk.child(), walk.parent()),
            WalkDirection::Up => (walk.parent(), walk.child()),
        };
        let mut conditions: Vec<Expr> = restrictions(walk.restrictions(), table_column(ARM))
            .chain(time_bounds(ARM, walk.time_bounds()))
            .chain(walk.request_conditions().iter().map(|held| held.condition().clone()))
            .collect();
        for test in walk.table_tests() {
            conditions.push(self.table_test(test));
        }
        conditions.extend(self.set_conditions(ARM, walk.exclusions(), walk.caps())?);
        let mut joins = Vec::new();
        if let Some(added) = walk.added_row() {
            self.read.push(walk.tree());
            let key = walk.key().iter().zip(next).map(|(key, next)| {
                equals(
                    qualified(ADDED, declared_column_ident(*key)),
                    qualified(ARM, declared_column_ident(*next)),
                )
            });
            joins.push(Join {
                relation: aliased_table(walk.tree(), ADDED),
                global: false,
                join_operator: JoinOperator::Join(
                    conjunction(key).map_or(JoinConstraint::None, JoinConstraint::On),
                ),
            });
            conditions.extend(restrictions(added.restrictions(), table_column(ADDED)));
            conditions.extend(time_bounds(ADDED, added.time_bounds()));
            conditions.extend(self.set_conditions(ADDED, added.exclusions(), added.caps())?);
        }
        Ok(SetExpr::Select(Box::new(make_simple_select(
            numbered_columns(next, NEXT).chain(numbered_columns(previous, PREVIOUS)).collect(),
            vec![TableWithJoins { relation: aliased_table(walk.table(), ARM), joins }],
            conjunction(conditions),
        ))))
    }

    /// What `exclusions` and then `caps` set on the row `relation` names.
    fn set_conditions(
        &mut self,
        relation: &str,
        exclusions: &[ExcludedSet<'db, DB, &'db <DB as DatabaseLike>::Column>],
        caps: &[RowCap<'db, DB, CapOperand<'db, DB>>],
    ) -> Result<Vec<Expr>, Error> {
        let mut conditions = Vec::with_capacity(exclusions.len() + caps.len());
        for exclusion in exclusions {
            conditions.push(self.exclusion(exclusion, table_column(relation))?);
        }
        for cap in caps {
            conditions.push(self.cap(cap, cap_operand(relation))?);
        }
        Ok(conditions)
    }

    /// `SELECT <key> FROM <table> WHERE <column> IN (<parents>) [AND
    /// <conditions>]`.
    fn parent(&mut self, parent: &ParentArm<'db, DB>, names: &[Ident]) -> Result<SetExpr, Error> {
        self.read.push(parent.table());
        let parents = self.source_set(parent.source(), parent.set())?;
        let mut conditions =
            vec![in_query(qualified(ARM, declared_column_ident(parent.column())), parents)];
        conditions.extend(restrictions(parent.restrictions(), table_column(ARM)));
        conditions.extend(time_bounds(ARM, parent.time_bounds()));
        conditions.extend(parent.request_conditions().iter().map(|held| held.condition().clone()));
        for test in parent.table_tests() {
            conditions.push(self.table_test(test));
        }
        conditions.extend(self.set_conditions(ARM, parent.exclusions(), parent.caps())?);
        Ok(SetExpr::Select(Box::new(make_simple_select(
            projection([qualified(ARM, declared_column_ident(parent.key()))], names),
            from_relation(aliased_table(parent.table(), ARM)),
            conjunction(conditions),
        ))))
    }

    /// The arms reading `membership`'s set through each of `columns` as one.
    ///
    /// ```sql
    /// SELECT DISTINCT <key> FROM f(...) AS called (column_0)
    /// CROSS JOIN <table> WHERE called.column_0 IN (<columns>)
    /// ```
    ///
    /// SQLite runs a called helper's function at each place a query reads
    /// it, so the `CROSS JOIN` reads the set ahead of the table and calls the
    /// function once for every column.
    fn memberships(
        &mut self,
        membership: &Membership<'_, 'db, DB>,
        columns: &[&'db <DB as DatabaseLike>::Column],
        names: &[Ident],
    ) -> Result<SetExpr, Error> {
        self.read.push(membership.table);
        let relation =
            self.source_relation(membership.source, membership.set, &[called_column(0)])?;
        let mut select = make_simple_select(
            projection([qualified(ARM, declared_column_ident(membership.key))], names),
            vec![TableWithJoins {
                relation,
                joins: vec![Join {
                    relation: aliased_table(membership.table, ARM),
                    global: false,
                    join_operator: JoinOperator::CrossJoin(JoinConstraint::None),
                }],
            }],
            Some(Expr::In {
                expr: Box::new(qualified(CALLED, called_column(0))),
                target: InTarget::List(
                    columns
                        .iter()
                        .map(|column| qualified(ARM, declared_column_ident(column)))
                        .collect(),
                ),
                negated: false,
                global: false,
            }),
        );
        select.distinct = Some(Distinct::Distinct);
        Ok(SetExpr::Select(Box::new(select)))
    }

    /// `SELECT <returned> FROM f(...) AS called (<columns>) [CROSS JOIN
    /// <labels>]... [WHERE <conditions>]`, the rows the called helper or
    /// item returns under positional column names, kept to the ones every
    /// condition the arm holds keeps.
    fn called(
        &mut self,
        called: &CalledArm<'db, DB>,
        declared: &[&DB::DataType],
        names: &[Ident],
    ) -> Result<SetExpr, Error> {
        let arity = match called.source() {
            // A helper returning `SETOF` a scalar type declares no column.
            SetSource::Helper(call) => call.function().returned_columns(self.schema).count().max(1),
            SetSource::Item(item) => item.columns().len(),
        };
        let columns: Vec<Ident> = (0..arity).map(called_column).collect();
        let relation = self.source_relation(called.source(), called.set(), &columns)?;
        let mut conditions: Vec<Expr> =
            called.request_conditions().iter().map(|held| held.condition().clone()).collect();
        for test in called.table_tests() {
            conditions.push(self.table_test(test));
        }
        conditions.extend(restrictions(called.restrictions(), |position| {
            set_column(SetColumn::Set(position))
        }));
        for (index, joined) in called.joined_rows().iter().enumerate() {
            conditions.push(self.semi_join(index, joined));
        }
        for cap in called.caps() {
            conditions.push(self.cap(cap, set_cap_operand)?);
        }
        for anti_join in called.anti_joins() {
            conditions.push(self.anti_join(anti_join, set_column));
        }
        for exclusion in called.exclusions() {
            conditions.push(self.exclusion(exclusion, set_column)?);
        }
        let (returned, labels) =
            returned_values(called.returned(), declared, self.schema, |position| {
                set_column(SetColumn::Set(*position))
            });
        Ok(SetExpr::Select(Box::new(make_simple_select(
            projection(returned, names),
            vec![TableWithJoins { relation, joins: labels }],
            conjunction(conditions),
        ))))
    }

    /// `SELECT <returned> FROM <table> [JOIN <joined table> ON <key>]...
    /// [CROSS JOIN <labels>]... WHERE <conditions>`, every condition the arm
    /// holds written out, so the arm keeps no row its helper does not return.
    fn grant(
        &mut self,
        grant: &GrantArm<'db, DB>,
        declared: &[&DB::DataType],
        names: &[Ident],
    ) -> Result<SetExpr, Error> {
        self.read.push(grant.table());
        let mut conditions = Vec::new();
        let mut joins = Vec::new();
        for (index, joined) in grant.joined_rows().iter().enumerate() {
            let name = joined_alias(index);
            self.read.push(joined.table());
            let key = joined.columns().iter().map(|(host, referenced)| {
                equals(
                    qualified(&name, declared_column_ident(referenced)),
                    qualified(ARM, declared_column_ident(host)),
                )
            });
            joins.push(Join {
                relation: aliased_table(joined.table(), &name),
                global: false,
                join_operator: JoinOperator::Join(
                    conjunction(key).map_or(JoinConstraint::None, JoinConstraint::On),
                ),
            });
            conditions.extend(restrictions(joined.restrictions(), table_column(&name)));
            conditions.extend(time_bounds(&name, joined.time_bounds()));
        }
        match grant.granted_to() {
            GrantedTo::Request(comparisons) => {
                conditions.extend(comparisons.iter().map(|comparison| request(ARM, comparison)));
            }
            GrantedTo::Set(grantees) => {
                let set = self.source_set(grantees.source(), grantees.set())?;
                conditions
                    .push(in_query(qualified(ARM, declared_column_ident(grantees.column())), set));
            }
            GrantedTo::Anyone => {}
        }
        if let Some(gate) = grant.gate() {
            conditions.extend(self.gate(gate)?);
        }
        conditions.extend(grant.unset_settings().iter().map(|setting| unset(setting, self.schema)));
        conditions.extend(grant.set_settings().iter().map(|setting| carried(setting, self.schema)));
        conditions.extend(grant.request_conditions().iter().map(|held| held.condition().clone()));
        for test in grant.table_tests() {
            conditions.push(self.table_test(test));
        }
        conditions.extend(restrictions(grant.restrictions(), table_column(ARM)));
        conditions.extend(time_bounds(ARM, grant.time_bounds()));
        for cap in grant.caps() {
            conditions.push(self.cap(cap, cap_operand(ARM))?);
        }
        for anti_join in grant.anti_joins() {
            conditions.push(self.anti_join(anti_join, table_column(ARM)));
        }
        for exclusion in grant.exclusions() {
            conditions.push(self.exclusion(exclusion, table_column(ARM))?);
        }
        let (returned, labels) =
            returned_values(grant.returned(), declared, self.schema, |column| {
                qualified(ARM, declared_column_ident(column))
            });
        joins.extend(labels);
        Ok(SetExpr::Select(Box::new(make_simple_select(
            projection(returned, names),
            vec![TableWithJoins { relation: aliased_table(grant.table(), ARM), joins }],
            conjunction(conditions),
        ))))
    }

    /// `<setting> IS NOT NULL` and `<setting> <> <value>` for each excluded
    /// value.
    fn gate(&self, gate: &CallerGate<'db>) -> Result<Vec<Expr>, Error> {
        let setting = gate.setting();
        let read = setting_read(setting.name(), gate.raises_when_unset(), gate.excludes_unset());
        let (tested, compared) = if gate.compares_in_declared_type() {
            let SettingContent::Value(SettingValue::Caller(declared)) = setting.content() else {
                return Err(Error::forward_refusal(format!(
                    "{}() gates on {}, which the deployment declares as no caller.",
                    self.helper,
                    setting.name()
                )));
            };
            let read = cast(read, declared.clone());
            (read.clone(), read)
        } else {
            let tested =
                tested_read(setting, gate.raises_when_unset(), gate.excludes_unset(), self.schema);
            (tested, read)
        };
        let mut conditions = vec![is_not_null(tested)];
        conditions.extend(gate.excluded().iter().map(|value| {
            Expr::BinaryOp {
                left: Box::new(compared.clone()),
                op: BinaryOperator::NotEq,
                right: Box::new(Expr::Value(value.clone().into())),
            }
        }));
        Ok(conditions)
    }

    /// `[<setting> IS NULL OR] (<operands>) IN (<set>)`, `operand` writing
    /// each operand.
    fn cap<O>(
        &mut self,
        cap: &RowCap<'db, DB, O>,
        operand: impl Fn(&O) -> Expr,
    ) -> Result<Expr, Error> {
        let row = row(cap.operands().iter().map(operand).collect());
        // `SELECT NULL WHERE false` has one column, so a row cap cannot compare
        // with it.
        let capped = if cap.set().arms().is_empty() {
            Expr::Value(Value::Boolean(false).into())
        } else {
            in_query(row, self.source_set(cap.source(), cap.set())?)
        };
        Ok(match cap.lift() {
            Some(lift) => {
                Expr::Nested(Box::new(Expr::BinaryOp {
                    left: Box::new(unset(lift, self.schema)),
                    op: BinaryOperator::Or,
                    right: Box::new(capped),
                }))
            }
            None => capped,
        })
    }

    /// `NOT EXISTS (SELECT 1 FROM <table> WHERE <correlations> AND
    /// <conditions>)`, `arm_column` writing a column of the arm's row.
    fn anti_join<C: Copy>(
        &mut self,
        anti_join: &AntiJoin<'db, DB, C>,
        arm_column: impl Fn(C) -> Expr,
    ) -> Expr {
        self.read.push(anti_join.table());
        let correlations = anti_join.correlations().iter().map(|correlation| {
            equals(
                qualified(BLOCKING, declared_column_ident(correlation.blocking_column())),
                arm_column(correlation.arm_column()),
            )
        });
        let conditions = correlations
            .chain(restrictions(anti_join.restrictions(), table_column(BLOCKING)))
            .chain(time_bounds(BLOCKING, anti_join.time_bounds()));
        exists(anti_join.table(), BLOCKING, conditions, true)
    }

    /// `EXISTS (SELECT 1 FROM <table> WHERE <correlations> [AND
    /// <conditions>])`, the row a called arm joins at `index` in its joined
    /// rows.
    fn semi_join(&mut self, index: usize, joined: &JoinedRow<'db, DB, SetColumn>) -> Expr {
        self.read.push(joined.table());
        let name = joined_alias(index);
        let correlations = joined.columns().iter().map(|(column, referenced)| {
            equals(qualified(&name, declared_column_ident(referenced)), set_column(*column))
        });
        let conditions = correlations
            .chain(restrictions(joined.restrictions(), table_column(&name)))
            .chain(time_bounds(&name, joined.time_bounds()));
        exists(joined.table(), &name, conditions, false)
    }

    /// `[NOT] EXISTS (SELECT 1 FROM <table> [WHERE <conditions>])`.
    fn table_test(&mut self, test: &TableTest<'db, DB>) -> Expr {
        self.read.push(test.table());
        let conditions = test
            .comparisons()
            .iter()
            .map(|comparison| request(TESTED, comparison))
            .chain(restrictions(test.restrictions(), table_column(TESTED)))
            .chain(time_bounds(TESTED, test.time_bounds()));
        exists(test.table(), TESTED, conditions, !test.exists())
    }

    /// `<columns> NOT IN (<set>)`, `column` writing a column of the arm's
    /// row, which is `NULL`, dropping the row, where a column holds `NULL`
    /// and the set a row matching the others, or the set holds a row with
    /// `NULL` matching the row's other values but no row holding them all,
    /// as PostgreSQL's exclusion is.
    fn exclusion<C: Copy>(
        &mut self,
        exclusion: &ExcludedSet<'db, DB, C>,
        column: impl Fn(C) -> Expr,
    ) -> Result<Expr, Error> {
        let excluded = self.source_set(exclusion.source(), exclusion.set())?;
        let columns = exclusion.columns().iter().map(|held| column(*held)).collect();
        Ok(not_in_query(row(columns), excluded))
    }
}

/// An operand of a cap on the table row `relation` names, a column of it or
/// of a row it joins, or a value.
fn cap_operand<DB: sql_traits::traits::DatabaseLike>(
    relation: &str,
) -> impl Fn(&CapOperand<'_, DB>) -> Expr + '_ {
    move |operand| {
        match operand {
            CapOperand::Column(column) => qualified(relation, declared_column_ident(*column)),
            CapOperand::Joined { row, column } => {
                qualified(&joined_alias(*row), declared_column_ident(column))
            }
            CapOperand::Value(value) => Expr::Value(value.clone().into()),
        }
    }
}

/// The tables of the keys `set` walks, the one whose keys it returns first,
/// or none where the keys are all of that one.
///
/// Keys of two tables may be equal, so a walk over several holds the number
/// of each key's table, its place here.
fn walked_tables<'db, DB: sql_traits::traits::DatabaseLike>(
    set: &HelperSet<'db, DB>,
) -> Vec<Option<&'db DB::Table>> {
    let Some(kept) = set.kept_table() else { return Vec::new() };
    let mut tables = vec![Some(kept)];
    for arm in set.arms() {
        let start = match arm {
            HelperArm::Walk(walk) => Some(walk.start()),
            _ => arm.keyed_table(),
        };
        for table in [arm.keyed_table(), start] {
            if !tables.iter().any(|held| same_table(*held, table)) {
                tables.push(table);
            }
        }
    }
    if tables.len() == 1 {
        tables.clear();
    }
    tables
}

fn same_table<T>(left: Option<&T>, right: Option<&T>) -> bool {
    left.map(ptr::from_ref) == right.map(ptr::from_ref)
}

/// `select` also returning, under `names`, the number each of `keyed` has
/// among `tables`, or as it is where the walk numbers no table.
fn numbering<T, const N: usize>(
    mut select: SetExpr,
    tables: &[Option<&T>],
    keyed: [Option<&T>; N],
    names: &[Ident],
) -> SetExpr {
    if let SetExpr::Select(select) = &mut select {
        let numbers = keyed.into_iter().filter_map(|table| {
            let number = tables.iter().position(|held| same_table(*held, table))?;
            Some(number_literal(&number.to_string()))
        });
        select.projection.extend(projection(numbers, names));
    }
    select
}

/// An operand of a cap on a row of a called arm's set, a column or a label
/// of the row, or a value.
fn set_cap_operand(operand: &SetCapOperand) -> Expr {
    match operand {
        SetCapOperand::Column(column) => set_column(*column),
        SetCapOperand::Value(value) => Expr::Value(value.clone().into()),
    }
}

/// `called.column_<position>` for a column of a called arm's set, and
/// `labels_<position>.label` for the label its row is taken with.
fn set_column(column: SetColumn) -> Expr {
    match column {
        SetColumn::Set(position) => qualified(CALLED, called_column(position)),
        SetColumn::Labels(position) => qualified(&labels_alias(position), Ident::new(LABEL)),
    }
}

/// `<relation>.<column>`, written for a column of the table row `relation`
/// names.
fn table_column<C: sql_traits::traits::ColumnLike>(relation: &str) -> impl Fn(&C) -> Expr + '_ {
    move |column| qualified(relation, declared_column_ident(column))
}

/// `[NOT] EXISTS (SELECT 1 FROM <table> AS <name> [WHERE <conditions>])`.
fn exists<T: TableLike>(
    table: &T,
    name: &str,
    conditions: impl IntoIterator<Item = Expr>,
    negated: bool,
) -> Expr {
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            number_literal("1"),
            from_relation(aliased_table(table, name)),
            conjunction(conditions),
        )),
        negated,
    }
}

/// An arm returning the key of each row of its table whose column holds a
/// value of another set, and keeping rows on nothing else.
struct Membership<'a, 'db, DB: sql_traits::traits::DatabaseLike> {
    table: &'db DB::Table,
    key: &'db <DB as DatabaseLike>::Column,
    column: &'db <DB as DatabaseLike>::Column,
    source: &'a SetSource<'db, DB>,
    /// The arms of the set `source` returns.
    set: &'a HelperSet<'db, DB>,
}

impl<'a, 'db, DB: sql_traits::traits::DatabaseLike> Membership<'a, 'db, DB> {
    /// `arm` as a membership, a parent arm keeping rows on nothing else or a
    /// grant arm whose one condition is its grantee set or a cap on one of
    /// its columns, or `None` for any other arm.
    fn of(arm: &'a HelperArm<'db, DB>) -> Option<Self> {
        match arm {
            HelperArm::Parent(parent) => {
                let unconditioned = parent.restrictions().is_empty()
                    && parent.time_bounds().is_empty()
                    && parent.exclusions().is_empty()
                    && parent.caps().is_empty()
                    && parent.request_conditions().is_empty()
                    && parent.table_tests().is_empty();
                unconditioned.then(|| {
                    Self {
                        table: parent.table(),
                        key: parent.key(),
                        column: parent.column(),
                        source: parent.source(),
                        set: parent.set(),
                    }
                })
            }
            HelperArm::Grant(grant) => {
                let [Returned::Read(key)] = grant.returned() else { return None };
                let unconditioned = grant.joined_rows().is_empty()
                    && grant.gate().is_none()
                    && grant.unset_settings().is_empty()
                    && grant.set_settings().is_empty()
                    && grant.request_conditions().is_empty()
                    && grant.restrictions().is_empty()
                    && grant.time_bounds().is_empty()
                    && grant.anti_joins().is_empty()
                    && grant.table_tests().is_empty()
                    && grant.exclusions().is_empty();
                if !unconditioned {
                    return None;
                }
                let (column, source, set) = match (grant.granted_to(), grant.caps()) {
                    (GrantedTo::Set(grantees), []) => {
                        (grantees.column(), grantees.source(), grantees.set())
                    }
                    (GrantedTo::Anyone, [cap]) => {
                        let ([CapOperand::Column(column)], None) = (cap.operands(), cap.lift())
                        else {
                            return None;
                        };
                        (*column, cap.source(), cap.set())
                    }
                    _ => return None,
                };
                Some(Self { table: grant.table(), key, column, source, set })
            }
            HelperArm::Called(_) | HelperArm::Walk(_) | HelperArm::Setting(_) => None,
        }
    }

    /// Whether `other` returns the key `self` returns from the same set, so
    /// the two differ at most in the column they compare.
    fn reads_like(&self, other: &Self) -> bool {
        ptr::eq(self.table, other.table)
            && ptr::eq(self.key, other.key)
            && match (self.source, other.source) {
                (SetSource::Helper(left), SetSource::Helper(right)) => {
                    call_key(left) == call_key(right)
                }
                (SetSource::Item(left), SetSource::Item(right)) => {
                    item_key(left) == item_key(right)
                }
                _ => false,
            }
    }
}

impl LoweredItem {
    /// What tells the item apart, as [`item_key`] reads it.
    fn key(&self) -> (&str, bool) {
        (&self.name, self.name_is_quoted)
    }
}

/// The address of the helper `call` calls and the arguments it passes.
fn call_key<'c, DB: sql_traits::traits::DatabaseLike>(
    call: &'c sql_traits::structs::HelperCall<'_, DB>,
) -> (usize, &'c [Value]) {
    (address(call.function()), call.arguments())
}

/// The name of `item`, which tells it apart in the one body a query lowers.
fn item_key<'i, DB: sql_traits::traits::DatabaseLike>(
    item: &'i BodyItem<'_, DB>,
) -> (&'i str, bool) {
    (item.name(), item.name_is_quoted())
}

/// The alias of the row an arm joins at `row` in its joined rows.
fn joined_alias(row: usize) -> String {
    format!("joined_{row}")
}

/// The alias of the list of labels an arm returns at `position`.
fn labels_alias(position: usize) -> String {
    format!("labels_{position}")
}

/// The name a called arm reads the column of its helper's rows at `position`
/// under.
fn called_column(position: usize) -> Ident {
    numbered("column", position)
}

/// `<name>_<position>`, the column at `position` of a list of columns named
/// `name`.
fn numbered(name: &str, position: usize) -> Ident {
    Ident::new(format!("{name}_{position}"))
}

/// `arm.<column> AS <name>_<position>` for the column at each position of
/// `columns`.
fn numbered_columns<'c, C: sql_traits::traits::ColumnLike>(
    columns: &'c [&C],
    name: &'c str,
) -> impl Iterator<Item = SelectItem> + 'c {
    columns.iter().enumerate().map(move |(position, column)| {
        SelectItem::ExprWithAlias {
            expr: qualified(ARM, declared_column_ident(*column)),
            alias: numbered(name, position),
        }
    })
}

/// `SELECT * FROM <relation>`.
fn every_row(relation: TableFactor) -> Query {
    make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            vec![SelectItem::Wildcard(WildcardAdditionalOptions::default())],
            from_relation(relation),
            None,
        ))),
    )
}

/// `values` as one row, the value itself for one value.
fn row(mut values: Vec<Expr>) -> Expr {
    match values.len() {
        1 => values.remove(0),
        _ => Expr::Tuple(values),
    }
}

/// The values an arm returning `returned` in columns of the `declared` types
/// projects, `read` writing a value read off the arm's row, and the lists of
/// labels it joins, one per position returning labels. `helper_set` answers
/// a list of labels only in the arms of a helper it answers, whose type at
/// that position `declared` holds.
fn returned_values<S, T: sql_traits::traits::DataTypeLike>(
    returned: &[Returned<S>],
    declared: &[&T],
    schema: &T::DB,
    read: impl Fn(&S) -> Expr,
) -> (Vec<Expr>, Vec<Join>) {
    let mut lists = Vec::new();
    let values = returned
        .iter()
        .enumerate()
        .map(|(position, returned)| {
            match returned {
                Returned::Read(value) => read(value),
                Returned::Labels(labels) => {
                    let name = labels_alias(position);
                    lists.push(label_list(labels, declared[position], &name, schema));
                    qualified(&name, Ident::new(LABEL))
                }
            }
        })
        .collect();
    (values, lists)
}

/// `values` as a projection, each under the name at its position in `names`
/// and unnamed past the last name.
fn projection(values: impl IntoIterator<Item = Expr>, names: &[Ident]) -> Vec<SelectItem> {
    let mut names = names.iter();
    values
        .into_iter()
        .map(|expr| {
            match names.next() {
                Some(name) => SelectItem::ExprWithAlias { expr, alias: name.clone() },
                None => SelectItem::UnnamedExpr(expr),
            }
        })
        .collect()
}

/// `CROSS JOIN (SELECT <label>::<type> AS label [UNION ALL SELECT
/// <label>::<type> AS label]...) AS <name>`, which pairs every row of the arm
/// with each label, and with none for no label, each label of the type
/// `declared` names, so a condition compares it as PostgreSQL does.
fn label_list<T: sql_traits::traits::DataTypeLike>(
    labels: &[Value],
    declared: &T,
    name: &str,
    schema: &T::DB,
) -> Join {
    let column = [Ident::new(LABEL)];
    let rows = labels.iter().map(|label| {
        let label = cast(Expr::Value(label.clone().into()), declared.spelled(schema).into_owned());
        SetExpr::Select(Box::new(make_simple_select(
            projection([label], &column),
            Vec::new(),
            None,
        )))
    });
    let body =
        union(rows.collect(), SetQuantifier::All).unwrap_or_else(|| *empty_set(&column).body);
    Join {
        relation: TableFactor::Derived {
            lateral: false,
            subquery: Box::new(make_query(None, body)),
            alias: Some(alias(name)),
            sample: None,
        },
        global: false,
        join_operator: JoinOperator::CrossJoin(JoinConstraint::None),
    }
}

/// `SELECT NULL [AS <name>]... WHERE false`, the set holding no row, with a
/// column per name, or one unnamed column for no name.
fn empty_set(names: &[Ident]) -> Query {
    let nulls = (0..names.len().max(1)).map(|_| Expr::Value(Value::Null.into()));
    make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            projection(nulls, names),
            Vec::new(),
            Some(Expr::Value(Value::Boolean(false).into())),
        ))),
    )
}

/// The bodies joined left to right by `UNION` under `quantifier`, `None`
/// for no body.
fn union(bodies: Vec<SetExpr>, quantifier: SetQuantifier) -> Option<SetExpr> {
    bodies.into_iter().reduce(|left, right| set_operation(left, right, quantifier))
}

fn set_operation(left: SetExpr, right: SetExpr, set_quantifier: SetQuantifier) -> SetExpr {
    SetExpr::SetOperation {
        op: SetOperator::Union,
        set_quantifier,
        left: Box::new(left),
        right: Box::new(right),
    }
}

/// What each column has to hold, `column` writing the column restricted.
fn restrictions<'r, C: Copy + 'r>(
    restrictions: &'r [Restriction<C>],
    column: impl Fn(C) -> Expr + 'r,
) -> impl Iterator<Item = Expr> + 'r {
    restrictions.iter().map(move |restriction| {
        let column = column(restriction.column());
        match restriction {
            Restriction::In(set) => {
                Expr::In {
                    expr: Box::new(column),
                    target: InTarget::List(
                        set.values()
                            .iter()
                            .map(|value| Expr::Value(ValueWithSpan::from(value.clone())))
                            .collect(),
                    ),
                    negated: false,
                    global: false,
                }
            }
            Restriction::Null(_) => is_null(column),
            Restriction::NotNull(_) => is_not_null(column),
        }
    })
}

/// `(<column> <comparison> now() [OR <column> IS NULL])` for each bound,
/// `relation` naming the row read.
fn time_bounds<'r, DB: sql_traits::traits::DatabaseLike>(
    relation: &'r str,
    bounds: &'r [TimeBound<'_, DB>],
) -> impl Iterator<Item = Expr> + 'r {
    bounds.iter().map(move |bound| {
        let column = qualified(relation, declared_column_ident(bound.column()));
        let operator = match bound.comparison() {
            TimeComparison::Later => BinaryOperator::Gt,
            TimeComparison::LaterOrEqual => BinaryOperator::GtEq,
            TimeComparison::Earlier => BinaryOperator::Lt,
            TimeComparison::EarlierOrEqual => BinaryOperator::LtEq,
        };
        let compared = Expr::BinaryOp {
            left: Box::new(column.clone()),
            op: operator,
            right: Box::new(simple_function_expr("now", Vec::new(), None)),
        };
        if !bound.keeps_null() {
            return compared;
        }
        Expr::Nested(Box::new(Expr::BinaryOp {
            left: Box::new(compared),
            op: BinaryOperator::Or,
            right: Box::new(is_null(column)),
        }))
    })
}

/// The columns of the row `relation` names compared with the value, the set
/// or the set of rows the request carries, read as the body reads it.
fn request<DB: sql_traits::traits::DatabaseLike>(
    relation: &str,
    comparison: &SettingComparison<'_, DB>,
) -> Expr {
    let name = comparison.setting().name();
    let read = |empty_is_null| setting_read(name, comparison.raises_when_unset(), empty_is_null);
    let row_column = |column| qualified(relation, declared_column_ident(column));
    match comparison.operands() {
        ComparisonOperands::Caller { column, identity: declared }
        | ComparisonOperands::Principal { column, identity: declared, .. }
        | ComparisonOperands::Scalar { column, data_type: declared } => {
            let mut value = read(comparison.excludes_unset());
            if let Some(normalization) = comparison.normalization() {
                let function = match normalization {
                    RequestNormalization::Lower => "lower",
                };
                value = simple_function_expr(function, vec![value], None);
            }
            equals(row_column(column), cast(value, (*declared).clone()))
        }
        ComparisonOperands::Set { column, element, packing: SetPacking::Delimited(delimiter) } => {
            // `string_to_array` unpacks `''` to no element, so the read needs
            // no `NULLIF`.
            Expr::AnyOp {
                left: Box::new(row_column(column)),
                compare_op: BinaryOperator::Eq,
                right: Box::new(cast(split(read(false), delimiter), array_of(element))),
                is_some: false,
            }
        }
        ComparisonOperands::Set { column, element, packing: SetPacking::JsonArray } => {
            let elements = simple_function_expr(
                "jsonb_array_elements_text",
                vec![cast(read(comparison.excludes_unset()), DataType::JSONB)],
                None,
            );
            in_query(
                row_column(column),
                single_expr_query(cast(elements, (*element).clone()), Vec::new(), None),
            )
        }
        ComparisonOperands::RowSet { columns } => {
            let rows = request_records(
                read(comparison.excludes_unset()),
                columns.iter().map(|(_, declared)| *declared),
            );
            let projection = columns
                .iter()
                .map(|(_, declared)| {
                    SelectItem::UnnamedExpr(qualified(REQUEST_ROWS, field(&declared.name)))
                })
                .collect();
            let select = make_simple_select(projection, from_relation(rows), None);
            in_query(
                row(columns.iter().map(|(column, _)| row_column(column)).collect()),
                make_query(None, SetExpr::Select(Box::new(select))),
            )
        }
    }
}

/// `SELECT <returned> FROM <unpacked> AS request_rows (...)`, every element
/// or every row of the set the request carries, read as the body reads it,
/// projected under `names`.
fn setting_rows(arm: &SettingArm<'_>, names: &[Ident]) -> SetExpr {
    let read =
        |empty_is_null| setting_read(arm.setting().name(), arm.raises_when_unset(), empty_is_null);
    let elements = || {
        TableAlias {
            explicit: true,
            name: Ident::new(REQUEST_ROWS),
            columns: vec![TableAliasColumnDef { name: Ident::new(VALUE), data_type: None }],
            at: None,
        }
    };
    let element = || qualified(REQUEST_ROWS, Ident::new(VALUE));
    let (rows, returned) = match arm.returned() {
        SettingRows::Set { element: data_type, packing: SetPacking::Delimited(delimiter) } => {
            // `string_to_array` unpacks `''` to no element, so the read needs
            // no `NULLIF`.
            let rows = TableFactor::UNNEST {
                alias: Some(elements()),
                array_exprs: vec![cast(split(read(false), delimiter), array_of(data_type))],
                with_offset: false,
                with_offset_alias: None,
                with_ordinality: false,
            };
            (rows, vec![element()])
        }
        SettingRows::Set { element: data_type, packing: SetPacking::JsonArray } => {
            let rows = table_function_factor(
                "jsonb_array_elements_text",
                vec![cast(read(arm.excludes_unset()), DataType::JSONB)],
                Some(elements()),
                false,
            );
            (rows, vec![cast(element(), (*data_type).clone())])
        }
        SettingRows::RowSet { fields } => {
            let rows = request_records(read(arm.excludes_unset()), fields.iter().copied());
            let returned =
                fields.iter().map(|declared| qualified(REQUEST_ROWS, field(&declared.name)));
            (rows, returned.collect())
        }
    };
    SetExpr::Select(Box::new(make_simple_select(
        projection(returned, names),
        from_relation(rows),
        None,
    )))
}

/// `jsonb_to_recordset(<read>::jsonb) AS request_rows ("<field>" <type>,
/// ...)`, the rows of a set of rows the request carries, defining `fields`.
fn request_records<'f>(read: Expr, fields: impl Iterator<Item = &'f RowField>) -> TableFactor {
    let definitions = fields
        .map(|declared| {
            TableAliasColumnDef {
                name: field(&declared.name),
                data_type: Some(declared.data_type.clone()),
            }
        })
        .collect();
    table_function_factor(
        "jsonb_to_recordset",
        vec![cast(read, DataType::JSONB)],
        Some(TableAlias {
            explicit: true,
            name: Ident::new(REQUEST_ROWS),
            columns: definitions,
            at: None,
        }),
        false,
    )
}

/// The field `name` of the rows the request carries, quoted as declared.
fn field(name: &str) -> Ident {
    Ident::with_quote('"', name)
}

/// `string_to_array(<text>, '<delimiter>')`.
fn split(text: Expr, delimiter: &str) -> Expr {
    simple_function_expr("string_to_array", vec![text, string_literal(delimiter)], None)
}

/// `<element>[]`.
fn array_of(element: &DataType) -> DataType {
    DataType::Array(ArrayElemTypeDef::SquareBracket(Box::new(element.clone()), None))
}

/// `<setting> IS NULL`, read as [`tested_read`] reads it.
fn unset<DB: DatabaseLike>(setting: &UnsetSetting<'_>, schema: &DB) -> Expr {
    is_null(tested_read(
        setting.setting(),
        setting.raises_when_unset(),
        setting.reads_empty_as_unset(),
        schema,
    ))
}

/// `<setting> IS NOT NULL`, read as [`tested_read`] reads it.
fn carried<DB: DatabaseLike>(setting: &SetSetting<'_>, schema: &DB) -> Expr {
    is_not_null(tested_read(
        setting.setting(),
        setting.raises_when_unset(),
        setting.reads_empty_as_unset(),
        schema,
    ))
}

/// [`setting_read`] of `setting`, cast to the one type it declares where the
/// read takes `''` as `NULL` and the replica stores `''` in that type apart
/// from the values, so the paired function's stored form of `''` tests as
/// unset.
fn tested_read<DB: DatabaseLike>(
    setting: &SessionSetting,
    raises_when_unset: bool,
    empty_is_null: bool,
    schema: &DB,
) -> Expr {
    let read = setting_read(setting.name(), raises_when_unset, empty_is_null);
    let SettingContent::Value(
        SettingValue::Caller(declared)
        | SettingValue::Principal { identity: declared, .. }
        | SettingValue::Scalar(declared),
    ) = setting.content()
    else {
        return read;
    };
    if empty_is_null && session_variable::stores_empty_apart(declared, schema) {
        cast(read, declared.clone())
    } else {
        read
    }
}

/// `current_setting('<name>'[, true])`, through `NULLIF(..., '')` when
/// `empty_is_null`, `raises_when_unset` choosing the one-argument read.
fn setting_read(name: &str, raises_when_unset: bool, empty_is_null: bool) -> Expr {
    let mut arguments = vec![string_literal(name)];
    if !raises_when_unset {
        arguments.push(Expr::Value(Value::Boolean(true).into()));
    }
    let read = simple_function_expr("current_setting", arguments, None);
    if !empty_is_null {
        return read;
    }
    simple_function_expr("nullif", vec![read, string_literal("")], None)
}

fn cast(expr: Expr, data_type: DataType) -> Expr {
    Expr::Cast { kind: CastKind::DoubleColon, expr: Box::new(expr), data_type, format: None }
}

fn equals(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::Eq, right: Box::new(right) }
}

fn in_query(expr: Expr, query: Query) -> Expr {
    Expr::In {
        expr: Box::new(expr),
        target: InTarget::Subquery(Box::new(query)),
        negated: false,
        global: false,
    }
}

fn not_in_query(expr: Expr, query: Query) -> Expr {
    Expr::In {
        expr: Box::new(expr),
        target: InTarget::Subquery(Box::new(query)),
        negated: true,
        global: false,
    }
}

/// The conditions joined by `AND`, `None` for no condition.
fn conjunction(conditions: impl IntoIterator<Item = Expr>) -> Option<Expr> {
    conditions.into_iter().reduce(|left, right| {
        Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
    })
}

fn alias(name: &str) -> TableAlias {
    TableAlias { explicit: true, name: Ident::new(name), columns: Vec::new(), at: None }
}

/// `<table> AS <name>`.
fn aliased_table<T: sql_traits::traits::TableLike>(table: &T, name: &str) -> TableFactor {
    let mut relation = plain_table_factor(stored_table_name(table));
    if let TableFactor::Table { alias: slot, .. } = &mut relation {
        *slot = Some(alias(name));
    }
    relation
}

/// `<relation>.<column>`.
fn qualified(relation: &str, column: Ident) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(relation), column])
}

/// Points every relation of a lowered set at its table's backing table.
///
/// Every relation in the query is one an arm reads, so each naming a table
/// with row-level security is renamed, the view carrying its name filtering
/// rows the helper's owner reads past.
struct BackingTables<'a> {
    guarded: &'a [&'a str],
    suffix: &'a str,
}

impl VisitorMut for BackingTables<'_> {
    type Break = Infallible;

    fn post_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<Self::Break> {
        if let Some(ObjectNamePart::Identifier(last)) = relation.0.last_mut()
            && self.guarded.contains(&last.value.as_str())
        {
            last.value.push_str(self.suffix);
        }
        ControlFlow::Continue(())
    }
}
