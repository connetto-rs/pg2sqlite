//! The relations a write takes its values from, as opposed to those that
//! only pick the rows it writes.

use alloc::collections::BTreeSet;

use sql_traits::traits::{DatabaseLike, ViewLike};
use sqlparser::ast::{
    Assignment, Cte, JoinOperator, OnConflictAction, OnInsert, Query, Select, SelectItem, SetExpr,
    Statement, TableFactor, TableWithJoins, UpdateTableFromKind,
};

use crate::impls::{
    object_name::last_ident,
    translator_impls::{
        plpgsql::{fold, relations_read},
        query::is_aggregate_or_window_expression,
    },
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The relations, folded, whose rows settle a value `statement` writes even
/// where they hold no row: those a subquery among the values reads, those
/// under an aggregate or a window, and those an outer join pads with nulls.
/// A relation whose rows are copied is none of them, since fewer rows only
/// write fewer.
pub(super) fn value_relations<DB: DatabaseLike>(
    statement: &Statement,
    schema: &DB,
) -> BTreeSet<String> {
    let mut values = Values { schema, relations: BTreeSet::new() };
    match statement {
        Statement::Insert(insert) => {
            if let Some(source) = &insert.source {
                values.query(source);
            }
            if let Some(OnInsert::OnConflict(conflict)) = &insert.on
                && let OnConflictAction::DoUpdate(update) = &conflict.action
            {
                values.assignments(&update.assignments);
            }
        }
        Statement::Update(update) => {
            values.assignments(&update.assignments);
            if let Some(
                UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
            ) = &update.from
            {
                for table in from {
                    values.joined(table);
                }
            }
        }
        _ => {}
    }
    values.relations
}

/// Collects the relations [`value_relations`] answers.
struct Values<'s, DB> {
    schema: &'s DB,
    relations: BTreeSet<String>,
}

impl<DB: DatabaseLike> Values<'_, DB> {
    fn assignments(&mut self, assignments: &[Assignment]) {
        for assignment in assignments {
            self.relations.extend(relations_read(&assignment.value, self.schema));
        }
    }

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn query(&mut self, query: &Query) {
        self.set(&query.body);
        // A common table expression reads only those before it, so walking
        // them backwards meets each after everything naming it.
        for cte in query.with.iter().flat_map(|with| with.cte_tables.iter().rev()) {
            self.cte(cte);
        }
    }

    fn cte(&mut self, cte: &Cte) {
        if self.relations.contains(fold(&cte.alias.name).as_str()) {
            self.relations.extend(relations_read(cte.query.as_ref(), self.schema));
        } else {
            self.query(&cte.query);
        }
    }

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn set(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(select) => self.select(select),
            SetExpr::Query(query) => self.query(query),
            SetExpr::SetOperation { left, right, .. } => {
                self.set(left);
                self.set(right);
            }
            SetExpr::Values(rows) => self.relations.extend(relations_read(rows, self.schema)),
            _ => {}
        }
    }

    fn select(&mut self, select: &Select) {
        let aggregates = select.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }
                    if is_aggregate_or_window_expression(expr)
            )
        });
        if aggregates {
            self.relations.extend(relations_read(select, self.schema));
            return;
        }
        for item in &select.projection {
            self.relations.extend(relations_read(item, self.schema));
        }
        for table in &select.from {
            self.joined(table);
        }
    }

    fn joined(&mut self, table: &TableWithJoins) {
        self.factor(&table.relation);
        for (position, join) in table.joins.iter().enumerate() {
            let (pads_left, pads_right) = match &join.join_operator {
                JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => (false, true),
                JoinOperator::Right(_) | JoinOperator::RightOuter(_) => (true, false),
                JoinOperator::FullOuter(_) => (true, true),
                _ => (false, false),
            };
            if pads_left {
                self.relations.extend(relations_read(&table.relation, self.schema));
                for earlier in &table.joins[..position] {
                    self.relations.extend(relations_read(&earlier.relation, self.schema));
                }
            }
            if pads_right {
                self.relations.extend(relations_read(&join.relation, self.schema));
            } else {
                self.factor(&join.relation);
            }
        }
    }

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn factor(&mut self, factor: &TableFactor) {
        match factor {
            TableFactor::Table { name, .. } => {
                let schema = self.schema;
                if let Some(name) = last_ident(name).map(fold)
                    && let Some(view) = schema.views().find(|view| view.stored_view_name() == name)
                {
                    self.query(view.definition());
                }
            }
            TableFactor::Derived { subquery, .. } => self.query(subquery),
            TableFactor::NestedJoin { table_with_joins, .. } => self.joined(table_with_joins),
            _ => {}
        }
    }
}
