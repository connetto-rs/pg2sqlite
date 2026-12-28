//! Which of the roles one translation serves something holds for, and the
//! condition telling them apart on a connection.

use core::ops::ControlFlow;

use sql_traits::utils::walk::{walk, walk_mut};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, Expr, LimitClause, Query, SelectItem, SetExpr, Value, ValueWithSpan,
    Visitor, VisitorMut, helpers::attached_token::AttachedToken,
};
use sqlstate::pg;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        function_helpers::{integer_literal, simple_function_expr, string_literal},
        object_name::last_ident,
        query_builder::single_expr_query,
        translator_impls::{
            expr::{aborting, raised_error},
            plpgsql::may_raise,
            query::limit_parts,
        },
    },
    options::Pg2SqliteOptions,
};

/// The roles something holds for, by their position among the ones the
/// translation serves. A translation naming one role or none holds one
/// position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleSet(Vec<bool>);

impl RoleSet {
    /// The set of the one role a translation serves, holding it when `held`.
    pub(crate) fn single(held: bool) -> Self {
        Self(vec![held])
    }

    /// The set holding none of `served` roles.
    pub(crate) fn empty(served: usize) -> Self {
        Self(vec![false; served])
    }

    /// The set holding each position `held` answers true for, in order.
    pub(crate) fn of(held: impl IntoIterator<Item = bool>) -> Self {
        Self(held.into_iter().collect())
    }

    /// Adds the role at `position`.
    pub(crate) fn insert(&mut self, position: usize) {
        self.0[position] = true;
    }

    /// Whether every role is held.
    pub(crate) fn is_every(&self) -> bool {
        self.0.iter().all(|held| *held)
    }

    /// Whether no role is held.
    pub(crate) fn is_none(&self) -> bool {
        !self.0.iter().any(|held| *held)
    }

    /// Whether the role at `position` is held.
    pub(crate) fn holds(&self, position: usize) -> bool {
        self.0.get(position).copied().unwrap_or(false)
    }

    /// The position of each role held.
    pub(crate) fn held(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().filter(|(_, held)| **held).map(|(position, _)| position)
    }

    /// Whether some role is held by both `self` and `other`.
    pub(crate) fn meets(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).any(|(left, right)| *left && *right)
    }

    /// The set holding no role, over the roles `self` ranges over.
    pub(crate) fn none_of(&self) -> Self {
        Self::empty(self.0.len())
    }

    /// The set holding every role `self` ranges over.
    pub(crate) fn every(&self) -> Self {
        Self(vec![true; self.0.len()])
    }

    /// The roles `self` does not hold.
    pub(crate) fn complement(&self) -> Self {
        Self::of(self.0.iter().map(|held| !held))
    }

    /// The roles `self` or `other` holds.
    pub(crate) fn union(&self, other: &Self) -> Self {
        Self::of(self.0.iter().zip(&other.0).map(|(left, right)| *left || *right))
    }

    /// The roles `self` holds and `other` does not.
    pub(crate) fn without(&self, other: &Self) -> Self {
        Self::of(self.0.iter().zip(&other.0).map(|(left, right)| *left && !*right))
    }
}

/// Whether each role is held by `left` or `right`, `None` holding none.
pub(crate) fn covers_every(left: Option<&RoleSet>, right: Option<&RoleSet>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.union(right).is_every(),
        (Some(held), None) | (None, Some(held)) => held.is_every(),
        (None, None) => false,
    }
}

/// `items` gathered under the equal sets of roles they are paired with, in
/// the order each set first comes, leaving out those paired with no role.
pub(crate) fn by_roles<T>(items: impl IntoIterator<Item = (RoleSet, T)>) -> Vec<(RoleSet, Vec<T>)> {
    let mut gathered: Vec<(RoleSet, Vec<T>)> = Vec::new();
    for (roles, item) in items {
        if roles.is_none() {
            continue;
        }
        match gathered.iter_mut().find(|(listed, _)| *listed == roles) {
            Some((_, listed)) => listed.push(item),
            None => gathered.push((roles, vec![item])),
        }
    }
    gathered
}

/// The failure of a statement run on a connection for which `function`
/// answers no acting role, which is no error of PostgreSQL's and carries no
/// SQLSTATE.
pub(crate) fn no_acting_role(function: &str) -> Expr {
    aborting(&format!("{function}() answers no acting role of the deployment"))
}

