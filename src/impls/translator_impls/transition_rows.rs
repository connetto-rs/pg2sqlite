//! Statement triggers reading transition tables, run on SQLite as row
//! triggers reading `OLD` and `NEW`.
//!
//! A query reading a transition table once, through selections, projections
//! and inner joins alone, returns over all the changed rows the rows it
//! returns over each changed row alone. Such a body runs once per row with
//! the transition table read as the one row in `OLD` or `NEW`. A join of the
//! old rows to the new ones on the primary key pairs the two versions of a
//! row, which a row trigger holds as `OLD` and `NEW`. A row whose key the
//! write changes is skipped, which is what the join returns for it unless one
//! write moves a key onto a key another row leaves.

use core::ops::ControlFlow;

use sql_traits::{
    structs::ParserDB,
    traits::{ColumnLike, TableLike},
    utils::walk::{walk, walk_mut, walk_relations},
};
use sqlparser::ast::{
    BinaryOperator, CreateTable, CreateTrigger, Expr, GroupByExpr, Ident, Insert, JoinConstraint,
    JoinOperator, ObjectName, ObjectNamePart, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor, TableWithJoins,
    TriggerObject, TriggerObjectKind, TriggerReferencing, TriggerReferencingType, Visitor,
    VisitorMut,
};
use sqlparser_plpgsql::embedded::{Block, NodeKind};

use super::{trigger_row::PseudoRow, trigger_slots::folded_ident};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, impls::object_name::last_ident};

/// Whether `trigger` fires once per row on SQLite, which a row trigger does
/// and a statement trigger reading transition tables does through
/// [`per_row`].
pub(crate) fn runs_per_row(trigger: &CreateTrigger) -> bool {
    is_row_trigger(trigger) || reads_transition_rows(trigger)
}

/// Whether `trigger` is a statement trigger reading transition tables.
pub(crate) fn reads_transition_rows(trigger: &CreateTrigger) -> bool {
    !trigger.referencing.is_empty() && !is_row_trigger(trigger)
}

fn is_row_trigger(trigger: &CreateTrigger) -> bool {
    matches!(
        trigger.trigger_object,
        Some(
            TriggerObjectKind::For(TriggerObject::Row)
                | TriggerObjectKind::ForEach(TriggerObject::Row)
        )
    )
}

/// The row trigger a statement trigger reading transition tables runs as.
pub(crate) struct PerRow {
    /// The body, reading `OLD` and `NEW` in place of the transition tables.
    pub(crate) body: Block,
    /// The conditions every statement of the body filtered on that read
    /// `OLD` and `NEW` alone, which the trigger's `WHEN` tests instead.
    pub(crate) condition: Option<Expr>,
}

/// `block`, the body of the statement trigger function `function` on `table`
/// reading the transition tables `transitions`, as the body of a row trigger
/// reading `OLD` and `NEW` in their place.
///
/// # Errors
///
/// Refuses a body that is not correct once per changed row, and propagates a
/// failing lookup of the table's columns.
pub(crate) fn per_row(
    mut block: Block,
    function: &ObjectName,
    transitions: &[TriggerReferencing],
    table: Option<&CreateTable>,
    schema: &ParserDB,
) -> Result<PerRow, Error> {
    let refuse = |reason: &str| refusal(function, reason);
    let Some(table) = table else { return Err(refuse("fires on a relation that is not a table")) };
    let key: Vec<String> = table
        .primary_key_columns(schema)?
        .map(|column| column.stored_column_name().into_owned())
        .collect();
    let columns: Vec<String> =
        table.columns(schema)?.map(|column| column.stored_column_name().into_owned()).collect();
    if !block.declarations.is_empty() || !block.handlers.is_empty() {
        return Err(refuse("declares variables or handles errors"));
    }
    let transitions: Vec<(String, PseudoRow)> = transitions
        .iter()
        .map(|transition| {
            let row = match transition.refer_type {
                TriggerReferencingType::OldTable => PseudoRow::Old,
                TriggerReferencingType::NewTable => PseudoRow::New,
            };
            (
                last_ident(&transition.transition_relation_name)
                    .map_or_else(String::new, folded_ident),
                row,
            )
        })
        .collect();
    let rows = Rows { transitions: &transitions, key: &key, columns: &columns };
    for node in &mut block.statements {
        match &mut node.kind {
            NodeKind::Statement { statement, into: None } => {
                match statement.as_mut() {
                    Statement::Insert(insert) => rows.lower_insert(insert).map_err(refuse)?,
                    _ => return Err(refuse("runs a statement other than an INSERT")),
                }
            }
            NodeKind::Return { value } => {
                if value.as_deref().is_some_and(|value| rows.reads_transition(value)) {
                    return Err(refuse("returns a value read from a transition table"));
                }
            }
            _ => return Err(refuse("runs a step other than an INSERT or a RETURN")),
        }
    }
    let condition = hoist_shared_filter(&mut block);
    Ok(PerRow { body: block, condition })
}

