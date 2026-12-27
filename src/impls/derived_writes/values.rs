//! The relations whose missing rows change what a write stores or which rows
//! it writes, as opposed to those whose missing rows only leave writes out.

use alloc::collections::BTreeSet;

use sql_traits::{
    traits::{DatabaseLike, ViewLike},
    utils::walk::Walk,
};
use sqlparser::ast::{
    Assignment, BinaryOperator, Cte, Distinct, Expr, InTarget, JoinConstraint, JoinOperator,
    OnConflictAction, OnInsert, Query, Select, SelectItem, SetExpr, SetOperator, Statement,
    TableFactor, TableWithJoins, UnaryOperator, UpdateTableFromKind,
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

/// The relations, folded, whose missing rows make `statement` write a value or
/// a row it would not write with them: those a subquery among the values
/// reads, those under an aggregate, a window or a row limit, those an outer
/// join pads with nulls, and those a condition finds no row of, as under
/// `NOT EXISTS`. A relation whose rows are copied or looked for is none of
/// them, since fewer rows only write fewer.
pub(super) fn altering_relations<DB: DatabaseLike>(
    statement: &Statement,
    schema: &DB,
) -> BTreeSet<String> {
    let mut altering = Altering { schema, relations: BTreeSet::new() };
    match statement {
        Statement::Insert(insert) => {
            if let Some(source) = &insert.source {
                altering.rows(source, Harm::Gained);
            }
            if let Some(OnInsert::OnConflict(conflict)) = &insert.on
                && let OnConflictAction::DoUpdate(update) = &conflict.action
            {
                altering.assignments(&update.assignments);
                altering.picked_by(update.selection.as_ref());
            }
        }
        Statement::Update(update) => {
            altering.assignments(&update.assignments);
            if let Some(
                UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
            ) = &update.from
            {
                altering.joins(from, Harm::Gained);
            }
            altering.picked_by(update.selection.as_ref());
        }
        Statement::Delete(delete) => {
            altering.joins(delete.using.as_deref().unwrap_or_default(), Harm::Gained);
            altering.picked_by(delete.selection.as_ref());
        }
        _ => {}
    }
    altering.relations
}

/// The change missing rows may make to a query or a condition that would
/// alter the write.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Harm {
    /// The query answers a row, or the condition an outcome, it would not.
    Gained,
    /// The query answers a row, or the condition an outcome, no more.
    Lost,
}

impl Harm {
    const fn flipped_if(self, flipped: bool) -> Self {
        match (self, flipped) {
            (Self::Gained, true) => Self::Lost,
            (Self::Lost, true) => Self::Gained,
            (harm, false) => harm,
        }
    }
}

/// Collects the relations [`altering_relations`] answers.
struct Altering<'s, DB> {
    schema: &'s DB,
    relations: BTreeSet<String>,
}