/// Whether the role of the connection is among `roles`, as a subquery SQLite
/// evaluates once per statement. A connection whose function answers no
/// acting role fails the statement. `None` without a runtime role function.
pub(crate) fn role_test(roles: &RoleSet, options: &Pg2SqliteOptions) -> Option<Expr> {
    let function = options.get_runtime_role_function()?;
    let deployment = options.get_deployment()?;
    let test = Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(simple_function_expr(function, vec![], None))),
        conditions: deployment
            .acting_roles()
            .zip(&roles.0)
            .map(|(role, held)| {
                CaseWhen {
                    condition: string_literal(role),
                    result: Expr::Value(Value::Boolean(*held).into()),
                }
            })
            .collect(),
        else_result: Some(Box::new(no_acting_role(function))),
    };
    Some(Expr::Subquery(Box::new(single_expr_query(test, Vec::new(), None))))
}

/// The roles `expr` tests the connection for, where [`role_test`] wrote it.
pub(crate) fn tested_roles(expr: &Expr, options: &Pg2SqliteOptions) -> Option<RoleSet> {
    let function = options.get_runtime_role_function()?;
    let Expr::Subquery(query) = expr else { return None };
    let SetExpr::Select(select) = &*query.body else { return None };
    let [SelectItem::UnnamedExpr(Expr::Case { operand: Some(operand), conditions, .. })] =
        select.projection.as_slice()
    else {
        return None;
    };
    let Expr::Function(call) = &**operand else { return None };
    if !select.from.is_empty() || last_ident(&call.name).is_none_or(|name| name.value != function) {
        return None;
    }
    conditions.iter().map(|arm| truth(&arm.result)).collect::<Option<_>>().map(RoleSet)
}

/// The boolean `expr` is written as.
pub(crate) fn truth(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Value(ValueWithSpan { value: Value::Boolean(value), .. }) => Some(*value),
        _ => None,
    }
}

/// [`role_choice`] between a truth value and `otherwise`.
pub(crate) fn role_case(
    roles: &RoleSet,
    answer: bool,
    otherwise: Expr,
    options: &Pg2SqliteOptions,
) -> Expr {
    role_choice(roles, &Expr::Value(Value::Boolean(answer).into()), otherwise, options)
}

/// `answer` on a connection acting as a role of `roles`, `otherwise` on any
/// other, one whose function answers no acting role included. `otherwise`
/// alone without a runtime role function.
pub(crate) fn role_choice(
    roles: &RoleSet,
    answer: &Expr,
    otherwise: Expr,
    options: &Pg2SqliteOptions,
) -> Expr {
    let (Some(function), Some(deployment)) =
        (options.get_runtime_role_function(), options.get_deployment())
    else {
        return otherwise;
    };
    if roles.is_none() {
        return otherwise;
    }
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(simple_function_expr(function, vec![], None))),
        conditions: deployment
            .acting_roles()
            .zip(&roles.0)
            .filter(|(_, listed)| **listed)
            .map(|(role, _)| CaseWhen { condition: string_literal(role), result: answer.clone() })
            .collect(),
        else_result: Some(Box::new(otherwise)),
    }
}

/// `predicate` failing a statement run on a connection for which the runtime
/// role function answers no acting role, whatever rows it passes. `None` for
/// both the predicate and the answer pass every row.
pub(crate) fn for_known_role(predicate: Option<Expr>, options: &Pg2SqliteOptions) -> Option<Expr> {
    let served = options.get_deployment().map_or(0, |deployment| deployment.acting_roles().count());
    match (role_test(&RoleSet(vec![true; served]), options), predicate) {
        (Some(test), Some(predicate)) => Some(both(test, predicate)),
        (test, predicate) => test.or(predicate),
    }
}

/// `test AND condition`.
fn both(test: Expr, condition: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(test),
        op: BinaryOperator::And,
        right: Box::new(match condition {
            Expr::Nested(_) => condition,
            condition => Expr::Nested(Box::new(condition)),
        }),
    }
}

/// `otherwise` where `spared` holds, and whether `condition` does elsewhere,
/// where evaluating `condition` may fail. SQLite evaluates both operands of an
/// `AND` or an `OR` answering a value, and only what it needs of one that is
/// the condition of a `CASE`, whose conditions it meets in order.
fn evaluated_unless(spared: Expr, condition: Expr, otherwise: bool) -> Expr {
    let truth = |value: bool| Expr::Value(Value::Boolean(value).into());
    Expr::Nested(Box::new(Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![
            CaseWhen { condition: spared, result: truth(otherwise) },
            CaseWhen { condition, result: truth(true) },
        ],
        else_result: Some(Box::new(truth(false))),
    }))
}

