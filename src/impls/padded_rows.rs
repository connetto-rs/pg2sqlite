//! The relations whose rows an outer join fills with `NULL`.

use sqlparser::ast::{JoinOperator, TableFactor, TableWithJoins};

use crate::impls::column_access::exposed_name;

/// Whether `operator` answers a row of `NULL`s for its left side, and for its
/// right side, where the other side matched nothing.
pub(crate) fn padded_sides(operator: &JoinOperator) -> (bool, bool) {
    match operator {
        JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => (false, true),
        JoinOperator::Right(_) | JoinOperator::RightOuter(_) => (true, false),
        JoinOperator::FullOuter(_) => (true, true),
        _ => (false, false),
    }
}

/// Whether an outer join of `from` pads the relation exposed as `relation`.
/// Case is ignored, so of two names differing in case alone either answers.
pub(crate) fn pads(from: &[TableWithJoins], relation: &str) -> bool {
    from.iter().any(|tree| tree_pads(tree, relation))
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn tree_pads(tree: &TableWithJoins, relation: &str) -> bool {
    let mut in_left = holds(&tree.relation, relation);
    for join in &tree.joins {
        let (left, right) = padded_sides(&join.join_operator);
        let in_right = holds(&join.relation, relation);
        if (left && in_left) || (right && in_right) {
            return true;
        }
        in_left |= in_right;
    }
    core::iter::once(&tree.relation).chain(tree.joins.iter().map(|join| &join.relation)).any(
        |factor| {
            matches!(factor, TableFactor::NestedJoin { table_with_joins, .. }
                if tree_pads(table_with_joins, relation))
        },
    )
}

/// Whether `factor` exposes `relation`, itself or inside its parentheses.
#[cfg_attr(feature = "std", recursive::recursive)]
fn holds(factor: &TableFactor, relation: &str) -> bool {
    if exposed_name(factor).is_some_and(|name| name.value.eq_ignore_ascii_case(relation)) {
        return true;
    }
    let TableFactor::NestedJoin { table_with_joins, .. } = factor else { return false };
    holds(&table_with_joins.relation, relation)
        || table_with_joins.joins.iter().any(|join| holds(&join.relation, relation))
}
