//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `Query`, `SetExpr`, and `Select` types.

use alloc::borrow::Cow;

#[cfg(all(test, feature = "std"))]
use sql_traits::structs::ParserDB;
use sqlparser::ast::{
    BinaryOperator, Distinct, Expr, Fetch, Function, FunctionArg, FunctionArgExpr,
    FunctionArguments, GroupByExpr, GroupByWithModifier, Ident, LimitClause, Offset, OffsetRows,
    OrderBy, OrderByExpr, OrderByKind, PipeOperator, Query, Select, SelectItem, SetExpr,
    SetOperator, SetQuantifier, Setting, TableAlias, TableFactor, TableWithJoins, Value,
    ValueWithSpan, WindowSpec, WindowType, helpers::attached_token::AttachedToken,
};

use super::helpers::{
    Forward, translate_pipe_operators, translate_query_settings, translate_with_clause,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        function_helpers::{integer_literal, simple_function_expr},
        query_builder::make_query,
        shared_helpers::{TranslationDirection, select_over},
    },
    traits::translator::TranslatorWithContext,
    warnings::TranslationWarning,
};

pub(crate) const DISTINCT_ON_DERIVED_ALIAS: &str = "__pg2sqlite_distinct_on";
pub(crate) const DISTINCT_ON_ROWNUM_ALIAS: &str = "__pg2sqlite_rn";

/// Why a row-locking clause is dropped.
pub(crate) const ROW_LOCK_REASON: &str = "SQLite locks the whole database for a write \
     transaction, which covers every row the clause would lock, so the clause is dropped. SKIP \
     LOCKED and NOWAIT never meet a row another transaction holds, so they change no result.";

impl crate::traits::translator::TranslatorWithContext for Query {
    type SQLiteEntry = Query;

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        let literals = options.with_literal_casts_normalized(false);
        let options = &literals;
        let merged = merge_parenthesized_body(self)?;
        let distributed = super::lateral::distribute_laterals(&merged, schema, options)?;
        let query: &Query = &super::cte::preserve_bindings(&distributed);
        let whole = options.locks_whole_query();
        let locked = super::locking::locked_relations(query, options.cte_clause(), whole);
        super::locking::check_update_privilege(&locked, schema, options)?;
        let addresses: Vec<usize> =
            locked.iter().map(|factor| core::ptr::from_ref(*factor).addr()).collect();
        let locking = (whole || !addresses.is_empty()).then(|| options.with_locked(&addresses));
        let options = locking.as_ref().unwrap_or(options);
        // Everything below reads column types through the relations this query
        // exposes rather than through every table of that name in the schema,
        // so the scope is attached before any expression is translated. A
        // subquery builds its own when its own `Query` is translated.
        reject_distinct_ordered_by_an_unselected_expression(query)?;
        reject_compound_ordered_by_an_input_expression(query)?;
        if let Some(ordered) = crate::impls::enum_type::ordered_compound(query, schema, options)? {
            return ordered.translate_with_warnings(schema, options, emit);
        }
        let scope_substitute = crate::impls::shared_helpers::scope_query_for(query);
        let scope_query = scope_substitute.as_ref().unwrap_or(query);
        let scope = if scope_query.with.is_none()
            && matches!(
                scope_query.body.as_ref(),
                SetExpr::Select(select) if select.from.is_empty()
            ) {
            None
        } else {
            Some(sql_traits::structs::ColumnScope::from_query(
                scope_query,
                options.written_schema().unwrap_or(schema),
                sql_traits::structs::IdentifierCase::AsWritten,
            )?)
        };
        // ORDER BY resolves against this scope rather than the SELECT's own.
        let whole_rows = match query.body.as_ref() {
            SetExpr::Select(select) => super::array::WholeRow::of_relations(&select.from),
            _ => Vec::new(),
        };
        let scoped = match scope.as_ref() {
            Some(scope) => options.with_query_scope(scope, query, &whole_rows),
            None => options.with_query_boundary(query),
        };
        let options = &scoped;
        let noted = options.with_cte_clause(query.with.as_ref().or_else(|| options.cte_clause()));
        let options = &noted;

        let mut with = translate_with_clause(query.with.as_ref(), schema, options, emit)?;
        if let (Some(with), Some(source), Some(scope)) =
            (with.as_mut(), scope_query.with.as_ref(), scope.as_ref())
        {
            match options.written_schema().filter(|written| !core::ptr::eq(*written, schema)) {
                Some(written) => {
                    let written = sql_traits::structs::ColumnScope::from_query(
                        scope_query,
                        written,
                        sql_traits::structs::IdentifierCase::AsWritten,
                    )?;
                    super::cte::pin_output_names(with, source, &written);
                }
                None => super::cte::pin_output_names(with, source, scope),
            }
        }
        let order_by = translate_order_by(
            query.order_by.as_ref(),
            query.body.as_ref(),
            schema,
            options,
            emit,
        )?;
        let (limit_clause, fetch) = forward_translate_limit_and_fetch(
            query.limit_clause.as_ref(),
            query.fetch.as_ref(),
            schema,
            options,
            emit,
        )?;
        let settings = translate_query_settings(query.settings.as_ref(), schema, options, emit)?;
        let pipe_operators =
            translate_pipe_operators(&query.pipe_operators, schema, options, emit)?;

        let args = QueryRewriteArgs {
            schema,
            options,
            with: with.clone(),
            order_by: order_by.clone(),
            limit_clause: limit_clause.clone(),
            fetch: fetch.clone(),
            settings: settings.clone(),
            pipe_operators: pipe_operators.clone(),
        };
        if let Some(rewritten) = try_translate_distinct_on_query(query, &args, emit)? {
            return Ok(rewritten);
        }
        if let Some(rewritten) = try_translate_grouping_query(query, &args, emit)? {
            return Ok(rewritten);
        }

        // Emit warning if FOR UPDATE or FOR SHARE is present
        if !query.locks.is_empty() || query.for_clause.is_some() {
            emit(TranslationWarning::LossyDrop {
                construct: "FOR UPDATE / FOR SHARE".to_string(),
                reason: ROW_LOCK_REASON.to_string(),
            });
        }

        let body = match query.body.as_ref() {
            // Inherited CTEs require the SELECT-local scope.
            SetExpr::Select(select) if query.with.is_some() || options.cte_clause().is_none() => {
                SetExpr::Select(Box::new(select.translate_with_warnings(schema, options, emit)?))
            }
            _ => query.body.translate_with_warnings(schema, options, emit)?,
        };
        let body = if matches!(body, SetExpr::Values(_))
            && (order_by.is_some() || limit_clause.is_some() || fetch.is_some())
        {
            select_over(Box::new(make_query(None, body)))
        } else {
            body
        };
        Ok(build_query_envelope(
            body,
            with,
            order_by,
            limit_clause,
            fetch,
            settings,
            query.format_clause.clone(),
            pipe_operators,
        ))
    }
}

fn translate_order_by<DB: sql_traits::traits::DatabaseLike>(
    order_by: Option<&OrderBy>,
    body: &SetExpr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<OrderBy>, crate::errors::Error> {
    let projection = match body {
        SetExpr::Select(select) => Some(select.projection.as_slice()),
        _ => None,
    };
    crate::impls::shared_helpers::translate_order_by_clause::<Forward, DB>(
        order_by, projection, schema, options, emit,
    )
}

/// Build a `Query` envelope with the translated top-level clauses and the given
/// body. Strips FOR UPDATE / FOR SHARE (SQLite has no row-level locking).
#[allow(clippy::too_many_arguments)]
fn build_query_envelope(
    body: SetExpr,
    with: Option<sqlparser::ast::With>,
    order_by: Option<OrderBy>,
    limit_clause: Option<LimitClause>,
    fetch: Option<Fetch>,
    settings: Option<Vec<Setting>>,
    format_clause: Option<sqlparser::ast::FormatClause>,
    pipe_operators: Vec<PipeOperator>,
) -> Query {
    Query {
        with,
        body: Box::new(body),
        order_by,
        limit_clause,
        fetch,
        locks: vec![],
        for_clause: None,
        settings,
        format_clause,
        pipe_operators,
    }
}

/// Moves the clauses around a parenthesized query body into the query inside,
/// where PostgreSQL attaches them and where SQLite can take them.
///
/// # Errors
///
/// Refuses a clause given both inside and outside the parentheses, which
/// PostgreSQL rejects.
fn merge_parenthesized_body(query: &Query) -> Result<Cow<'_, Query>, crate::errors::Error> {
    if !matches!(query.body.as_ref(), SetExpr::Query(_)) {
        return Ok(Cow::Borrowed(query));
    }
    let mut merged = query.clone();
    while let SetExpr::Query(inner) = *merged.body {
        let inner = *inner;
        merged = Query {
            with: only_once("WITH", inner.with, merged.with)?,
            body: inner.body,
            order_by: only_once("ORDER BY", inner.order_by, merged.order_by)?,
            limit_clause: merge_limits(
                (inner.limit_clause, inner.fetch.is_some()),
                (merged.limit_clause, merged.fetch.is_some()),
            )?,
            fetch: inner.fetch.or(merged.fetch),
            locks: [inner.locks, merged.locks].concat(),
            for_clause: only_once("FOR", inner.for_clause, merged.for_clause)?,
            settings: only_once("SETTINGS", inner.settings, merged.settings)?,
            format_clause: only_once("FORMAT", inner.format_clause, merged.format_clause)?,
            pipe_operators: [inner.pipe_operators, merged.pipe_operators].concat(),
        };
    }
    Ok(Cow::Owned(merged))
}