/// `condition` for the roles in `roles`, and true for every other one.
/// `condition` alone without a runtime role function.
pub(crate) fn unless_roles(roles: &RoleSet, condition: Expr, options: &Pg2SqliteOptions) -> Expr {
    match role_test(&roles.complement(), options) {
        Some(spared) if may_raise(&condition, options) => evaluated_unless(spared, condition, true),
        Some(spared) => {
            Expr::Nested(Box::new(Expr::BinaryOp {
                left: Box::new(spared),
                op: BinaryOperator::Or,
                right: Box::new(condition),
            }))
        }
        None => condition,
    }
}

/// `condition` for the roles in `roles` alone, `None` where nothing narrows
/// it. The caller leaves out what holds for no role.
pub(crate) fn for_roles(
    roles: &RoleSet,
    condition: Option<Expr>,
    options: &Pg2SqliteOptions,
) -> Option<Expr> {
    if roles.is_every() {
        return condition;
    }
    let Some(condition) = condition else { return role_test(roles, options) };
    if may_raise(&condition, options) {
        return Some(match role_test(&roles.complement(), options) {
            Some(spared) => evaluated_unless(spared, condition, false),
            None => condition,
        });
    }
    Some(match role_test(roles, options) {
        Some(test) => both(test, condition),
        None => condition,
    })
}

/// Has SQLite evaluate the operands of each `AND` and `OR` in `expr` in the
/// order they are written, as PostgreSQL does, where one that may fail follows
/// one holding a subquery.
///
/// SQLite evaluates an operand holding a subquery after one holding none, so
/// the operand that may fail is given one that changes no answer. The test
/// that the connection acts as a served role decides no row, so what follows
/// it alone stays as it is.
pub(crate) fn keep_operand_order(expr: &mut Expr, options: &Pg2SqliteOptions) {
    struct Ordered<'a> {
        options: &'a Pg2SqliteOptions,
        known_role: Option<Expr>,
    }

    impl VisitorMut for Ordered<'_> {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::BinaryOp {
                left,
                op: op @ (BinaryOperator::And | BinaryOperator::Or),
                right,
            } = expr
                && !holds_query(right)
                && may_raise(&**right, self.options)
                && holds_query(left)
                && self.known_role.as_ref() != Some(&**left)
            {
                let neutral = neutral_operand(op);
                let operand = core::mem::replace(&mut **right, Expr::Value(Value::Null.into()));
                **right = Expr::Nested(Box::new(Expr::BinaryOp {
                    left: Box::new(operand),
                    op: op.clone(),
                    right: Box::new(neutral),
                }));
            }
            ControlFlow::Continue(())
        }
    }

    let _: ControlFlow<()> =
        walk_mut(expr, &mut Ordered { options, known_role: for_known_role(None, options) });
}

/// The query [`keep_operand_order`] writes beside an operand of `operator`,
/// which changes no answer.
pub(crate) fn neutral_operand(operator: &BinaryOperator) -> Expr {
    let neutral = Expr::Value(Value::Boolean(*operator == BinaryOperator::And).into());
    Expr::Subquery(Box::new(single_expr_query(neutral, Vec::new(), None)))
}

/// Whether `expr` holds a query.
pub(crate) fn holds_query(expr: &Expr) -> bool {
    struct QuerySearch;

    impl Visitor for QuerySearch {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }

    walk(expr, &mut QuerySearch).is_break()
}

/// What a statement refuses roles for before it reads a row, the message each
/// set of roles lacking a privilege gets.
pub(crate) type Refusals = Vec<(RoleSet, String)>;

/// `clause`, a translated `LIMIT` and `OFFSET` or none, failing the statement
/// with the message `refused` gives a role before its first row. SQLite
/// evaluates a `LIMIT` once, ahead of the rows and over an empty relation too.
pub(crate) fn refusing_limit(
    refused: &Refusals,
    clause: Option<LimitClause>,
    options: &Pg2SqliteOptions,
) -> Option<LimitClause> {
    let conditions: Vec<CaseWhen> = refused
        .iter()
        .filter_map(|(roles, message)| {
            Some(CaseWhen {
                condition: role_test(roles, options)?,
                result: raised_error(pg::INSUFFICIENT_PRIVILEGE, message),
            })
        })
        .collect();
    if conditions.is_empty() {
        return clause;
    }
    let (limit, offset, limit_by) = limit_parts(clause);
    let limit = Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions,
        // A negative `LIMIT` reads every row.
        else_result: Some(Box::new(limit.unwrap_or_else(|| integer_literal(-1)))),
    };
    Some(LimitClause::LimitOffset { limit: Some(limit), offset, limit_by })
}
