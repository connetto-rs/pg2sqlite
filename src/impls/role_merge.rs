//! One copy of what the conditions of different acting roles have in common.
//!
//! SQLite numbers the cursors of a trigger over its whole program, and before
//! 3.55.0 refuses one numbering a cursor past 1000, so a guard repeating a
//! condition for each role runs out of them.

use core::{cell::Ref, ops::ControlFlow};

use sql_traits::utils::walk::{WalkMut, walk_relations, walk_relations_mut};
use sqlparser::ast::{BinaryOperator, Expr, Ident, ObjectName, Query, Statement};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        role_arms::{self, Arm},
        role_set::{RoleSet, for_roles, joined_in_order, unless_roles},
        translator_impls::definer_helper::SharedSets,
    },
    options::TranslationContext,
    script::HelperFunction,
};

/// `terms`, conditions each binding a set of roles, with those that no role
/// is bound by two of and that have the same shape, or operands in common,
/// written once.
pub(crate) fn merged<DB: sql_traits::traits::DatabaseLike>(
    terms: Vec<(RoleSet, Expr)>,
    options: &TranslationContext<'_, DB>,
) -> Vec<(RoleSet, Expr)> {
    let terms: Vec<_> = terms.into_iter().filter(|(roles, _)| !roles.is_none()).collect();
    if options.get_runtime_role_function().is_none() || terms.len() < 2 {
        return terms;
    }
    let sources = Sources { known: options.helper_functions().len(), options };
    let mut nodes: Vec<Node> = Vec::new();
    for (roles, term) in terms {
        let term = Node::whole(roles, term, &sources);
        let place = nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| !node.roles.meets(&term.roles))
            .find_map(|(position, node)| Some((position, node.absorbing(&term, &sources)?)));
        match place {
            Some((position, node)) => nodes[position] = node,
            None => nodes.push(term),
        }
    }
    nodes.into_iter().map(|node| (node.roles.clone(), node.written(&sources))).collect()
}

/// What the relations the conditions read answer.
struct Sources<'c, 'o, DB: sql_traits::traits::DatabaseLike> {
    /// How many helper functions the conditions may read, the ones recorded
    /// before the merge.
    known: usize,
    options: &'c TranslationContext<'o, DB>,
}

impl<DB: sql_traits::traits::DatabaseLike> Sources<'_, '_, DB> {
    fn function(&self, name: &str) -> Option<Ref<'_, HelperFunction>> {
        Ref::filter_map(self.options.helper_functions(), |functions| {
            functions.iter().take(self.known).find(|function| function.name == name)
        })
        .ok()
    }

    fn sets(&self) -> Option<&SharedSets> {
        self.options.shared_sets()
    }

    /// Whether `name` is a helper function or a set of the enclosing guard.
    fn holds(&self, name: &str) -> bool {
        self.function(name).is_some() || self.sets().is_some_and(|sets| sets.holds(name))
    }

    /// Whether one relation can answer the roles reading `left` what it does
    /// and the ones reading `right` what that does.
    fn alike(&self, left: &str, right: &str) -> bool {
        if left == right {
            return true;
        }
        if let (Some(left), Some(right)) = (self.function(left), self.function(right)) {
            return left.parameters == right.parameters && left.columns == right.columns;
        }
        let Some(((left_columns, left), (right_columns, right))) =
            self.sets().and_then(|sets| Some((sets.set(left)?, sets.set(right)?)))
        else {
            return false;
        };
        // The roles reading the sets do not matter to the comparison.
        let none = RoleSet::empty(0);
        left_columns == right_columns
            && Shape::of(left, &none, self).alike(&Shape::of(right, &none, self), self)
    }

    /// The relation answering each set of roles of `read` what its own does.
    fn one(&self, read: Read) -> String {
        let Read(mut by) = read;
        if by.len() == 1 {
            return by.swap_remove(0).1;
        }
        let functions: Option<Vec<_>> =
            by.iter().map(|(roles, name)| Some((roles, self.function(name)?))).collect();
        if let Some(functions) = functions {
            let (_, first) = &functions[0];
            // The hash ends the name after the helper's own.
            let helper = first.name.rsplit_once('_').map_or(&*first.name, |(helper, _)| helper);
            let helper = helper.to_owned();
            let (parameters, columns) = (first.parameters.clone(), first.columns.clone());
            let bodies = functions
                .iter()
                .filter_map(|(roles, function)| {
                    match &function.body {
                        Statement::Query(body) => {
                            Some(((*roles).clone(), Arm::Answer((**body).clone())))
                        }
                        _ => None,
                    }
                })
                .collect();
            drop(functions);
            return self.options.record_helper_function(
                &helper,
                parameters,
                columns,
                role_arms::united(bodies, self.options),
            );
        }
        let sets = self.sets().expect("a relation read is a helper function or a set");
        let mut shapes = by.into_iter().filter_map(|(roles, name)| {
            let (columns, query) = sets.set(&name)?;
            Some((columns, Shape::of(query, &roles, self)))
        });
        let (columns, mut shape) = shapes.next().expect("a set is read");
        for (_, other) in shapes {
            shape.absorb(&other);
        }
        let query: Query = shape.written(self);
        sets.item(&columns, query).value
    }
}