/// The inner and outer `LIMIT` and `OFFSET` as one clause, where a `FETCH`
/// counts as a `LIMIT` as it does in PostgreSQL.
fn merge_limits(
    (inner, inner_fetches): (Option<LimitClause>, bool),
    (outer, outer_fetches): (Option<LimitClause>, bool),
) -> Result<Option<LimitClause>, crate::errors::Error> {
    let (inner_limit, inner_offset, mut limit_by) = limit_parts(inner);
    let (outer_limit, outer_offset, outer_limit_by) = limit_parts(outer);
    if (inner_limit.is_some() || inner_fetches) && (outer_limit.is_some() || outer_fetches) {
        return Err(multiple_clauses("LIMIT"));
    }
    let offset = only_once("OFFSET", inner_offset, outer_offset)?;
    let limit = inner_limit.or(outer_limit);
    limit_by.extend(outer_limit_by);
    Ok((limit.is_some() || offset.is_some() || !limit_by.is_empty())
        .then_some(LimitClause::LimitOffset { limit, offset, limit_by }))
}

fn limit_parts(clause: Option<LimitClause>) -> (Option<Expr>, Option<Offset>, Vec<Expr>) {
    match clause {
        None => (None, None, Vec::new()),
        Some(LimitClause::LimitOffset { limit, offset, limit_by }) => (limit, offset, limit_by),
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
            (Some(limit), Some(Offset { value: offset, rows: OffsetRows::None }), Vec::new())
        }
    }
}

fn only_once<T>(
    clause: &str,
    inner: Option<T>,
    outer: Option<T>,
) -> Result<Option<T>, crate::errors::Error> {
    match (inner, outer) {
        (Some(_), Some(_)) => Err(multiple_clauses(clause)),
        (inner, outer) => Ok(inner.or(outer)),
    }
}

fn multiple_clauses(clause: &str) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "multiple {clause} clauses not allowed: PostgreSQL rejects a {clause} given both inside \
         and outside the parentheses around a query."
    ))
}

/// Refuses `SELECT DISTINCT ... ORDER BY x` where `x` is not in the select
/// list.
///
/// PostgreSQL answers `for SELECT DISTINCT, ORDER BY expressions must appear
/// in select list`, because the rows the ordering would need are the ones
/// `DISTINCT` collapsed. SQLite accepts the statement and answers rows in an
/// order it does not define: over `(1,10), (2,20), (1,30)`, `SELECT DISTINCT
/// a FROM t ORDER BY b` picks one of the two `b` values per distinct `a` and
/// orders by whichever it picked.
///
/// An ordinal, an output alias and a repeated select-list expression are all
/// in the list, and `DISTINCT ON` has its own rule, checked where it is
/// rewritten.
fn reject_distinct_ordered_by_an_unselected_expression(
    query: &Query,
) -> Result<(), crate::errors::Error> {
    let SetExpr::Select(select) = query.body.as_ref() else { return Ok(()) };
    if !matches!(select.distinct, Some(Distinct::Distinct)) {
        return Ok(());
    }
    let Some(order_by) = &query.order_by else { return Ok(()) };
    let OrderByKind::Expressions(items) = &order_by.kind else { return Ok(()) };

    for item in items {
        if matches!(
            item.expr,
            Expr::Value(sqlparser::ast::ValueWithSpan {
                value: sqlparser::ast::Value::Number(_, _),
                ..
            })
        ) {
            continue;
        }
        if select
            .projection
            .iter()
            .any(|projected| order_by_term_is_projected(&item.expr, projected))
        {
            continue;
        }
        return Err(crate::errors::Error::forward_refusal(format!(
            "SELECT DISTINCT with ORDER BY {} cannot be translated: the expression is not in the \
             select list, which PostgreSQL answers `for SELECT DISTINCT, ORDER BY expressions \
             must appear in select list` for, since DISTINCT has already collapsed the rows the \
             ordering would read. SQLite accepts it and answers an order it does not define. Add \
             the expression to the select list, or drop it from the ORDER BY.",
            item.expr
        )));
    }
    Ok(())
}

/// Whether an `ORDER BY` term names something the projection exposes.
fn order_by_term_is_projected(term: &Expr, projected: &SelectItem) -> bool {
    match projected {
        SelectItem::UnnamedExpr(expression) => expression == term,
        SelectItem::ExprWithAlias { expr, alias } => {
            expr == term || matches!(term, Expr::Identifier(ident) if ident.value == alias.value)
        }
        SelectItem::ExprWithAliases { expr, aliases } => {
            expr == term
                || matches!(term, Expr::Identifier(ident)
                    if aliases.iter().any(|alias| alias.value == ident.value))
        }
        // A wildcard exposes every column of its relations, so anything the
        // ordering names is in the list.
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => true,
    }
}

/// Refuses `... UNION ... ORDER BY <expression>` where the expression is not
/// an output column.
///
/// After a set operation only the output columns are in scope, so PostgreSQL
/// answers `column "a" does not exist` for `ORDER BY a + 1` and `missing
/// FROM-clause entry for table "t"` for the qualified spelling, whatever the
/// branches project. The translation used to reach column resolution first
/// and report that the column could not be found in the schema, which says
/// nothing about the rule that makes the statement invalid.
fn reject_compound_ordered_by_an_input_expression(
    query: &Query,
) -> Result<(), crate::errors::Error> {
    if !matches!(query.body.as_ref(), SetExpr::SetOperation { .. }) {
        return Ok(());
    }
    let Some(order_by) = &query.order_by else { return Ok(()) };
    let OrderByKind::Expressions(items) = &order_by.kind else { return Ok(()) };
    let outputs = compound_output_names(query.body.as_ref());

    for item in items {
        let names_an_output = match &item.expr {
            Expr::Value(sqlparser::ast::ValueWithSpan {
                value: sqlparser::ast::Value::Number(_, _),
                ..
            }) => true,
            Expr::Identifier(ident) => {
                outputs.iter().any(|output| output.eq_ignore_ascii_case(&ident.value))
            }
            _ => false,
        };
        if names_an_output {
            continue;
        }
        return Err(crate::errors::Error::forward_refusal(format!(
            "ORDER BY {} after a UNION, INTERSECT or EXCEPT cannot be translated: only the \
             output columns of the set operation are in scope there, which is why PostgreSQL \
             answers `column does not exist` for an input column and `missing FROM-clause entry` \
             for a qualified one, whatever the branches project. Name an output column or its \
             position, giving the branches a matching alias if they have none.",
            item.expr
        )));
    }
    Ok(())
}