/// Takes out of the `WHERE` of every `INSERT` of `block` the conjuncts they
/// all test that read `OLD` and `NEW` alone, answering them joined by `AND`.
fn hoist_shared_filter(block: &mut Block) -> Option<Expr> {
    let mut filters: Vec<(&mut Option<Expr>, Vec<Expr>)> = block
        .statements
        .iter_mut()
        .filter_map(|node| filter_of(&mut node.kind))
        .map(|filter| {
            let mut split = Vec::new();
            conjuncts(filter.take(), &mut split);
            (filter, split)
        })
        .collect();
    let ((first_filter, first), rest) = filters.split_first_mut()?;
    let (hoisted, kept): (Vec<Expr>, Vec<Expr>) =
        core::mem::take(first).into_iter().partition(|conjunct| {
            reads_rows_alone(conjunct) && rest.iter().all(|(_, split)| split.contains(conjunct))
        });
    **first_filter = kept.into_iter().reduce(and);
    for (filter, split) in rest {
        split.retain(|conjunct| !hoisted.contains(conjunct));
        **filter = core::mem::take(split).into_iter().reduce(and);
    }
    hoisted.into_iter().reduce(and)
}

/// The `WHERE` of the `SELECT` an `INSERT` step inserts the rows of.
fn filter_of(kind: &mut NodeKind) -> Option<&mut Option<Expr>> {
    let NodeKind::Statement { statement, .. } = kind else { return None };
    let Statement::Insert(insert) = statement.as_mut() else { return None };
    let SetExpr::Select(select) = insert.source.as_deref_mut()?.body.as_mut() else {
        return None;
    };
    Some(&mut select.selection)
}

/// Pushes onto `into` the operands of the `AND`s at the top of `filter`,
/// parentheses dropped.
fn conjuncts(filter: Option<Expr>, into: &mut Vec<Expr>) {
    match filter {
        None => {}
        Some(Expr::Nested(inner)) => conjuncts(Some(*inner), into),
        Some(Expr::BinaryOp { left, op: BinaryOperator::And, right }) => {
            conjuncts(Some(*left), into);
            conjuncts(Some(*right), into);
        }
        Some(conjunct) => into.push(conjunct),
    }
}

/// Whether `condition` reads nothing but fields of `OLD` and `NEW` and the
/// rows themselves, through no call and no subquery, so that testing it once
/// per row tests it as each statement of the body does.
fn reads_rows_alone(condition: &Expr) -> bool {
    walk(condition, &mut RowsAlone).is_continue()
}

/// Breaks at the first call, subquery or read of anything but `OLD` and
/// `NEW`.
struct RowsAlone;

impl Visitor for RowsAlone {
    type Break = ();

    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        let reads_rows = match expr {
            Expr::Function(_) => false,
            Expr::Identifier(ident) => PseudoRow::named(ident).is_some(),
            Expr::CompoundIdentifier(parts) => parts.first().and_then(PseudoRow::named).is_some(),
            _ => true,
        };
        if reads_rows { ControlFlow::Continue(()) } else { ControlFlow::Break(()) }
    }
}

fn refusal(function: &ObjectName, reason: &str) -> Error {
    Error::forward_refusal(format!(
        "a statement trigger has no SQLite equivalent, since SQLite fires a trigger once per row \
         rather than once per statement, and the body of `{function}` {reason}. A statement \
         trigger runs as a row trigger when each statement of its body inserts the rows of a \
         SELECT whose FROM starts with a transition table, the new rows joined to the old ones \
         with USING over the primary key when it reads both, with no aggregate, window, \
         DISTINCT, ORDER BY, LIMIT or outer join, and no other read of a transition table."
    ))
}