/// The relation each set of roles reads at one place.
#[derive(Clone)]
struct Read(Vec<(RoleSet, String)>);

impl Read {
    fn absorb(&mut self, other: &Self) {
        for (roles, name) in &other.0 {
            match self.0.iter_mut().find(|(_, listed)| listed == name) {
                Some((listed, _)) => *listed = listed.union(roles),
                None => self.0.push((roles.clone(), name.clone())),
            }
        }
    }
}

/// A condition or a query with the name of each helper and set it reads left
/// empty, a name nothing else has, beside what is read there, in the order
/// the walk of its relations meets them.
#[derive(Clone)]
struct Shape<N> {
    blank: N,
    reads: Vec<Read>,
}

impl<N: WalkMut + PartialEq> Shape<N> {
    /// The shape of `node`, read by `roles`.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        mut node: N,
        roles: &RoleSet,
        sources: &Sources<'_, '_, DB>,
    ) -> Self {
        let mut reads = Vec::new();
        let _: ControlFlow<()> = walk_relations_mut(&mut node, |relation| {
            if let Some(name) = only_name(relation).filter(|name| sources.holds(name)) {
                reads.push(Read(vec![(roles.clone(), name.to_owned())]));
                *relation = named(String::new());
            }
            ControlFlow::Continue(())
        });
        Self { blank: node, reads }
    }

    fn alike<DB: sql_traits::traits::DatabaseLike>(
        &self,
        other: &Self,
        sources: &Sources<'_, '_, DB>,
    ) -> bool {
        self.reads.len() == other.reads.len()
            && self.blank == other.blank
            && self.reads.iter().zip(&other.reads).all(|(left, right)| {
                left.0
                    .iter()
                    .all(|(_, left)| right.0.iter().all(|(_, right)| sources.alike(left, right)))
            })
    }

    /// Whether `other` reads the same relations at the same places.
    fn equals(&self, other: &Self) -> bool {
        let same = |(left, right): (&Read, &Read)| {
            left.0.iter().map(|(_, name)| name).eq(right.0.iter().map(|(_, name)| name))
        };
        self.reads.len() == other.reads.len()
            && self.reads.iter().zip(&other.reads).all(same)
            && self.blank == other.blank
    }

    /// Reads for the roles of `other`, a shape alike, what it does.
    fn absorb(&mut self, other: &Self) {
        for (read, other) in self.reads.iter_mut().zip(&other.reads) {
            read.absorb(other);
        }
    }

    fn written<DB: sql_traits::traits::DatabaseLike>(self, sources: &Sources<'_, '_, DB>) -> N {
        let Self { mut blank, reads } = self;
        let mut reads = reads.into_iter();
        let _: ControlFlow<()> = walk_relations_mut(&mut blank, |relation| {
            if only_name(relation).is_some_and(str::is_empty)
                && let Some(read) = reads.next()
            {
                *relation = named(sources.one(read));
            }
            ControlFlow::Continue(())
        });
        blank
    }
}

/// The name of `relation` where it has one part.
fn only_name(relation: &ObjectName) -> Option<&str> {
    match relation.0.as_slice() {
        [part] => part.as_ident().map(|ident| &*ident.value),
        _ => None,
    }
}

fn named(name: String) -> ObjectName {
    ObjectName::from(vec![Ident::new(name)])
}

/// A condition binding `roles`.
#[derive(Clone)]
struct Node {
    roles: RoleSet,
    condition: Condition,
}

#[derive(Clone)]
enum Condition {
    Whole(Box<Shape<Expr>>),
    /// The operands of an `AND` or an `OR`, each for some of the roles.
    List(BinaryOperator, Vec<Node>),
}

impl Node {
    fn whole<DB: sql_traits::traits::DatabaseLike>(
        roles: RoleSet,
        condition: Expr,
        sources: &Sources<'_, '_, DB>,
    ) -> Self {
        let shape = Shape::of(condition, &roles, sources);
        Self { roles, condition: Condition::Whole(Box::new(shape)) }
    }

