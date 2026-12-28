//! Role tests an enclosing role test already decides.
//!
//! The rows another table's policies show are written into a condition whose
//! role arms are written already, so they hold an arm for each role served
//! where only the roles of the enclosing arm can reach them.

use alloc::rc::Rc;
use core::ops::ControlFlow;

use sql_traits::utils::walk::{Walk, WalkMut, walk_mut};
use sqlparser::ast::{BinaryOperator, CaseWhen, Expr, Value, VisitorMut};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        role_set::{RoleSet, holds_query, tested_roles, truth},
        translator_impls::plpgsql::may_raise_beside,
    },
    options::Pg2SqliteOptions,
};

/// Writes each role test of `node` an enclosing one decides as its answer,
/// and what combines it as what is left. A test under no other one stays, so
/// a connection acting as no served role fails there.
pub(crate) fn decide_nested_tests<N: WalkMut>(node: &mut N, options: &Pg2SqliteOptions) {
    let _: ControlFlow<()> = walk_mut(
        node,
        &mut NestedTests {
            options,
            entering: Vec::new(),
            entered: Vec::new(),
            operands: Vec::new(),
        },
    );
}

/// The roles an expression is reached by.
#[derive(Clone)]
struct Reach {
    /// The ones its answer matters to.
    judged: Rc<RoleSet>,
    /// The ones SQLite may evaluate it for. It evaluates both operands of an
    /// `AND` and an `OR` answering a value, and may fill the set an `IN` reads
    /// before the conditions beside it, so only a `CASE` spares a role.
    run: Rc<RoleSet>,
}

impl Reach {
    /// `outer` without the roles in `excluded`, which are spared the
    /// evaluation too when `spared`.
    fn without(outer: Option<&Self>, excluded: &RoleSet, spared: bool) -> Self {
        let left = |roles: Option<&RoleSet>| {
            Rc::new(roles.map_or_else(|| excluded.complement(), |roles| roles.without(excluded)))
        };
        Self {
            judged: left(outer.map(|outer| &*outer.judged)),
            run: match outer {
                _ if spared => left(outer.map(|outer| &*outer.run)),
                Some(outer) => Rc::clone(&outer.run),
                None => Rc::new(excluded.every()),
            },
        }
    }
}

/// What a role test answers the roles reaching it.
struct Decided {
    answer: bool,
    /// Whether it answers so for every role it may be evaluated for.
    for_all: bool,
}

struct NestedTests<'a> {
    options: &'a Pg2SqliteOptions,
    /// The expressions about to be visited under a reach of their own, by
    /// address.
    entering: Vec<(usize, Reach)>,
    /// The ones being visited, innermost last.
    entered: Vec<(usize, Reach)>,
    /// The role tests decided along with what they are an operand of.
    operands: Vec<usize>,
}

impl NestedTests<'_> {
    fn reach(&self) -> Option<&Reach> {
        self.entered.last().map(|(_, reach)| reach)
    }

    /// What `test` answers under `reach`, `None` for one that is no role test
    /// or answers its roles differently.
    fn decided(&self, test: &Expr, reach: Option<&Reach>) -> Option<Decided> {
        if let Some(answer) = truth(test) {
            return Some(Decided { answer, for_all: true });
        }
        let reach = reach?;
        let roles = tested_roles(test, self.options)?;
        let answers = |reaching: &RoleSet| {
            if !reaching.meets(&roles) {
                Some(false)
            } else if reaching.without(&roles).is_none() {
                Some(true)
            } else {
                None
            }
        };
        let answer = answers(&reach.judged)?;
        Some(Decided { answer, for_all: answers(&reach.run) == Some(answer) })
    }

    /// Whether `exposed` is evaluated as before without the `test` beside it.
    /// One that may fail stays spared the other roles, and keeps a query,
    /// ahead of which SQLite evaluates the operands holding none.
    fn may_drop<'e>(
        &self,
        test: &Expr,
        decided: &Decided,
        exposed: &(impl Iterator<Item = &'e Expr> + Clone),
    ) -> bool {
        truth(test).is_some()
            || !exposed.clone().any(|expr| self.may_raise(expr))
            || (decided.for_all && exposed.clone().any(holds_query))
    }

    fn may_raise<N: Walk>(&self, node: &N) -> bool {
        may_raise_beside(node, self.options, |expr| tested_roles(expr, self.options).is_some())
    }

    /// What is left of `left` and `right` joined by an `AND`, or by an `OR`
    /// when not `both`.
    fn joined(&self, left: &mut Expr, right: &mut Expr, both: bool) -> Option<Expr> {
        for left_tested in [true, false] {
            let (test, other) =
                if left_tested { (&*left, &mut *right) } else { (&*right, &mut *left) };
            let Some(decided) = self.decided(test, self.reach()) else { continue };
            if decided.answer != both {
                return Some(boolean(decided.answer));
            }
            if self.may_drop(test, &decided, &core::iter::once(&*other)) {
                return Some(taken(other));
            }
        }
        None
    }

    /// Leaves out the arms of a `CASE` no reaching role takes and those after
    /// one they all take, answering what is left when that is no `CASE`.
    fn cased(
        &self,
        conditions: &mut Vec<CaseWhen>,
        else_result: &mut Option<Box<Expr>>,
    ) -> Option<Expr> {
        let mut reach = self.reach().cloned();
        let mut position = 0;
        while let Some(arm) = conditions.get(position) {
            let decided = self.decided(&arm.condition, reach.as_ref());
            if let Some(decided) = decided {
                if decided.answer {
                    if self.may_drop(&arm.condition, &decided, &core::iter::once(&arm.result)) {
                        *else_result = Some(Box::new(taken(&mut conditions[position].result)));
                        conditions.truncate(position);
                    }
                    break;
                }
                let spared = {
                    let later = conditions[position + 1..]
                        .iter()
                        .flat_map(|arm| [&arm.condition, &arm.result])
                        .chain(else_result.as_deref());
                    self.may_drop(&arm.condition, &decided, &later)
                };
                if spared {
                    conditions.remove(position);
                    continue;
                }
            }
            if let Some(roles) = tested_roles(&arm.condition, self.options) {
                reach = Some(Reach::without(reach.as_ref(), &roles, true));
            }
            position += 1;
        }
        conditions.is_empty().then(|| {
            else_result.as_mut().map_or_else(|| Expr::Value(Value::Null.into()), |last| taken(last))
        })
    }
}