/// What a statement trigger's body reads its transition tables as.
struct Rows<'a> {
    /// Each transition table, its folded name and the row it holds.
    transitions: &'a [(String, PseudoRow)],
    /// The stored names of the columns of the table's primary key.
    key: &'a [String],
    /// The stored names of the table's columns.
    columns: &'a [String],
}

impl Rows<'_> {
    /// The row the relation `name` holds when it names a transition table.
    fn transition(&self, name: &ObjectName) -> Option<PseudoRow> {
        let name = folded_ident(last_ident(name)?);
        self.transitions.iter().find(|(transition, _)| *transition == name).map(|(_, row)| *row)
    }

    fn reads_transition(&self, query: &Query) -> bool {
        walk_relations(query, |name| {
            if self.transition(name).is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    }

    /// Whether `factor` reads a transition table, which
    /// [`Self::transition_factor`] takes apart.
    fn is_transition_factor(&self, factor: &TableFactor) -> bool {
        matches!(factor, TableFactor::Table { name, .. } if self.transition(name).is_some())
    }

    /// The row the transition table `factor` reads holds and the name the
    /// query reads it by, `None` for a read naming its columns or taking
    /// arguments.
    fn transition_factor(&self, factor: TableFactor) -> Option<(PseudoRow, Ident)> {
        let TableFactor::Table { mut name, alias, args: None, .. } = factor else { return None };
        let row = self.transition(&name)?;
        match alias {
            Some(alias) if alias.columns.is_empty() => Some((row, alias.name)),
            Some(_) => None,
            None => {
                match name.0.pop()? {
                    ObjectNamePart::Identifier(ident) => Some((row, ident)),
                    ObjectNamePart::Function(_) => None,
                }
            }
        }
    }

    /// Rewrites `insert` to read `OLD` and `NEW` in place of the transition
    /// tables, or answers why it cannot.
    fn lower_insert(&self, insert: &mut Insert) -> Result<(), &'static str> {
        if insert.on.is_some() || insert.returning.is_some() || !insert.assignments.is_empty() {
            return Err("inserts with ON CONFLICT or RETURNING");
        }
        let Some(query) = insert.source.as_deref_mut() else {
            return Err("inserts rows read from no transition table");
        };
        if query.with.is_some()
            || query.order_by.is_some()
            || query.limit_clause.is_some()
            || query.fetch.is_some()
            || !query.locks.is_empty()
            || query.for_clause.is_some()
            || query.settings.is_some()
            || query.format_clause.is_some()
            || !query.pipe_operators.is_empty()
        {
            return Err("orders, limits or names a common table expression in an INSERT");
        }
        let SetExpr::Select(select) = query.body.as_mut() else {
            return Err("inserts rows that are not one SELECT");
        };
        self.lower_select(select)
    }

    fn lower_select(&self, select: &mut Select) -> Result<(), &'static str> {
        selects_rows_alone(select)?;
        let Transitions { aliases, merged, conditions } = self.take_transitions(select)?;
        let mut reads = Reads {
            aliases: &aliases,
            merged: &merged,
            single: (aliases.len() == 1 && select.from.is_empty()).then(|| aliases[0].0),
            rows: self,
            depth: 0,
        };
        reads.unstar(&mut select.projection)?;
        let mut condition = conditions.into_iter().chain(select.selection.take()).reduce(and);
        if let ControlFlow::Break(reason) = walk_mut(select, &mut reads) {
            return Err(reason);
        }
        if let Some(condition) = condition.as_mut()
            && let ControlFlow::Break(reason) = walk_mut(condition, &mut reads)
        {
            return Err(reason);
        }
        let versions = merged.into_iter().map(|column| {
            let old = vec![Ident::new(PseudoRow::Old.keyword()), column.clone()];
            let new = vec![Ident::new(PseudoRow::New.keyword()), column];
            Expr::BinaryOp {
                left: Box::new(Expr::CompoundIdentifier(old)),
                op: BinaryOperator::Eq,
                right: Box::new(Expr::CompoundIdentifier(new)),
            }
        });
        select.selection = versions.chain(condition).reduce(and);
        Ok(())
    }

    /// Takes the transition tables out of the `FROM` of `select`, leaving the
    /// other relations it reads, each joined as a cross join.
    fn take_transitions(&self, select: &mut Select) -> Result<Transitions, &'static str> {
        let mut from = core::mem::take(&mut select.from).into_iter();
        let Some(TableWithJoins { relation, joins }) = from.next() else {
            return Err("inserts rows read from no transition table");
        };
        let Some(first) = self.transition_factor(relation) else {
            return Err("reads rows whose FROM does not start with a transition table");
        };
        let mut joins = joins.into_iter().peekable();
        let mut aliases = vec![first];
        let mut merged = Vec::new();
        if let Some(join) = joins.next_if(|join| self.is_transition_factor(&join.relation)) {
            let (JoinOperator::Join(JoinConstraint::Using(using))
            | JoinOperator::Inner(JoinConstraint::Using(using))) = join.join_operator
            else {
                return Err("joins its transition tables other than with USING");
            };
            let Some(second) = self.transition_factor(join.relation) else {
                return Err("reads a transition table naming its columns");
            };
            merged = using
                .into_iter()
                .filter_map(|mut column| {
                    match column.0.pop()? {
                        ObjectNamePart::Identifier(ident) => Some(ident),
                        ObjectNamePart::Function(_) => None,
                    }
                })
                .collect();
            let pairs_versions = second.0 != aliases[0].0
                && !self.key.is_empty()
                && self
                    .key
                    .iter()
                    .all(|column| merged.iter().any(|ident| folded_ident(ident) == *column));
            if !pairs_versions {
                return Err("joins its transition tables on other than the primary key");
            }
            aliases.push(second);
        }
        let mut conditions = Vec::new();
        for join in joins {
            match join.join_operator {
                JoinOperator::Join(JoinConstraint::On(on))
                | JoinOperator::Inner(JoinConstraint::On(on)) => conditions.push(on),
                JoinOperator::Join(JoinConstraint::None)
                | JoinOperator::Inner(JoinConstraint::None)
                | JoinOperator::CrossJoin(JoinConstraint::None) => {}
                _ => return Err("joins another relation other than with an inner join"),
            }
            select.from.push(TableWithJoins { relation: join.relation, joins: Vec::new() });
        }
        select.from.extend(from);
        Ok(Transitions { aliases, merged, conditions })
    }
}