/// The output column names of a set operation, taken from its leftmost
/// branch, which is where PostgreSQL takes them from.
#[cfg_attr(feature = "std", recursive::recursive)]
fn compound_output_names(body: &SetExpr) -> Vec<String> {
    match body {
        SetExpr::SetOperation { left, .. } => compound_output_names(left),
        SetExpr::Query(inner) => compound_output_names(inner.body.as_ref()),
        SetExpr::Select(select) => {
            select
                .projection
                .iter()
                .filter_map(|item| {
                    match item {
                        SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
                        SelectItem::UnnamedExpr(Expr::Identifier(ident)) => {
                            Some(ident.value.clone())
                        }
                        SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                            parts.last().map(|ident| ident.value.clone())
                        }
                        _ => None,
                    }
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Converts a PostgreSQL FETCH/OFFSET pair into a SQLite LIMIT/OFFSET clause.
///
/// SQLite accepts only `LIMIT m` and `LIMIT m OFFSET n`. It understands neither
/// the SQL-standard `FETCH FIRST m ROWS ONLY` form nor the `ROW`/`ROWS` keyword
/// on `OFFSET`. This function performs the following rewrites:
///
/// * `FETCH FIRST m ROWS ONLY` (no offset) -> `LIMIT m`
/// * `OFFSET n ROWS FETCH FIRST m ROWS ONLY` -> `LIMIT m OFFSET n`
/// * Bare `OFFSET n ROWS` (no FETCH, no LIMIT) -> `LIMIT -1 OFFSET n` (SQLite
///   requires a LIMIT before OFFSET; -1 means no upper bound)
/// * Existing `LIMIT m OFFSET n` is preserved, with `ROWS`/`ROW` stripped.
///
/// # Errors
///
/// Returns `Error::TranslationRefusal` for `FETCH ... WITH TIES` (no
/// SQLite equivalent) and for `FETCH FIRST ... PERCENT ROWS ONLY` (SQLite has
/// no percentage limit).
fn forward_translate_limit_and_fetch<DB: sql_traits::traits::DatabaseLike>(
    limit_clause: Option<&LimitClause>,
    fetch: Option<&Fetch>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Option<LimitClause>, Option<Fetch>), crate::errors::Error> {
    use crate::errors::Error;

    if let Some(f) = fetch {
        if f.with_ties {
            return Err(Error::forward_refusal(
                "FETCH ... WITH TIES cannot be translated: SQLite has no WITH TIES, which asks \
                 for the rows tying with the last one as well. RANK() OVER (ORDER BY ...) <= n \
                 answers the same rows, since it gives every tied row the same rank; \
                 ROW_NUMBER() does not, because it numbers the ties apart and stops at n. \
                 Measured over 1, 2, 2: FETCH FIRST 2 ROWS WITH TIES answers 1, 2, 2, as RANK \
                 does, where ROW_NUMBER answers 1, 2."
                    .to_string(),
            ));
        }
        if f.percent {
            return Err(Error::forward_refusal(
                "FETCH FIRST ... PERCENT ROWS is not supported in SQLite. \
                         Compute the count explicitly and pass it as LIMIT."
                    .to_string(),
            ));
        }
        // FETCH FIRST m ROWS ONLY -> LIMIT m [OFFSET n]
        let quantity = f
            .quantity
            .as_ref()
            .map(|q| Forward::translate_expr(q, schema, options, emit))
            .transpose()?;
        let offset = match limit_clause {
            Some(LimitClause::LimitOffset { offset: Some(o), .. }) => {
                Some(Offset {
                    value: Forward::translate_expr(&o.value, schema, options, emit)?,
                    rows: OffsetRows::None,
                })
            }
            _ => None,
        };
        return Ok((
            Some(LimitClause::LimitOffset {
                limit: Some(quantity.unwrap_or_else(|| integer_literal(1))),
                offset,
                limit_by: vec![],
            }),
            None,
        ));
    }

    // No FETCH clause. Normalize the existing limit clause: translate
    // expressions and strip the ROW/ROWS keyword from OFFSET, which
    // SQLite does not accept. Also add LIMIT -1 when only OFFSET is
    // present, because SQLite requires a LIMIT before OFFSET.
    let new_lc = match limit_clause {
        None => None,
        Some(LimitClause::LimitOffset { limit, offset, limit_by }) => {
            let translated_limit = limit
                .as_ref()
                .map(|e| Forward::translate_expr(e, schema, options, emit))
                .transpose()?;
            let translated_offset = offset
                .as_ref()
                .map(|o| {
                    Ok::<_, crate::errors::Error>(Offset {
                        value: Forward::translate_expr(&o.value, schema, options, emit)?,
                        rows: OffsetRows::None,
                    })
                })
                .transpose()?;
            let translated_limit_by = limit_by
                .iter()
                .map(|e| Forward::translate_expr(e, schema, options, emit))
                .collect::<Result<Vec<_>, _>>()?;
            let final_limit = if translated_limit.is_none() && translated_offset.is_some() {
                Some(integer_literal(-1))
            } else {
                translated_limit
            };
            Some(LimitClause::LimitOffset {
                limit: final_limit,
                offset: translated_offset,
                limit_by: translated_limit_by,
            })
        }
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
            Some(LimitClause::OffsetCommaLimit {
                offset: Forward::translate_expr(offset, schema, options, emit)?,
                limit: Forward::translate_expr(limit, schema, options, emit)?,
            })
        }
    };
    Ok((new_lc, None))
}

fn ensure_distinct_on_projection_is_rewriteable(
    projection: &[SelectItem],
) -> Result<Vec<SelectItem>, crate::errors::Error> {
    let mut seen = alloc::collections::BTreeSet::new();
    let mut named_projection = Vec::with_capacity(projection.len());

    for item in projection {
        let (expr, alias) = match item {
            SelectItem::ExprWithAlias { expr, alias } => (expr.clone(), alias.clone()),
            SelectItem::UnnamedExpr(Expr::Identifier(ident)) => {
                (Expr::Identifier(ident.clone()), ident.clone())
            }
            SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                let alias = parts.last().cloned().ok_or_else(|| {
                    crate::errors::Error::forward_refusal(
                        "DISTINCT ON projection contains an empty compound identifier".to_string(),
                    )
                })?;
                (Expr::CompoundIdentifier(parts.clone()), alias)
            }
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {
                return Err(crate::errors::Error::forward_refusal(
                    "DISTINCT ON rewrite supports only projections that can be named explicitly. \
                 Wildcards are not supported."
                        .to_string(),
                ));
            }
            SelectItem::ExprWithAliases { .. } => {
                return Err(crate::errors::Error::forward_refusal(
                    "DISTINCT ON rewrite does not support multi-alias projections \
                 (Spark `expr AS (a, b)` form)"
                        .to_string(),
                ));
            }
            SelectItem::UnnamedExpr(other_expr) => {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "DISTINCT ON rewrite supports only named/identifier projections. \
                     Unsupported projection item: {other_expr}",
                )));
            }
        };

        if !seen.insert(alias.value.to_lowercase()) {
            return Err(crate::errors::Error::forward_refusal(
                "DISTINCT ON rewrite requires unique output column names".to_string(),
            ));
        }

        named_projection.push(SelectItem::ExprWithAlias { expr, alias });
    }

    Ok(named_projection)
}

fn projection_aliases(projection: &[SelectItem]) -> Result<Vec<Ident>, crate::errors::Error> {
    projection
        .iter()
        .map(|item| {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => Ok(alias.clone()),
                _ => {
                    Err(crate::errors::Error::forward_refusal(
                        "DISTINCT ON rewrite expected aliased projection items".to_string(),
                    ))
                }
            }
        })
        .collect()
}

fn row_number_expr(partition_by: Vec<Expr>, order_by: Vec<OrderByExpr>) -> Expr {
    simple_function_expr(
        "ROW_NUMBER",
        vec![],
        Some(WindowType::WindowSpec(WindowSpec {
            window_name: None,
            partition_by,
            order_by,
            window_frame: None,
        })),
    )
}

/// Wraps `inner` in a row number filter exposing only `aliases`.
///
/// The reverse direction rebuilds this shape and compares it with what it
/// parsed, so the two directions cannot drift apart.
pub(crate) fn distinct_on_window_select(
    mut inner: Select,
    aliases: &[Ident],
    partition_by: Vec<Expr>,
    window_order: Vec<OrderByExpr>,
) -> Select {
    let flavor = inner.flavor;
    inner.projection.push(SelectItem::ExprWithAlias {
        expr: row_number_expr(partition_by, window_order),
        alias: Ident::new(DISTINCT_ON_ROWNUM_ALIAS),
    });

    let inner_query = make_query(None, SetExpr::Select(Box::new(inner)));

    let derived_alias = Ident::new(DISTINCT_ON_DERIVED_ALIAS);
    Select {
        select_token: AttachedToken::empty(),
        distinct: None,
        top: None,
        top_before_distinct: false,
        projection: aliases
            .iter()
            .map(|alias| {
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(vec![
                    derived_alias.clone(),
                    alias.clone(),
                ]))
            })
            .collect(),
        into: None,
        from: vec![TableWithJoins {
            relation: TableFactor::Derived {
                lateral: false,
                subquery: Box::new(inner_query),
                alias: Some(TableAlias {
                    explicit: false,
                    name: derived_alias.clone(),
                    columns: vec![],
                    at: None,
                }),
                sample: None,
            },
            joins: Vec::new(),
        }],
        lateral_views: Vec::new(),
        prewhere: None,
        selection: Some(Expr::BinaryOp {
            left: Box::new(Expr::CompoundIdentifier(vec![
                derived_alias,
                Ident::new(DISTINCT_ON_ROWNUM_ALIAS),
            ])),
            op: BinaryOperator::Eq,
            right: Box::new(integer_literal(1)),
        }),
        group_by: GroupByExpr::Expressions(Vec::new(), Vec::new()),
        cluster_by: Vec::new(),
        distribute_by: Vec::new(),
        sort_by: Vec::new(),
        having: None,
        named_window: Vec::new(),
        qualify: None,
        window_before_qualify: false,
        value_table_mode: None,
        connect_by: Vec::new(),
        flavor,
        exclude: None,
        optimizer_hints: Vec::new(),
        select_modifiers: None,
    }
}

fn null_literal() -> Expr {
    Expr::Value(ValueWithSpan { value: Value::Null, span: sqlparser::tokenizer::Span::empty() })
}