    /// The operands of the condition, where it is an `AND` or an `OR`.
    fn operands(&self) -> Option<(BinaryOperator, Vec<Self>)> {
        let shape = match &self.condition {
            Condition::List(operator, operands) => {
                return Some((operator.clone(), operands.clone()));
            }
            Condition::Whole(shape) => shape,
        };
        let mut expression = &shape.blank;
        while let Expr::Nested(inner) = expression {
            expression = inner;
        }
        let Expr::BinaryOp { op: operator @ (BinaryOperator::And | BinaryOperator::Or), .. } =
            expression
        else {
            return None;
        };
        let mut reads = shape.reads.iter();
        let mut operands = Vec::new();
        let mut left = vec![expression];
        while let Some(expression) = left.pop() {
            match expression {
                Expr::BinaryOp { left: first, op, right: second } if op == operator => {
                    left.push(second);
                    left.push(first);
                }
                operand => {
                    let mut count = 0;
                    let _: ControlFlow<()> = walk_relations(operand, |relation| {
                        count += usize::from(only_name(relation).is_some_and(str::is_empty));
                        ControlFlow::Continue(())
                    });
                    operands.push(Self {
                        roles: self.roles.clone(),
                        condition: Condition::Whole(Box::new(Shape {
                            blank: operand.clone(),
                            reads: reads.by_ref().take(count).cloned().collect(),
                        })),
                    });
                }
            }
        }
        Some((operator.clone(), operands))
    }

    /// The condition holding the roles of `self` to what it does and the
    /// ones of `other`, none of them the same, to what that does. `None`
    /// where the two have nothing in common.
    fn absorbing<DB: sql_traits::traits::DatabaseLike>(
        &self,
        other: &Self,
        sources: &Sources<'_, '_, DB>,
    ) -> Option<Self> {
        let roles = self.roles.union(&other.roles);
        if let (Condition::Whole(shape), Condition::Whole(with)) =
            (&self.condition, &other.condition)
            && shape.alike(with, sources)
        {
            let mut shape = shape.clone();
            shape.absorb(with);
            return Some(Self { roles, condition: Condition::Whole(shape) });
        }
        let (operator, mut operands) = self.operands()?;
        let (with, others) = other.operands()?;
        if operator != with {
            return None;
        }
        // An operand may keep a later one from failing, so each role keeps
        // its own in order.
        let mut from = 0;
        let mut shared = false;
        for operand in others {
            let place = operand.place_among(&operands[from..], sources);
            if let Some((position, merged)) = place {
                from += position;
                operands[from] = merged;
                shared = true;
            } else {
                operands.insert(from, operand);
            }
            from += 1;
        }
        shared.then_some(Self { roles, condition: Condition::List(operator, operands) })
    }

    /// The position in `operands` of the one closest to `self`, and the two
    /// merged.
    fn place_among<DB: sql_traits::traits::DatabaseLike>(
        &self,
        operands: &[Self],
        sources: &Sources<'_, '_, DB>,
    ) -> Option<(usize, Self)> {
        let whole = |node: &Self| {
            match &node.condition {
                Condition::Whole(shape) => Some(shape.clone()),
                Condition::List(..) => None,
            }
        };
        let equal = whole(self).and_then(|own| {
            operands.iter().position(|node| whole(node).is_some_and(|shape| shape.equals(&own)))
        });
        let alike = || {
            let own = whole(self)?;
            operands
                .iter()
                .position(|node| whole(node).is_some_and(|shape| shape.alike(&own, sources)))
        };
        if let Some(position) = equal.or_else(alike) {
            return Some((position, operands[position].absorbing(self, sources)?));
        }
        operands
            .iter()
            .enumerate()
            .find_map(|(position, node)| Some((position, node.absorbing(self, sources)?)))
    }

    fn written<DB: sql_traits::traits::DatabaseLike>(self, sources: &Sources<'_, '_, DB>) -> Expr {
        let (operator, operands) = match self.condition {
            Condition::Whole(shape) => return shape.written(sources),
            Condition::List(operator, operands) => (operator, operands),
        };
        let operands = operands
            .into_iter()
            .map(|operand| {
                let roles = operand.roles.clone();
                let condition = operand.written(sources);
                if roles == self.roles {
                    condition
                } else if operator == BinaryOperator::And {
                    unless_roles(&roles, condition, sources.options)
                } else {
                    let condition = for_roles(&roles, Some(condition), sources.options);
                    condition.expect("a condition stays one for some roles")
                }
            })
            .collect();
        Expr::Nested(Box::new(
            joined_in_order(operands, &operator, sources.options).expect("a list holds operands"),
        ))
    }
}