/// The transition tables a query reads, taken out of its `FROM`.
struct Transitions {
    /// The row each transition table holds, under the name the query reads it
    /// by.
    aliases: Vec<(PseudoRow, Ident)>,
    /// The columns the `USING` join of the old rows to the new ones merges.
    merged: Vec<Ident>,
    /// The conditions of the inner joins of the other relations.
    conditions: Vec<Expr>,
}

/// Refuses a `select` whose rows depend on other rows it reads, through
/// grouping, aggregation, windows, deduplication or ordering.
fn selects_rows_alone(select: &Select) -> Result<(), &'static str> {
    let grouped = !matches!(&select.group_by, GroupByExpr::Expressions(by, modifiers)
            if by.is_empty() && modifiers.is_empty());
    if select.distinct.is_some()
        || select.top.is_some()
        || select.into.is_some()
        || select.exclude.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
        || !select.connect_by.is_empty()
        || grouped
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
        || select.having.is_some()
        || !select.named_window.is_empty()
        || select.qualify.is_some()
        || select.value_table_mode.is_some()
    {
        return Err("groups, deduplicates or orders the rows it reads");
    }
    let aggregates = select.projection.iter().any(|item| {
        match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                super::query::is_aggregate_or_window_expression(expr)
            }
            _ => false,
        }
    }) || select
        .selection
        .as_ref()
        .is_some_and(super::query::is_aggregate_or_window_expression);
    if aggregates {
        return Err("aggregates the rows it reads");
    }
    Ok(())
}