/// The context and envelope fields the two `Query` rewrites share, so a call
/// site names each field once.
struct QueryRewriteArgs<'a, DB: sql_traits::traits::DatabaseLike> {
    schema: &'a DB,
    options: &'a crate::options::TranslationContext<'a, DB>,
    with: Option<sqlparser::ast::With>,
    order_by: Option<OrderBy>,
    limit_clause: Option<LimitClause>,
    fetch: Option<Fetch>,
    settings: Option<Vec<Setting>>,
    pipe_operators: Vec<PipeOperator>,
}

/// The envelope a rewritten `Query` carries, with the shared fields cloned
/// out of `args`.
fn rewritten_query<DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    args: &QueryRewriteArgs<DB>,
    body: SetExpr,
    order_by: Option<OrderBy>,
) -> Query {
    build_query_envelope(
        body,
        args.with.clone(),
        order_by,
        args.limit_clause.clone(),
        args.fetch.clone(),
        args.settings.clone(),
        query.format_clause.clone(),
        args.pipe_operators.clone(),
    )
}

#[allow(clippy::too_many_lines)]
fn try_translate_distinct_on_query<DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    args: &QueryRewriteArgs<DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Query>, crate::errors::Error> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Ok(None);
    };
    let Some(Distinct::On(distinct_on_exprs)) = select.distinct.as_ref() else {
        return Ok(None);
    };

    if select.top.is_some() {
        return Err(crate::errors::Error::forward_refusal(
            "DISTINCT ON rewrite does not support TOP clauses".to_string(),
        ));
    }

    let mut inner_select = select.as_ref().clone();
    inner_select.distinct = None;
    let mut translated_inner =
        inner_select.translate_with_warnings(args.schema, args.options, emit)?;

    translated_inner.projection =
        ensure_distinct_on_projection_is_rewriteable(&translated_inner.projection)?;
    let projection_aliases = projection_aliases(&translated_inner.projection)?;

    let partition_by = distinct_on_exprs
        .iter()
        .map(|expression| {
            crate::impls::interval::keys::position_key(
                expression,
                Some(&select.projection),
                false,
                args.schema,
                args.options,
                emit,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    // A column alias is invisible inside `OVER`, so each window operand reads
    // the aliased expression.
    let window_order = match args.order_by.as_ref() {
        Some(ob) => {
            match &ob.kind {
                OrderByKind::Expressions(exprs) => {
                    exprs
                        .iter()
                        .map(|item| resolve_alias_in_order_by(item, &translated_inner.projection))
                        .collect::<Vec<_>>()
                }
                OrderByKind::All(_) => {
                    return Err(crate::errors::Error::forward_refusal(
                        "DISTINCT ON rewrite does not support ORDER BY ALL".to_string(),
                    ));
                }
            }
        }
        None => Vec::new(),
    };

    // PostgreSQL rejects DISTINCT ON when the ORDER BY doesn't open with the
    // same expressions; refuse here so the error names the cause clearly.
    if args.order_by.is_some() {
        if window_order.len() < partition_by.len() {
            return Err(crate::errors::Error::forward_refusal(
                "SELECT DISTINCT ON expressions must match initial ORDER BY expressions"
                    .to_string(),
            ));
        }
        for (pb, ob) in partition_by.iter().zip(window_order.iter()) {
            if &ob.expr != pb {
                return Err(crate::errors::Error::forward_refusal(
                    "SELECT DISTINCT ON expressions must match initial ORDER BY expressions"
                        .to_string(),
                ));
            }
        }
    }

    let outer_order_by =
        truncate_order_by_to_partition(args.order_by.clone(), distinct_on_exprs.len());
    let outer_order_by =
        remap_outer_order_by_to_aliases(outer_order_by, &mut translated_inner.projection);

    let outer_select = distinct_on_window_select(
        translated_inner,
        &projection_aliases,
        partition_by,
        window_order,
    );

    // Emit warning if FOR UPDATE or FOR SHARE is present
    if !query.locks.is_empty() || query.for_clause.is_some() {
        emit(TranslationWarning::LossyDrop {
            construct: "FOR UPDATE / FOR SHARE".to_string(),
            reason: ROW_LOCK_REASON.to_string(),
        });
    }

    Ok(Some(rewritten_query(query, args, SetExpr::Select(Box::new(outer_select)), outer_order_by)))
}

/// An `ORDER BY` operand with any output alias replaced by the expression the
/// projection aliased, so it can be used inside `OVER`, where aliases do not
/// resolve. Anything else is returned unchanged.
fn resolve_alias_in_order_by(item: &OrderByExpr, projection: &[SelectItem]) -> OrderByExpr {
    let Expr::Identifier(name) = &item.expr else {
        return item.clone();
    };
    let underlying = projection.iter().find_map(|projected| {
        match projected {
            SelectItem::ExprWithAlias { expr, alias }
                if alias.value.eq_ignore_ascii_case(&name.value) =>
            {
                Some(expr.clone())
            }
            _ => None,
        }
    });
    match underlying {
        Some(expr) => OrderByExpr { expr, ..item.clone() },
        None => item.clone(),
    }
}

/// The outer `ORDER BY` reduced to its leading `partition_len` operands, which
/// are the `DISTINCT ON` expressions PostgreSQL requires there.
fn truncate_order_by_to_partition(
    order_by: Option<OrderBy>,
    partition_len: usize,
) -> Option<OrderBy> {
    let mut order_by = order_by?;
    if let OrderByKind::Expressions(exprs) = &mut order_by.kind {
        if exprs.len() <= partition_len {
            return Some(order_by);
        }
        exprs.truncate(partition_len);
    }
    Some(order_by)
}

/// The alias of the projection item whose expression or alias matches `expr`.
fn alias_for_expr_in_projection(expr: &Expr, projection: &[SelectItem]) -> Option<Ident> {
    projection.iter().find_map(|item| {
        let SelectItem::ExprWithAlias { expr: item_expr, alias } = item else { return None };
        if item_expr == expr {
            return Some(alias.clone());
        }
        // ORDER BY may already use the output alias; keep it as-is.
        if let Expr::Identifier(name) = expr
            && alias.value.eq_ignore_ascii_case(&name.value)
        {
            return Some(alias.clone());
        }
        None
    })
}

/// Exposes each outer ordering expression through a derived-table output.
fn remap_outer_order_by_to_aliases(
    order_by: Option<OrderBy>,
    projection: &mut Vec<SelectItem>,
) -> Option<OrderBy> {
    let mut order_by = order_by?;
    if let OrderByKind::Expressions(expressions) = &mut order_by.kind {
        for item in expressions {
            let alias = alias_for_expr_in_projection(&item.expr, projection).unwrap_or_else(|| {
                let mut suffix = projection.len();
                let alias = loop {
                    let candidate = Ident::new(format!("__pg2sqlite_order_{suffix}"));
                    if !projection.iter().any(|projected| {
                        matches!(projected, SelectItem::ExprWithAlias { alias, .. }
                            if alias.value.eq_ignore_ascii_case(&candidate.value))
                    }) {
                        break candidate;
                    }
                    suffix += 1;
                };
                projection.push(SelectItem::ExprWithAlias {
                    expr: core::mem::replace(&mut item.expr, null_literal()),
                    alias: alias.clone(),
                });
                alias
            });
            item.expr = Expr::Identifier(alias);
        }
    }
    Some(order_by)
}

#[derive(Clone, Copy)]
enum GroupingRewriteKind {
    GroupingSets,
    Rollup,
    Cube,
}

fn expand_rollup(elements: &[Vec<Expr>]) -> Vec<Vec<Expr>> {
    let mut sets = Vec::with_capacity(elements.len() + 1);
    for keep in (0..=elements.len()).rev() {
        let mut set = Vec::new();
        for element in elements.iter().take(keep) {
            set.extend(element.clone());
        }
        sets.push(set);
    }
    sets
}

fn expand_cube(elements: &[Vec<Expr>]) -> Result<Vec<Vec<Expr>>, crate::errors::Error> {
    if elements.len() > 8 {
        return Err(crate::errors::Error::forward_refusal(
            "CUBE rewrite is limited to 8 grouping elements to avoid combinatorial explosion"
                .to_string(),
        ));
    }

    let mut sets = Vec::new();
    let n = elements.len();
    for mask in 0usize..(1usize << n) {
        let mut set = Vec::new();
        for (idx, element) in elements.iter().enumerate() {
            if (mask & (1usize << idx)) != 0 {
                set.extend(element.clone());
            }
        }
        sets.push(set);
    }
    sets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    Ok(sets)
}

fn aggregate_function_name(func: &Function) -> Option<String> {
    func.name.0.last().and_then(|part| part.as_ident()).map(|ident| ident.value.to_lowercase())
}

/// Aggregate function names that mark an `Expr::Function` as an aggregate
/// (and not a scalar) when no `OVER` clause is present.
const AGGREGATE_NAMES: &[&str] = &[
    "sum",
    "count",
    "avg",
    "min",
    "max",
    "total",
    "group_concat",
    "string_agg",
    "json_group_array",
    "json_group_object",
    "array_agg",
    "bool_and",
    "bool_or",
    "every",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
    "bit_and",
    "bit_or",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "variance",
    "var_pop",
    "var_samp",
    "corr",
    "covar_pop",
    "covar_samp",
    "percentile_cont",
    "percentile_disc",
    "mode",
    "regr_slope",
    "regr_intercept",
    "regr_r2",
    "regr_avgx",
    "regr_avgy",
    "regr_sxx",
    "regr_syy",
    "regr_sxy",
    "regr_count",
    "xmlagg",
    "range_agg",
    "multirange_agg",
];

/// True when `func` names an aggregate, whether or not an `OVER` clause makes
/// it a window call.
pub(crate) fn is_aggregate_call(func: &Function) -> bool {
    aggregate_function_name(func).is_some_and(|name| AGGREGATE_NAMES.contains(&name.as_str()))
}

/// True when `expr` contains an aggregate call without an `OVER` clause.
pub(crate) fn is_aggregate_expression(expr: &Expr) -> bool {
    contains_call(expr, &|func| func.over.is_none() && is_aggregate_call(func))
}

/// True when `expr` contains a call that settles which rows fall together,
/// an aggregate without an `OVER` clause or any call with one.
pub(crate) fn is_aggregate_or_window_expression(expr: &Expr) -> bool {
    contains_call(expr, &|func| func.over.is_some() || is_aggregate_call(func))
}

/// True when `expr`, through operators, casts, `IS` tests, `CASE` arms and the
/// arguments of other calls, contains a call `matches` accepts.
#[cfg_attr(feature = "std", recursive::recursive)]
fn contains_call(expr: &Expr, matches: &dyn Fn(&Function) -> bool) -> bool {
    match expr {
        Expr::Function(func) => {
            matches(func)
                || matches!(&func.args, FunctionArguments::List(list)
                if list.args.iter().any(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))
                    | FunctionArg::Named { arg: FunctionArgExpr::Expr(arg), .. }
                    | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(arg), .. } => {
                        contains_call(arg, matches)
                    }
                    _ => false,
                }))
        }
        Expr::BinaryOp { left, right, .. } => {
            contains_call(left, matches) || contains_call(right, matches)
        }
        Expr::UnaryOp { expr, .. }
        | Expr::Nested(expr)
        | Expr::Cast { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsNotNull { expr, .. }
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr) => contains_call(expr, matches),
        Expr::Case { conditions, else_result, .. } => {
            conditions.iter().any(|case_when| {
                contains_call(&case_when.condition, matches)
                    || contains_call(&case_when.result, matches)
            }) || else_result.as_ref().is_some_and(|result| contains_call(result, matches))
        }
        _ => false,
    }
}

