//! Implementation of the [`ReverseTranslator`] trait for the
//! `Query`, `SetExpr`, and `Select` types.

use sqlparser::ast::{
    Distinct, Expr, OrderBy, OrderByExpr, OrderByKind, Query, Select, SelectItem, SetExpr,
    TableFactor, TableWithJoins, WindowType,
};

use super::helpers::Reverse;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        shared_helpers::{
            translate_query_shared, translate_select_shared, translate_set_expr_shared,
        },
        translator_impls::query::{DISTINCT_ON_ROWNUM_ALIAS, distinct_on_window_select},
    },
    prelude::ReverseTranslator,
};

/// The inner select, its projected aliases, and the window partition and order
/// of a `ROW_NUMBER()` filter carrying the forward direction's row number
/// marker. The inner select is returned without the row number column.
fn distinct_on_window_parts(outer: &Select) -> Option<(Select, Vec<Expr>, Vec<OrderByExpr>)> {
    let [TableWithJoins { relation: TableFactor::Derived { subquery, .. }, .. }] =
        outer.from.as_slice()
    else {
        return None;
    };
    let SetExpr::Select(inner) = subquery.body.as_ref() else {
        return None;
    };
    if inner.distinct.is_some() {
        return None;
    }

    let (row_number, projected) = inner.projection.split_last()?;
    let SelectItem::ExprWithAlias { expr: Expr::Function(row_number), alias } = row_number else {
        return None;
    };
    if alias.value != DISTINCT_ON_ROWNUM_ALIAS {
        return None;
    }
    let Some(WindowType::WindowSpec(window)) = row_number.over.as_ref() else {
        return None;
    };

    let aliases = projected
        .iter()
        .map(|item| {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(alias.clone()),
                _ => None,
            }
        })
        .collect::<Option<Vec<_>>>()?;

    let mut stripped = inner.as_ref().clone();
    stripped.projection = projected.to_vec();

    // Rebuilding through the emitter and comparing is what proves nothing else
    // rides on the outer select, so nothing can be dropped here unnoticed.
    let rebuilt = distinct_on_window_select(
        stripped.clone(),
        &aliases,
        window.partition_by.clone(),
        window.order_by.clone(),
    );
    if rebuilt != *outer {
        return None;
    }

    Some((stripped, window.partition_by.clone(), window.order_by.clone()))
}

/// The `ORDER BY` expressions of `query`, or `None` when it carries an ordering
/// the forward `DISTINCT ON` rewrite never produces.
fn plain_order_by(query: &Query) -> Option<&[OrderByExpr]> {
    match query.order_by.as_ref() {
        None => Some(&[]),
        Some(OrderBy {
            kind: OrderByKind::Expressions(exprs),
            interpolate: None,
            siblings: false,
        }) => Some(exprs),
        Some(_) => None,
    }
}

/// Drops an alias that only repeats the name of the column it labels. The
/// forward rewrite adds those to name every projected column.
fn strip_redundant_alias(item: SelectItem) -> SelectItem {
    match item {
        SelectItem::ExprWithAlias { expr: Expr::Identifier(ident), alias } if ident == alias => {
            SelectItem::UnnamedExpr(Expr::Identifier(ident))
        }
        SelectItem::ExprWithAlias { expr: Expr::CompoundIdentifier(parts), alias }
            if parts.last() == Some(&alias) =>
        {
            SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts))
        }
        other => other,
    }
}