impl Reads<'_> {
    /// Rewrites each `*` of `projection` reading a transition table into the
    /// row it holds.
    fn unstar(&self, projection: &mut [SelectItem]) -> Result<(), &'static str> {
        for item in projection {
            match item {
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    _,
                ) => {
                    if let [part] = name.0.as_slice()
                        && let Some(row) = part.as_ident().and_then(|ident| self.alias(ident))
                    {
                        *name = ObjectName::from(vec![Ident::new(row.keyword())]);
                    }
                }
                SelectItem::Wildcard(options) => {
                    let Some(row) = self.single else {
                        return Err("reads * over more than one relation");
                    };
                    *item = SelectItem::QualifiedWildcard(
                        SelectItemQualifiedWildcardKind::ObjectName(ObjectName::from(vec![
                            Ident::new(row.keyword()),
                        ])),
                        core::mem::take(options),
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// `left AND right`, each operand parenthesized unless it binds tighter
/// already, since the tree prints without the parentheses it was read with.
fn and(left: Expr, right: Expr) -> Expr {
    let grouped = |operand: Expr| {
        match operand {
            Expr::Nested(_)
            | Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Value(_)
            | Expr::BinaryOp { op: BinaryOperator::And, .. } => operand,
            operand => Expr::Nested(Box::new(operand)),
        }
    };
    Expr::BinaryOp {
        left: Box::new(grouped(left)),
        op: BinaryOperator::And,
        right: Box::new(grouped(right)),
    }
}

/// Rewrites the reads of a transition table's rows in one query into reads
/// of `OLD` and `NEW`.
struct Reads<'a> {
    /// The row each transition table the query reads holds, under the name
    /// the query reads it by.
    aliases: &'a [(PseudoRow, Ident)],
    /// The columns a `USING` join merges.
    merged: &'a [Ident],
    /// The row of the only relation the query reads, which an unqualified
    /// column reads.
    single: Option<PseudoRow>,
    rows: &'a Rows<'a>,
    /// How many queries deep the visit is.
    depth: usize,
}

impl Reads<'_> {
    fn alias(&self, ident: &Ident) -> Option<PseudoRow> {
        let name = folded_ident(ident);
        self.aliases.iter().find(|(_, alias)| folded_ident(alias) == name).map(|(row, _)| *row)
    }

    fn reads_row(&self, ident: &Ident) -> bool {
        PseudoRow::named(ident).is_some() && self.alias(ident).is_none()
    }
}

impl VisitorMut for Reads<'_> {
    type Break = &'static str;

    fn pre_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Self::Break> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Self::Break> {
        let (name, alias) = match factor {
            TableFactor::Table { name, alias, .. } => (Some(&*name), alias.as_ref()),
            TableFactor::Derived { alias, .. } => (None, alias.as_ref()),
            _ => (None, None),
        };
        if name.is_some_and(|name| self.rows.transition(name).is_some()) {
            return ControlFlow::Break("reads a transition table more than once");
        }
        if alias.is_some_and(|alias| self.alias(&alias.name).is_some()) {
            return ControlFlow::Break("names another relation as it names a transition table");
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::CompoundIdentifier(parts) => {
                if let Some(row) = parts.first().and_then(|first| self.alias(first)) {
                    parts[0] = Ident::new(row.keyword());
                } else if parts.first().is_some_and(|first| self.reads_row(first)) {
                    return ControlFlow::Break(
                        "reads OLD or NEW, which a statement trigger holds as NULL",
                    );
                }
            }
            Expr::Identifier(ident) => {
                if let Some(row) = self.alias(ident) {
                    *expr = Expr::Identifier(Ident::new(row.keyword()));
                } else if self.reads_row(ident) {
                    return ControlFlow::Break(
                        "reads OLD or NEW, which a statement trigger holds as NULL",
                    );
                } else if self.depth == 0 {
                    let name = folded_ident(ident);
                    let row = if self.merged.iter().any(|column| folded_ident(column) == name) {
                        Some(PseudoRow::New)
                    } else if self.rows.columns.contains(&name) {
                        match self.single {
                            Some(row) => Some(row),
                            None => {
                                return ControlFlow::Break(
                                    "reads a column of a transition table without naming the table",
                                );
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(row) = row {
                        let column = core::mem::replace(ident, Ident::new(""));
                        *expr = Expr::CompoundIdentifier(vec![Ident::new(row.keyword()), column]);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}