fn contains_expr(targets: &[Expr], expr: &Expr) -> bool {
    targets.iter().any(|target| target == expr)
}

fn select_item_is_aggregate(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }
            if is_aggregate_expression(expr)
    )
}

fn rewrite_projection_for_grouping_set(
    projection: &[SelectItem],
    active_group_keys: &[Expr],
    all_group_keys: &[Expr],
    kind: GroupingRewriteKind,
) -> Result<Vec<SelectItem>, crate::errors::Error> {
    projection
        .iter()
        .map(|item| {
            let (expr, alias) = match item {
                SelectItem::UnnamedExpr(expr) => (expr, None),
                SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
                SelectItem::Wildcard(_)
                | SelectItem::QualifiedWildcard(_, _)
                | SelectItem::ExprWithAliases { .. } => {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "{kind_name} rewrite supports explicit single-alias projection items only",
                        kind_name = match kind {
                            GroupingRewriteKind::GroupingSets => "GROUPING SETS",
                            GroupingRewriteKind::Rollup => "ROLLUP",
                            GroupingRewriteKind::Cube => "CUBE",
                        }
                    )));
                }
            };

            if contains_expr(all_group_keys, expr) {
                if contains_expr(active_group_keys, expr) {
                    return Ok(item.clone());
                }
                return Ok(match alias {
                    Some(alias) => {
                        SelectItem::ExprWithAlias { expr: null_literal(), alias: alias.clone() }
                    }
                    None => SelectItem::UnnamedExpr(null_literal()),
                });
            }

            if is_aggregate_expression(expr)
                || matches!(expr, Expr::Value(_) | Expr::TypedString(_))
            {
                return Ok(item.clone());
            }

            Err(crate::errors::Error::forward_refusal(
                "GROUPING SETS/ROLLUP/CUBE rewrite supports only grouping-key columns, \
             aggregate expressions, and literals in SELECT projections"
                    .to_string(),
            ))
        })
        .collect()
}

fn union_all(set_exprs: Vec<SetExpr>) -> SetExpr {
    let mut iter = set_exprs.into_iter();
    let first = iter.next().expect("at least one set expression");
    iter.fold(first, |left, right| {
        SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier: SetQuantifier::All,
            left: Box::new(left),
            right: Box::new(right),
        }
    })
}

#[allow(clippy::too_many_lines)]
fn try_translate_grouping_query<DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    args: &QueryRewriteArgs<DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Query>, crate::errors::Error> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Ok(None);
    };
    let GroupByExpr::Expressions(group_exprs, modifiers) = &select.group_by else {
        if matches!(&select.group_by, GroupByExpr::All(mods) if !mods.is_empty()) {
            return Err(crate::errors::Error::forward_refusal(
                "GROUP BY ALL with modifiers is not supported in SQLite translation".to_string(),
            ));
        }
        return Ok(None);
    };

    if !modifiers.is_empty() {
        if modifiers.iter().any(|m| {
            matches!(
                m,
                GroupByWithModifier::Rollup
                    | GroupByWithModifier::Cube
                    | GroupByWithModifier::GroupingSets(_)
            )
        }) {
            return Err(crate::errors::Error::forward_refusal(
                "GROUP BY ... WITH ROLLUP/CUBE/GROUPING SETS modifiers are not supported"
                    .to_string(),
            ));
        }
        return Ok(None);
    }

    let mut prefix_group_keys = Vec::new();
    let mut grouping_operator: Option<(GroupingRewriteKind, Vec<Vec<Expr>>)> = None;
    for expr in group_exprs {
        let grouped_sets = match expr {
            Expr::GroupingSets(sets) => Some((GroupingRewriteKind::GroupingSets, sets.clone())),
            Expr::Rollup(elements) => Some((GroupingRewriteKind::Rollup, expand_rollup(elements))),
            Expr::Cube(elements) => Some((GroupingRewriteKind::Cube, expand_cube(elements)?)),
            _ => None,
        };

        if let Some(grouped_sets) = grouped_sets {
            if grouping_operator.is_some() {
                return Err(crate::errors::Error::forward_refusal("GROUPING SETS/ROLLUP/CUBE rewrite supports at most one grouping operator per GROUP BY"
                    .to_string()));
            }
            grouping_operator = Some(grouped_sets);
        } else {
            prefix_group_keys.push(expr.clone());
        }
    }

    let Some((kind, raw_sets)) = grouping_operator else {
        return Ok(None);
    };

    let expanded_sets = raw_sets
        .into_iter()
        .map(|mut set| {
            let mut full = prefix_group_keys.clone();
            full.append(&mut set);
            full
        })
        .collect::<Vec<_>>();

    if select.distinct.is_some() {
        return Err(crate::errors::Error::forward_refusal(
            "GROUPING SETS/ROLLUP/CUBE rewrite does not support DISTINCT in the same SELECT"
                .to_string(),
        ));
    }
    if select.having.is_some() {
        return Err(crate::errors::Error::forward_refusal(
            "GROUPING SETS/ROLLUP/CUBE rewrite does not yet support HAVING clauses".to_string(),
        ));
    }
    if select.top.is_some() {
        return Err(crate::errors::Error::forward_refusal(
            "GROUPING SETS/ROLLUP/CUBE rewrite does not support TOP clauses".to_string(),
        ));
    }

    let mut base_select = select.as_ref().clone();
    base_select.group_by = GroupByExpr::Expressions(Vec::new(), Vec::new());
    let translated_base = base_select.translate_with_warnings(args.schema, args.options, emit)?;

    let translated_sets = expanded_sets
        .iter()
        .map(|set| {
            set.iter()
                .map(|expr| expr.translate_with_warnings(args.schema, args.options, emit))
                .collect::<Result<Vec<_>, crate::errors::Error>>()
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut all_group_keys = Vec::new();
    for group_set in &translated_sets {
        for expr in group_set {
            if !contains_expr(&all_group_keys, expr) {
                all_group_keys.push(expr.clone());
            }
        }
    }

    let mut branches = Vec::with_capacity(translated_sets.len());
    for group_set in translated_sets {
        let projection = rewrite_projection_for_grouping_set(
            &translated_base.projection,
            &group_set,
            &all_group_keys,
            kind,
        )?;

        let mut branch_select = translated_base.clone();
        // One row even over empty input, as this projection reads no row.
        if group_set.is_empty() && !projection.iter().any(select_item_is_aggregate) {
            branch_select.from = Vec::new();
            branch_select.selection = None;
        }
        branch_select.projection = projection;
        branch_select.group_by = GroupByExpr::Expressions(group_set, Vec::new());
        branches.push(SetExpr::Select(Box::new(branch_select)));
    }

    // Emit warning if FOR UPDATE or FOR SHARE is present
    if !query.locks.is_empty() || query.for_clause.is_some() {
        emit(TranslationWarning::LossyDrop {
            construct: "FOR UPDATE / FOR SHARE".to_string(),
            reason: ROW_LOCK_REASON.to_string(),
        });
    }

    Ok(Some(rewritten_query(query, args, union_all(branches), args.order_by.clone())))
}

impl crate::traits::translator::TranslatorWithContext for SetExpr {
    type SQLiteEntry = SetExpr;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        // Each arm of a set operation has its own FROM, so a scope belongs to a
        // SELECT rather than to the query around it. A SELECT without a FROM
        // keeps the enclosing scope so correlated scalar queries still work.
        if let SetExpr::Select(select) = self {
            if select.from.is_empty() {
                return Ok(SetExpr::Select(Box::new(
                    crate::impls::shared_helpers::translate_select_forward(
                        select, schema, options, emit,
                    )?,
                )));
            }
            let scope_query = crate::impls::query_builder::make_query(
                options.cte_clause().cloned(),
                SetExpr::Select(select.clone()),
            );
            let scope_substitute = crate::impls::shared_helpers::scope_query_for(&scope_query);
            let scope = sql_traits::structs::ColumnScope::from_query(
                scope_substitute.as_ref().unwrap_or(&scope_query),
                options.written_schema().unwrap_or(schema),
                sql_traits::structs::IdentifierCase::AsWritten,
            )?;
            let scoped = options.with_scope(&scope);
            return Ok(SetExpr::Select(Box::new(
                crate::impls::shared_helpers::translate_select_forward(
                    select, schema, &scoped, emit,
                )?,
            )));
        }
        crate::impls::shared_helpers::translate_set_expr_shared::<Forward, DB>(
            self, schema, options, emit,
        )
    }
}