impl<DB: DatabaseLike> Altering<'_, DB> {
    /// Collects every relation `node` reads.
    fn all<N: Walk>(&mut self, node: &N) {
        self.relations.extend(relations_read(node, self.schema));
    }

    fn assignments(&mut self, assignments: &[Assignment]) {
        for assignment in assignments {
            self.all(&assignment.value);
        }
    }

    /// Reads the condition picking the rows a statement writes.
    fn picked_by(&mut self, selection: Option<&Expr>) {
        if let Some(selection) = selection {
            self.condition(selection, true, Harm::Gained);
        }
    }

    /// Reads `condition`, whose being `outcome`, true or false, does `harm`.
    #[cfg_attr(feature = "std", recursive::recursive)]
    fn condition(&mut self, condition: &Expr, outcome: bool, harm: Harm) {
        match condition {
            Expr::Nested(inner) => self.condition(inner, outcome, harm),
            Expr::UnaryOp { op: UnaryOperator::Not, expr } => {
                self.condition(expr, !outcome, harm);
            }
            Expr::BinaryOp { left, op: BinaryOperator::And | BinaryOperator::Or, right } => {
                self.condition(left, outcome, harm);
                self.condition(right, outcome, harm);
            }
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq,
                right,
            } => {
                self.operand(left, harm);
                self.operand(right, harm);
            }
            Expr::Exists { subquery, negated } => {
                self.found(subquery, harm.flipped_if(*negated == outcome));
            }
            Expr::In { expr, target: InTarget::Subquery(subquery), negated, .. } => {
                self.all(expr.as_ref());
                self.rows(subquery, harm.flipped_if(*negated == outcome));
            }
            Expr::AnyOp { left, right, .. } => {
                self.all(left.as_ref());
                self.operand(right, harm.flipped_if(!outcome));
            }
            // A comparison with all of no rows holds.
            Expr::AllOp { left, right, .. } => {
                self.all(left.as_ref());
                self.operand(right, harm.flipped_if(outcome));
            }
            Expr::IsNull { expr, .. } => self.operand(expr, harm.flipped_if(outcome)),
            Expr::IsNotNull { expr, .. } => self.operand(expr, harm.flipped_if(!outcome)),
            other => self.all(other),
        }
    }

    /// Reads an operand of a comparison, or what `ANY` or `ALL` ranges over.
    /// A subquery compared is null where it finds no row, which leaves the
    /// comparison neither true nor false.
    fn operand(&mut self, operand: &Expr, harm: Harm) {
        match operand {
            Expr::Nested(inner) => self.operand(inner, harm),
            Expr::Subquery(query) => self.rows(query, harm),
            other => self.all(other),
        }
    }

    /// Reads `query`, whose rows are used.
    fn rows(&mut self, query: &Query, harm: Harm) {
        // Another row takes the place of a missing one under a limit.
        if query.limit_clause.is_some() || query.fetch.is_some() {
            self.all(query);
        } else {
            self.found(query, harm);
        }
    }

    /// Reads `query`, of which only whether it answers a row matters where it
    /// limits its rows.
    #[cfg_attr(feature = "std", recursive::recursive)]
    fn found(&mut self, query: &Query, harm: Harm) {
        self.set(&query.body, harm);
        // A common table expression reads only those before it, so walking
        // them backwards meets each after everything naming it.
        for cte in query.with.iter().flat_map(|with| with.cte_tables.iter().rev()) {
            self.cte(cte);
        }
    }

    fn cte(&mut self, cte: &Cte) {
        if self.relations.contains(fold(&cte.alias.name).as_str()) {
            self.all(cte.query.as_ref());
        } else {
            self.rows(&cte.query, Harm::Gained);
        }
    }

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn set(&mut self, body: &SetExpr, harm: Harm) {
        match body {
            SetExpr::Select(select) => self.select(select, harm),
            SetExpr::Query(query) => self.rows(query, harm),
            SetExpr::SetOperation { left, op, right, .. } => {
                self.set(left, harm);
                self.set(right, harm.flipped_if(*op == SetOperator::Except));
            }
            SetExpr::Values(rows) => self.all(rows),
            _ => {}
        }
    }

    fn select(&mut self, select: &Select, harm: Harm) {
        let aggregates = select.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }
                    if is_aggregate_or_window_expression(expr)
            )
        });
        if aggregates || select.having.is_some() || matches!(select.distinct, Some(Distinct::On(_)))
        {
            self.all(select);
            return;
        }
        for item in &select.projection {
            self.all(item);
        }
        self.joins(&select.from, harm);
        if let Some(selection) = &select.selection {
            self.condition(selection, true, harm);
        }
    }

    fn joins(&mut self, tables: &[TableWithJoins], harm: Harm) {
        for table in tables {
            self.joined(table, harm);
        }
    }

    fn joined(&mut self, table: &TableWithJoins, harm: Harm) {
        self.factor(&table.relation, harm);
        for (position, join) in table.joins.iter().enumerate() {
            let (pads_left, pads_right) = match &join.join_operator {
                JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => (false, true),
                JoinOperator::Right(_) | JoinOperator::RightOuter(_) => (true, false),
                JoinOperator::FullOuter(_) => (true, true),
                _ => (false, false),
            };
            if pads_left {
                self.all(&table.relation);
                for earlier in &table.joins[..position] {
                    self.all(&earlier.relation);
                }
            }
            if pads_right {
                self.all(&join.relation);
            } else {
                self.factor(&join.relation, harm);
            }
            match &join.join_operator {
                JoinOperator::Join(JoinConstraint::On(on))
                | JoinOperator::Inner(JoinConstraint::On(on)) => self.condition(on, true, harm),
                JoinOperator::Left(JoinConstraint::On(on))
                | JoinOperator::LeftOuter(JoinConstraint::On(on))
                | JoinOperator::Right(JoinConstraint::On(on))
                | JoinOperator::RightOuter(JoinConstraint::On(on))
                | JoinOperator::FullOuter(JoinConstraint::On(on)) => self.all(on),
                _ => {}
            }
        }
    }

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn factor(&mut self, factor: &TableFactor, harm: Harm) {
        match factor {
            TableFactor::Table { .. } if harm == Harm::Lost => self.all(factor),
            TableFactor::Table { name, .. } => {
                let schema = self.schema;
                if let Some(name) = last_ident(name).map(fold)
                    && let Some(view) = schema.views().find(|view| view.stored_view_name() == name)
                {
                    self.rows(view.definition(), harm);
                }
            }
            TableFactor::Derived { subquery, .. } => self.rows(subquery, harm),
            TableFactor::NestedJoin { table_with_joins, .. } => self.joined(table_with_joins, harm),
            _ => {}
        }
    }
}