impl VisitorMut for NestedTests<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let at = place(expr);
        if let Some(position) = self.entering.iter().rposition(|(entering, _)| *entering == at) {
            let entered = self.entering.swap_remove(position);
            self.entered.push(entered);
        }
        match expr {
            Expr::BinaryOp { left, op: op @ (BinaryOperator::And | BinaryOperator::Or), right } => {
                if let Some(roles) = tested_roles(left, self.options) {
                    let excluded =
                        if *op == BinaryOperator::And { roles.complement() } else { roles };
                    let reach = Reach::without(self.reach(), &excluded, false);
                    self.entering.push((place(right), reach));
                    self.operands.push(place(left));
                }
                if tested_roles(right, self.options).is_some() {
                    self.operands.push(place(right));
                }
            }
            Expr::Case { operand: None, conditions, else_result, .. } => {
                let mut reach = self.reach().cloned();
                for arm in conditions {
                    if let Some(roles) = tested_roles(&arm.condition, self.options) {
                        self.operands.push(place(&arm.condition));
                        let taking = Reach::without(reach.as_ref(), &roles.complement(), true);
                        self.entering.push((place(&arm.result), taking));
                        reach = Some(Reach::without(reach.as_ref(), &roles, true));
                    } else if let Some(reach) = &reach {
                        self.entering.push((place(&arm.condition), reach.clone()));
                        self.entering.push((place(&arm.result), reach.clone()));
                    }
                }
                if let (Some(last), Some(reach)) = (else_result, reach) {
                    self.entering.push((place(last), reach));
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let at = place(expr);
        let left = match expr {
            Expr::Nested(inner) => truth(inner).map(boolean),
            Expr::BinaryOp { left, op: op @ (BinaryOperator::And | BinaryOperator::Or), right } => {
                self.joined(left, right, *op == BinaryOperator::And)
            }
            Expr::Case { operand: None, conditions, else_result, .. } => {
                self.cased(conditions, else_result)
            }
            Expr::Subquery(_) => {
                if let Some(position) = self.operands.iter().rposition(|operand| *operand == at) {
                    self.operands.swap_remove(position);
                    None
                } else {
                    self.decided(expr, self.reach())
                        .filter(|decided| decided.for_all)
                        .map(|decided| boolean(decided.answer))
                }
            }
            _ => None,
        };
        if self.entered.last().is_some_and(|(entered, _)| *entered == at) {
            self.entered.pop();
        }
        if let Some(left) = left {
            *expr = left;
        }
        ControlFlow::Continue(())
    }
}

/// The address of `expr`, which its parent keeps until it is visited itself.
fn place(expr: &Expr) -> usize {
    core::ptr::from_ref(expr).addr()
}

fn boolean(value: bool) -> Expr {
    Expr::Value(Value::Boolean(value).into())
}

fn taken(expr: &mut Expr) -> Expr {
    core::mem::replace(expr, Expr::Value(Value::Null.into()))
}