impl crate::traits::translator::TranslatorWithContext for Select {
    type SQLiteEntry = Select;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        crate::impls::shared_helpers::translate_select_forward(self, schema, options, emit)
    }
}

/// Test-only wrappers for internal helpers.
#[cfg(all(test, feature = "std"))]
fn translate_group_by(
    group_by: &sqlparser::ast::GroupByExpr,
    schema: &ParserDB,
    options: &crate::options::TranslationContext<'_, ParserDB>,
) -> Result<sqlparser::ast::GroupByExpr, crate::errors::Error> {
    crate::impls::shared_helpers::translate_group_by_expr::<Forward, ParserDB>(
        group_by,
        None,
        schema,
        options,
        &mut |_| {},
    )
}

#[cfg(all(test, feature = "std"))]
fn translate_limit_clause(
    limit_clause: Option<&LimitClause>,
    schema: &ParserDB,
    options: &crate::options::TranslationContext<'_, ParserDB>,
) -> Result<Option<LimitClause>, crate::errors::Error> {
    crate::impls::shared_helpers::translate_limit_clause::<Forward, ParserDB>(
        limit_clause,
        schema,
        options,
        &mut |_| {},
    )
}

#[cfg(all(test, feature = "std"))]
fn translate_fetch(
    fetch: Option<&Fetch>,
    schema: &ParserDB,
    options: &crate::options::TranslationContext<'_, ParserDB>,
) -> Result<Option<Fetch>, crate::errors::Error> {
    crate::impls::shared_helpers::translate_fetch_clause::<Forward, ParserDB>(
        fetch,
        schema,
        options,
        &mut |_| {},
    )
}

#[cfg(all(test, feature = "std"))]
fn translate_distinct(
    distinct: Option<&Distinct>,
    schema: &ParserDB,
    options: &crate::options::TranslationContext<'_, ParserDB>,
) -> Result<Option<Distinct>, crate::errors::Error> {
    crate::impls::shared_helpers::translate_distinct_shared::<Forward, ParserDB>(
        distinct,
        schema,
        options,
        &mut |_| {},
    )
}