/// Rebuilds the `DISTINCT ON` query that the forward direction rewrote into a
/// `ROW_NUMBER()` filter over a derived table.
///
/// The two orderings are NOT the same list, and reading them as one is what let
/// the forward direction emit SQL that would not prepare. The window keeps
/// every operand, because it decides which row per partition survives, and it
/// sits inside the derived table where the source columns are in scope. The
/// outer `ORDER BY` keeps only the leading `DISTINCT ON` operands, because that
/// is all the derived table exposes and because those already order the
/// deduplicated result totally, so the tail is unobservable there.
///
/// So the outer ordering must be the window ordering's prefix of exactly the
/// partition length, and the restored PostgreSQL takes the FULL window
/// ordering, which is the list PostgreSQL needs to pick the same row.
/// PostgreSQL also rejects a `DISTINCT ON` whose expressions are not the
/// initial `ORDER BY` expressions, so a shape breaching that is left as it
/// stands.
fn restore_distinct_on(query: &Query) -> Option<Query> {
    let SetExpr::Select(outer) = query.body.as_ref() else {
        return None;
    };
    let (inner, partition_by, window_order) = distinct_on_window_parts(outer)?;

    let query_order = plain_order_by(query)?;
    let expected_outer = &window_order[..window_order.len().min(partition_by.len())];
    if query_order != expected_outer {
        return None;
    }
    if !window_order.is_empty()
        && (window_order.len() < partition_by.len()
            || !partition_by.iter().zip(&window_order).all(|(on, order)| *on == order.expr))
    {
        return None;
    }

    let mut select = inner;
    select.projection = select.projection.into_iter().map(strip_redundant_alias).collect();
    select.distinct = Some(Distinct::On(partition_by));

    let restored_order = (!window_order.is_empty()).then_some(OrderBy {
        kind: OrderByKind::Expressions(window_order),
        interpolate: None,
        siblings: false,
    });
    Some(Query {
        body: Box::new(SetExpr::Select(Box::new(select))),
        order_by: restored_order,
        ..query.clone()
    })
}
impl ReverseTranslator for Query {
    type PostgresEntry = Query;

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn reverse_translate<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Self::PostgresEntry, Error> {
        let restored = restore_distinct_on(self);
        let query = restored.as_ref().unwrap_or(self);
        let presented = super::json_each_rows::presented_order_by(query, schema, options)?
            .map(|order_by| Query { order_by: Some(order_by), ..query.clone() });
        let query = presented.as_ref().unwrap_or(query);
        // The relations this query exposes decide which column a reference
        // names, which is what separates a json column from a jsonb one when
        // choosing the PostgreSQL spelling of a function.
        let scope_substitute = crate::impls::shared_helpers::scope_query_for(query);
        let scope = sql_traits::structs::ColumnScope::from_query(
            scope_substitute.as_ref().unwrap_or(query),
            schema,
            sql_traits::structs::IdentifierCase::AsWritten,
        )?;
        let scoped = options.with_scope(&scope);
        let noted = scoped.with_cte_clause(query.with.as_ref().or_else(|| scoped.cte_clause()));
        translate_query_shared::<Reverse, DB>(query, schema, &noted, &mut |_| {})
    }
}

impl ReverseTranslator for SetExpr {
    type PostgresEntry = SetExpr;

    fn reverse_translate<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Self::PostgresEntry, Error> {
        // Each arm of a set operation carries its own FROM, so the scope is
        // attached per SELECT, with the enclosing WITH keeping a CTE opaque.
        if let SetExpr::Select(select) = self {
            let scope_query = crate::impls::query_builder::make_query(
                options.cte_clause().cloned(),
                SetExpr::Select(select.clone()),
            );
            let scope = sql_traits::structs::ColumnScope::from_query(
                &scope_query,
                schema,
                sql_traits::structs::IdentifierCase::AsWritten,
            )?;
            let scoped = options.with_scope(&scope);
            return translate_set_expr_shared::<Reverse, DB>(self, schema, &scoped, &mut |_| {});
        }
        translate_set_expr_shared::<Reverse, DB>(self, schema, options, &mut |_| {})
    }
}

impl ReverseTranslator for Select {
    type PostgresEntry = Select;

    fn reverse_translate<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Self::PostgresEntry, Error> {
        translate_select_shared::<Reverse, DB>(self, schema, options, &mut |_| {})
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use crate::{
        impls::test_fixtures::{empty_schema, parse_query},
        prelude::{Pg2SqliteOptions, ReverseTranslator},
    };

    #[test]
    fn reverse_translate_query_preserves_complex_clauses() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        let query = parse_query(
            r#"
            WITH c AS (SELECT 1 AS id)
            SELECT DISTINCT id,
                   SUM(id) OVER (PARTITION BY id ORDER BY id) AS s
            FROM c
            GROUP BY id
            ORDER BY id
            LIMIT 10 OFFSET 1
            FETCH FIRST 3 ROWS ONLY
            "#,
        );

        let translated = query.reverse_translate(&schema, &options).unwrap();
        assert!(translated.with.is_some());
        assert!(translated.order_by.is_some());
        assert!(translated.limit_clause.is_some());
        assert!(translated.fetch.is_some());
    }
}