#[cfg(all(test, feature = "std"))]
fn translate_named_window(
    named_windows: &[sqlparser::ast::NamedWindowDefinition],
    schema: &ParserDB,
    options: &crate::options::TranslationContext<'_, ParserDB>,
) -> Result<Vec<sqlparser::ast::NamedWindowDefinition>, crate::errors::Error> {
    crate::impls::shared_helpers::translate_named_windows::<Forward, ParserDB>(
        named_windows,
        schema,
        options,
        &mut |_| {},
    )
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sqlparser::ast::{
        Distinct, GroupByExpr, NamedWindowDefinition, NamedWindowExpr, SelectItem, SetExpr,
    };

    use super::{
        AGGREGATE_NAMES, GroupingRewriteKind, QueryRewriteArgs,
        ensure_distinct_on_projection_is_rewriteable, expand_cube, is_aggregate_expression,
        projection_aliases, rewrite_projection_for_grouping_set, translate_distinct,
        translate_fetch, translate_limit_clause, translate_named_window, translate_order_by,
        try_translate_distinct_on_query, try_translate_grouping_query,
    };
    use crate::{
        impls::test_fixtures::{empty_schema, parse_expr, parse_query, select_mut},
        prelude::{Pg2SqliteOptions, Translator},
    };

    /// This crate keeps its PostgreSQL names in more than one place, and the
    /// reverse direction's inventories were built from the other one. That is
    /// how `jsonb_object_agg` came to be a name this list carries and the
    /// reverse direction refused, which is the same shape as the omission that
    /// prompted the inventory in the first place.
    ///
    /// So every name here has to be one some direction can place: a SQLite name
    /// an arm handles, or a name an inventory vouches for.
    #[test]
    fn every_aggregate_name_is_one_some_direction_places() {
        // PostgreSQL 17 has `range_agg` and no `multirange_agg`, measured
        // against its catalogue, so no inventory may claim it.
        const ABSENT_FROM_POSTGRES: [&str; 1] = ["multirange_agg"];

        for name in AGGREGATE_NAMES {
            if ABSENT_FROM_POSTGRES.contains(name) {
                continue;
            }
            assert!(
                {
                    let class = crate::impls::sqlite_functions::classify(name);
                    class.sqlite_builtin || class.shared_with_postgres || class.postgres_only
                },
                "{name} is an aggregate this crate knows, so the reverse direction must place it \
                 too"
            );
        }
    }

    #[test]
    fn distinct_on_projection_rewrite_validates_inputs() {
        let valid = vec![SelectItem::ExprWithAlias {
            expr: parse_expr("user_id"),
            alias: sqlparser::ast::Ident::new("user_id"),
        }];
        assert!(ensure_distinct_on_projection_is_rewriteable(&valid).is_ok());

        let wildcard =
            vec![SelectItem::Wildcard(sqlparser::ast::WildcardAdditionalOptions::default())];
        assert!(ensure_distinct_on_projection_is_rewriteable(&wildcard).is_err());

        let duplicated = vec![
            SelectItem::ExprWithAlias {
                expr: parse_expr("user_id"),
                alias: sqlparser::ast::Ident::new("x"),
            },
            SelectItem::ExprWithAlias {
                expr: parse_expr("tenant_id"),
                alias: sqlparser::ast::Ident::new("x"),
            },
        ];
        assert!(ensure_distinct_on_projection_is_rewriteable(&duplicated).is_err());
    }

    #[test]
    fn query_translation_rejects_distinct_on_order_by_all_and_grouping_edge_cases() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let mut distinct_on_order_all =
            parse_query("SELECT DISTINCT ON (user_id) user_id, ts FROM events ORDER BY user_id");
        distinct_on_order_all.order_by = Some(sqlparser::ast::OrderBy {
            kind: sqlparser::ast::OrderByKind::All(sqlparser::ast::OrderByOptions {
                sort: None,
                nulls_first: None,
            }),
            interpolate: None,
            siblings: false,
        });
        let err = distinct_on_order_all.translate(&schema, &options).unwrap_err();
        assert!(err.to_string().contains("ORDER BY ALL"), "unexpected error: {err}");

        let multiple_grouping_ops =
            parse_query("SELECT a, SUM(v) FROM t GROUP BY ROLLUP(a), CUBE(a)");
        let err = multiple_grouping_ops.translate(&schema, &options).unwrap_err();
        assert!(
            err.to_string().contains("at most one grouping operator"),
            "unexpected error: {err}"
        );

        let grouping_with_distinct =
            parse_query("SELECT DISTINCT a, SUM(v) FROM t GROUP BY GROUPING SETS ((a), ())");
        let err = grouping_with_distinct.translate(&schema, &options).unwrap_err();
        assert!(err.to_string().contains("does not support DISTINCT"), "unexpected error: {err}");

        let grouping_with_having =
            parse_query("SELECT a, SUM(v) FROM t GROUP BY ROLLUP(a) HAVING SUM(v) > 0");
        let err = grouping_with_having.translate(&schema, &options).unwrap_err();
        assert!(err.to_string().contains("HAVING"), "unexpected error: {err}");
    }

    #[test]
    fn grouping_helpers_cover_cube_limit_and_projection_rewrite_paths() {
        let too_many = vec![vec![parse_expr("a")]; 9];
        let err = expand_cube(&too_many).unwrap_err();
        assert!(err.to_string().contains("limited to 8"), "unexpected error: {err}");

        let projection = vec![
            SelectItem::ExprWithAlias {
                expr: parse_expr("region"),
                alias: sqlparser::ast::Ident::new("region"),
            },
            SelectItem::ExprWithAlias {
                expr: parse_expr("product"),
                alias: sqlparser::ast::Ident::new("product"),
            },
            SelectItem::ExprWithAlias {
                expr: parse_expr("SUM(amount)"),
                alias: sqlparser::ast::Ident::new("total"),
            },
        ];
        let active = vec![parse_expr("region")];
        let all = vec![parse_expr("region"), parse_expr("product")];
        let rewritten = rewrite_projection_for_grouping_set(
            &projection,
            &active,
            &all,
            GroupingRewriteKind::Rollup,
        )
        .unwrap();
        assert_eq!(rewritten.len(), 3);
        assert!(
            rewritten[1].to_string().to_uppercase().contains("NULL"),
            "expected inactive grouping key to be rewritten to NULL"
        );
    }

    #[test]
    fn low_level_translation_helpers_cover_remaining_variants() {
        let s = empty_schema();
        let o = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let ob = Some(sqlparser::ast::OrderBy {
            kind: sqlparser::ast::OrderByKind::All(sqlparser::ast::OrderByOptions {
                sort: Some(sqlparser::ast::OrderBySort::Asc),
                nulls_first: Some(false),
            }),
            interpolate: None,
            siblings: false,
        });
        let b = parse_query("SELECT a FROM t").body;
        let _ = translate_order_by(ob.as_ref(), b.as_ref(), &s, &o, &mut |_| {}).unwrap();

        let offset_comma_limit = Some(sqlparser::ast::LimitClause::OffsetCommaLimit {
            offset: parse_expr("5"),
            limit: parse_expr("10"),
        });
        let _ = translate_limit_clause(offset_comma_limit.as_ref(), &s, &o).unwrap();

        let distinct_on = Some(Distinct::On(vec![parse_expr("a")]));
        let err = translate_distinct(distinct_on.as_ref(), &s, &o).unwrap_err();
        assert!(err.to_string().contains("DISTINCT ON"), "unexpected error: {err}");

        let group_by_all = GroupByExpr::All(vec![]);
        let translated = super::translate_group_by(&group_by_all, &s, &o).unwrap();
        assert!(matches!(translated, GroupByExpr::All(_)));
    }

    #[test]
    fn additional_query_helpers_cover_error_paths_for_distinct_and_grouping() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let empty_compound =
            vec![SelectItem::UnnamedExpr(sqlparser::ast::Expr::CompoundIdentifier(Vec::new()))];
        assert!(ensure_distinct_on_projection_is_rewriteable(&empty_compound).is_err());

        let unsupported_item = vec![SelectItem::UnnamedExpr(parse_expr("a + 1"))];
        assert!(ensure_distinct_on_projection_is_rewriteable(&unsupported_item).is_err());
        assert!(projection_aliases(&unsupported_item).is_err());

        let wildcard_projection =
            vec![SelectItem::Wildcard(sqlparser::ast::WildcardAdditionalOptions::default())];
        assert!(
            rewrite_projection_for_grouping_set(
                &wildcard_projection,
                &[],
                &[],
                GroupingRewriteKind::Cube
            )
            .is_err()
        );

        let mut distinct_query = parse_query("SELECT DISTINCT ON (id) id FROM users ORDER BY id");
        if let SetExpr::Select(select) = distinct_query.body.as_mut() {
            select.top = Some(sqlparser::ast::Top {
                with_ties: false,
                percent: false,
                quantity: Some(sqlparser::ast::TopQuantity::Constant(1)),
            });
        }
        let args = QueryRewriteArgs {
            schema: &schema,
            options: &options,
            with: distinct_query.with.clone(),
            order_by: distinct_query.order_by.clone(),
            limit_clause: distinct_query.limit_clause.clone(),
            fetch: distinct_query.fetch.clone(),
            settings: distinct_query.settings.clone(),
            pipe_operators: distinct_query.pipe_operators.clone(),
        };
        let err = try_translate_distinct_on_query(&distinct_query, &args, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("TOP clauses"));
        additional_query_helpers_cover_grouping_error_paths();
    }
    fn additional_query_helpers_cover_grouping_error_paths() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let mut group_all_mod_query = parse_query("SELECT id FROM users");
        if let SetExpr::Select(select) = group_all_mod_query.body.as_mut() {
            select.group_by = GroupByExpr::All(vec![sqlparser::ast::GroupByWithModifier::Rollup]);
        }
        let args = QueryRewriteArgs {
            schema: &schema,
            options: &options,
            with: None,
            order_by: None,
            limit_clause: None,
            fetch: None,
            settings: None,
            pipe_operators: Vec::new(),
        };
        let err =
            try_translate_grouping_query(&group_all_mod_query, &args, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("GROUP BY ALL with modifiers"));

        let mut group_mod_query = parse_query("SELECT id FROM users GROUP BY id");
        if let SetExpr::Select(select) = group_mod_query.body.as_mut() {
            select.group_by = GroupByExpr::Expressions(
                vec![parse_expr("id")],
                vec![sqlparser::ast::GroupByWithModifier::Rollup],
            );
        }
        let err = try_translate_grouping_query(&group_mod_query, &args, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("WITH ROLLUP/CUBE/GROUPING SETS"));

        let mut top_rollup = parse_query("SELECT id, SUM(v) FROM t GROUP BY ROLLUP(id)");
        if let SetExpr::Select(select) = top_rollup.body.as_mut() {
            select.top = Some(sqlparser::ast::Top {
                with_ties: false,
                percent: false,
                quantity: Some(sqlparser::ast::TopQuantity::Constant(1)),
            });
        }
        let err = try_translate_grouping_query(&top_rollup, &args, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("TOP clauses"));
    }

    #[test]
    fn grouping_rewrite_errors_include_grouping_sets_and_rollup_kind_names() {
        let wildcard_projection =
            vec![SelectItem::Wildcard(sqlparser::ast::WildcardAdditionalOptions::default())];
        assert!(
            rewrite_projection_for_grouping_set(
                &wildcard_projection,
                &[],
                &[],
                GroupingRewriteKind::GroupingSets
            )
            .is_err()
        );
        assert!(
            rewrite_projection_for_grouping_set(
                &wildcard_projection,
                &[],
                &[],
                GroupingRewriteKind::Rollup
            )
            .is_err()
        );
    }

    #[test]
    fn additional_query_helpers_cover_modifier_and_named_window_paths() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        assert!(!is_aggregate_expression(&parse_expr("sum(v) OVER (PARTITION BY id)")));
        assert!(is_aggregate_expression(&parse_expr("bool_and(active)")));
        assert!(is_aggregate_expression(&parse_expr("bool_or(active)")));
        assert!(is_aggregate_expression(&parse_expr("every(active)")));
        assert!(is_aggregate_expression(&parse_expr("CASE WHEN 1=1 THEN avg(v) ELSE 0 END")));
        assert!(is_aggregate_expression(&parse_expr("CASE WHEN max(v) > 1 THEN 2 ELSE 3 END")));
        assert!(is_aggregate_expression(&parse_expr("NOT max(v)")));
        assert!(is_aggregate_expression(&parse_expr("(max(v))")));
        assert!(is_aggregate_expression(&parse_expr("max(v)::INT")));
        assert!(is_aggregate_expression(&parse_expr("max(v) IS NULL")));
        assert!(is_aggregate_expression(&parse_expr("max(v) IS NOT NULL")));
        assert!(is_aggregate_expression(&parse_expr("max(v) IS TRUE")));
        assert!(is_aggregate_expression(&parse_expr("max(v) IS NOT TRUE")));
        assert!(is_aggregate_expression(&parse_expr("max(v) IS FALSE")));
        assert!(is_aggregate_expression(&parse_expr("max(v) IS NOT FALSE")));
        assert!(is_aggregate_expression(&parse_expr("coalesce(max(v), -1)")));
        assert!(!is_aggregate_expression(&parse_expr("coalesce(v, (SELECT max(v) FROM t))")));
        assert!(is_aggregate_expression(&parse_expr("make_interval(days => max(v))")));
        assert!(!is_aggregate_expression(&parse_expr("row_to_json(t.*)")));

        let limit_offset = Some(sqlparser::ast::LimitClause::LimitOffset {
            limit: Some(parse_expr("10")),
            offset: Some(sqlparser::ast::Offset {
                value: parse_expr("1"),
                rows: sqlparser::ast::OffsetRows::None,
            }),
            limit_by: vec![parse_expr("2")],
        });
        let _ = translate_limit_clause(limit_offset.as_ref(), &schema, &options).unwrap();

        let fetch = Some(sqlparser::ast::Fetch {
            with_ties: false,
            percent: false,
            quantity: Some(parse_expr("3")),
        });
        let _ = translate_fetch(fetch.as_ref(), &schema, &options).unwrap();

        let _ = translate_distinct(Some(&Distinct::All), &schema, &options).unwrap();

        let named_window_query =
            parse_query("SELECT sum(v) OVER w FROM t WINDOW w AS (PARTITION BY id)");
        let SetExpr::Select(select) = named_window_query.body.as_ref() else {
            panic!("expected select");
        };
        let translated_named =
            translate_named_window(&select.named_window, &schema, &options).unwrap();
        assert_eq!(translated_named.len(), 1);
    }

    #[test]
    fn additional_query_helpers_cover_remaining_non_error_paths() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let compound_projection =
            vec![SelectItem::UnnamedExpr(sqlparser::ast::Expr::CompoundIdentifier(vec![
                sqlparser::ast::Ident::new("t"),
                sqlparser::ast::Ident::new("id"),
            ]))];
        let rewritten = ensure_distinct_on_projection_is_rewriteable(&compound_projection).unwrap();
        assert!(matches!(rewritten[0], SelectItem::ExprWithAlias { .. }));

        let distinct_no_order = parse_query("SELECT DISTINCT ON (id) id FROM users");
        let distinct_args = QueryRewriteArgs {
            schema: &schema,
            options: &options,
            with: distinct_no_order.with.clone(),
            order_by: None,
            limit_clause: None,
            fetch: None,
            settings: distinct_no_order.settings.clone(),
            pipe_operators: distinct_no_order.pipe_operators.clone(),
        };
        let rewritten =
            try_translate_distinct_on_query(&distinct_no_order, &distinct_args, &mut |_| {})
                .unwrap();
        assert!(rewritten.is_some());

        let mut group_by_all = parse_query("SELECT id FROM users");
        if let SetExpr::Select(select) = group_by_all.body.as_mut() {
            select.group_by = GroupByExpr::All(Vec::new());
        }
        let grouping_args = QueryRewriteArgs {
            schema: &schema,
            options: &options,
            with: None,
            order_by: None,
            limit_clause: None,
            fetch: None,
            settings: None,
            pipe_operators: Vec::new(),
        };
        let result =
            try_translate_grouping_query(&group_by_all, &grouping_args, &mut |_| {}).unwrap();
        assert!(result.is_none());

        let mut group_with_totals = parse_query("SELECT id FROM users GROUP BY id");
        if let SetExpr::Select(select) = group_with_totals.body.as_mut() {
            select.group_by = GroupByExpr::Expressions(
                vec![parse_expr("id")],
                vec![sqlparser::ast::GroupByWithModifier::Totals],
            );
        }
        let result =
            try_translate_grouping_query(&group_with_totals, &grouping_args, &mut |_| {}).unwrap();
        assert!(result.is_none());

        let set_query = SetExpr::Query(Box::new(parse_query("SELECT 1")));
        assert!(matches!(set_query.translate(&schema, &options).unwrap(), SetExpr::Query(_)));

        let set_table = SetExpr::Table(Box::new(sqlparser::ast::Table {
            table_name: Some(sqlparser::ast::Ident::new("users")),
            schema_name: None,
        }));
        assert!(set_table.translate(&schema, &options).is_err());

        let _ = translate_distinct(Some(&Distinct::Distinct), &schema, &options).unwrap();

        let named_ref_query =
            parse_query("SELECT sum(v) OVER w2 FROM t WINDOW w1 AS (PARTITION BY id), w2 AS (w1)");
        let SetExpr::Select(select) = named_ref_query.body.as_ref() else {
            panic!("expected select");
        };
        let translated = translate_named_window(&select.named_window, &schema, &options).unwrap();
        assert_eq!(translated.len(), 2);
    }

    #[test]
    fn named_window_translation_supports_named_window_expr_variant_directly() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let windows = vec![NamedWindowDefinition(
            sqlparser::ast::Ident::new("w2"),
            NamedWindowExpr::NamedWindow(sqlparser::ast::Ident::new("w1")),
        )];
        let translated = translate_named_window(&windows, &schema, &options).unwrap();
        assert_eq!(translated.len(), 1);
        assert!(matches!(translated[0].1, NamedWindowExpr::NamedWindow(_)));
    }

    #[test]
    fn query_translation_translates_select_side_and_query_level_expression_paths() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let mut query = parse_query("SELECT id FROM users");
        let select = select_mut(&mut query);

        select.prewhere = Some(parse_expr("now()"));

        query.settings = Some(vec![sqlparser::ast::Setting {
            key: sqlparser::ast::Ident::new("x"),
            value: parse_expr("now()"),
        }]);
        query.pipe_operators = vec![
            sqlparser::ast::PipeOperator::Where { expr: parse_expr("now()") },
            sqlparser::ast::PipeOperator::Union {
                set_quantifier: sqlparser::ast::SetQuantifier::All,
                queries: vec![parse_query("SELECT now() AS x")],
            },
        ];

        let translated = query.translate(&schema, &options).unwrap();
        let SetExpr::Select(select) = translated.body.as_ref() else {
            panic!("expected translated select");
        };

        assert!(select.prewhere.as_ref().is_some_and(|expr| {
            expr.to_string().contains("strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now')")
        }));

        assert!(translated.settings.as_ref().is_some_and(|settings| {
            settings[0].value.to_string().contains("strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now')")
        }));

        match &translated.pipe_operators[0] {
            sqlparser::ast::PipeOperator::Where { expr } => {
                assert!(expr.to_string().contains("strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now')"));
            }
            other => panic!("unexpected first pipe operator variant: {other:?}"),
        }
        match &translated.pipe_operators[1] {
            sqlparser::ast::PipeOperator::Union { queries, .. } => {
                assert!(
                    queries[0]
                        .to_string()
                        .contains("strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now')")
                );
            }
            other => panic!("unexpected second pipe operator variant: {other:?}"),
        }
    }

    /// R122: the SELECT clauses foreign to both PostgreSQL and SQLite refuse
    /// rather than translate through into SQL SQLite cannot parse.
    #[test]
    fn foreign_select_clauses_are_refused() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let refused = |mutate: &dyn Fn(&mut sqlparser::ast::Select), needle: &str| {
            let mut query = parse_query("SELECT id FROM users");
            let select = select_mut(&mut query);
            mutate(select);
            let err = query
                .translate(&schema, &options)
                .expect_err("a foreign SELECT clause must refuse");
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        };

        refused(
            &|select| {
                select.lateral_views = vec![sqlparser::ast::LateralView {
                    lateral_view: parse_expr("now()"),
                    lateral_view_name: sqlparser::ast::ObjectName::from(vec![
                        sqlparser::ast::Ident::new("v"),
                    ]),
                    lateral_col_alias: vec![sqlparser::ast::Ident::new("c")],
                    outer: false,
                }];
            },
            "LATERAL VIEW",
        );
        refused(&|select| select.cluster_by = vec![parse_expr("now()")], "CLUSTER BY");
        refused(&|select| select.distribute_by = vec![parse_expr("now()")], "DISTRIBUTE BY");
        refused(
            &|select| {
                select.sort_by = vec![sqlparser::ast::OrderByExpr {
                    expr: parse_expr("now()"),
                    options: sqlparser::ast::OrderByOptions { sort: None, nulls_first: None },
                    with_fill: None,
                }];
            },
            "SORT BY",
        );
        refused(&|select| select.qualify = Some(parse_expr("id = 1")), "QUALIFY");
        refused(
            &|select| {
                select.connect_by = vec![sqlparser::ast::ConnectByKind::StartWith {
                    start_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                    condition: Box::new(parse_expr("now()")),
                }];
            },
            "CONNECT BY",
        );
        refused(
            &|select| {
                select.into = Some(sqlparser::ast::SelectInto {
                    temporary: false,
                    unlogged: false,
                    table: false,
                    targets: vec![parse_expr("backup")],
                });
            },
            "SELECT ... INTO",
        );
    }
}
