//! Shared expression walker/visitor helpers.
//!
//! These helpers capture the structural recursion over [`Expr`] variants so
//! that each specific walker only needs to handle its "interesting" arms and
//! can delegate the mechanical child-traversal to one of these functions.

use core::ops::ControlFlow;

use sql_traits::utils::walk::walk_expressions;
use sqlparser::ast::{
    BinaryOperator, CaseWhen, Expr, InTarget, IsNotNullSyntax, IsNullSyntax, JsonPathElem,
    helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Apply `f` to every direct child [`Expr`], rebuilding the node. Callers
/// should match their "interesting" variants first and fall through for the
/// rest.
///
/// Adapter over [`try_map_expr_children`], the single variant table.
/// Subqueries are left untouched, so callers needing subquery traversal must
/// handle `InTarget::Subquery`/`Subquery`/`Exists` themselves.
pub(crate) fn map_expr_children(expr: &Expr, f: &impl Fn(&Expr) -> Expr) -> Expr {
    let result = try_map_expr_children::<core::convert::Infallible>(
        expr,
        &mut |child| Ok(f(child)),
        &mut |query| Ok(query.clone()),
    );
    match result {
        Ok(rebuilt) => rebuilt,
        Err(never) => match never {},
    }
}

/// Whether `op` compares its operands for equality or order.
#[must_use]
pub(crate) fn is_comparison(op: &BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    )
}

/// Runs `make` in its own frame.
///
/// The expression walkers match every `Expr` variant, and an unoptimised build
/// gives each arm's temporaries their own stack slot instead of overlapping
/// them, so a frame grows with the variant count. Rebuilding inside a closure
/// keeps those slots out of the walker's frame, which is what lets deeply
/// nested expressions translate within a thread's default stack.
pub(crate) fn rebuild<E>(make: impl FnOnce() -> Result<Expr, E>) -> Result<Expr, E> {
    make()
}

/// The single variant table for the rebuilding walkers: `map_expr_children`
/// and `mutate_expr_children` are adapters over this core, and
/// `for_each_child_expr` is hand-written against it with a pin test, since a
/// read-only walk cannot borrow through a rebuilding one without copying.
///
/// Every expression a call carries is a child here, so a caller that matches
/// `Expr::Function` itself must not also delegate the same node, or the
/// arguments are transformed twice. Recurses into `Subquery`, `Exists`, and
/// `InTarget::Subquery` via `f_query`.
#[allow(clippy::too_many_lines, clippy::match_same_arms)]
pub(crate) fn try_map_expr_children<E>(
    expr: &Expr,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
    f_query: &mut impl FnMut(&sqlparser::ast::Query) -> Result<sqlparser::ast::Query, E>,
) -> Result<Expr, E> {
    Ok(match expr {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::TypedString(_)
        | Expr::Wildcard(_)
        | Expr::QualifiedWildcard(..)
        | Expr::MatchAgainst { .. } => expr.clone(),

        Expr::IsFalse(e) => rebuild(|| Ok(Expr::IsFalse(Box::new(f(e)?))))?,
        Expr::IsNotFalse(e) => rebuild(|| Ok(Expr::IsNotFalse(Box::new(f(e)?))))?,
        Expr::IsTrue(e) => rebuild(|| Ok(Expr::IsTrue(Box::new(f(e)?))))?,
        Expr::IsNotTrue(e) => rebuild(|| Ok(Expr::IsNotTrue(Box::new(f(e)?))))?,
        // Rebuilt as `IS [NOT] NULL`, the spelling both engines read, since
        // PostgreSQL has no postfix `NOT NULL`.
        Expr::IsNull { expr: e, .. } => rebuild(|| Ok(is_null(f(e)?)))?,
        Expr::IsNotNull { expr: e, .. } => rebuild(|| Ok(is_not_null(f(e)?)))?,
        Expr::IsUnknown(e) => rebuild(|| Ok(Expr::IsUnknown(Box::new(f(e)?))))?,
        Expr::IsNotUnknown(e) => rebuild(|| Ok(Expr::IsNotUnknown(Box::new(f(e)?))))?,
        Expr::Nested(e) => rebuild(|| Ok(Expr::Nested(Box::new(f(e)?))))?,
        Expr::OuterJoin(e) => rebuild(|| Ok(Expr::OuterJoin(Box::new(f(e)?))))?,
        Expr::Prior(e) => rebuild(|| Ok(Expr::Prior(Box::new(f(e)?))))?,
        Expr::Prefixed { prefix, value } => {
            rebuild(|| Ok(Expr::Prefixed { prefix: prefix.clone(), value: Box::new(f(value)?) }))?
        }
        Expr::Named { expr: inner, name } => {
            rebuild(|| Ok(Expr::Named { expr: Box::new(f(inner)?), name: name.clone() }))?
        }
        Expr::IsNormalized { expr: inner, form, negated } => {
            rebuild(|| {
                Ok(Expr::IsNormalized { expr: Box::new(f(inner)?), form: *form, negated: *negated })
            })?
        }
        Expr::IsJson { expr: inner, kind, unique_keys, negated } => {
            rebuild(|| {
                Ok(Expr::IsJson {
                    expr: Box::new(f(inner)?),
                    kind: *kind,
                    unique_keys: *unique_keys,
                    negated: *negated,
                })
            })?
        }
        Expr::UnaryOp { op, expr: inner } => {
            rebuild(|| Ok(Expr::UnaryOp { op: *op, expr: Box::new(f(inner)?) }))?
        }
        Expr::Cast { kind, expr: inner, data_type, format } => {
            rebuild(|| {
                Ok(Expr::Cast {
                    kind: kind.clone(),
                    expr: Box::new(f(inner)?),
                    data_type: data_type.clone(),
                    format: format.clone(),
                })
            })?
        }
        Expr::Extract { field, syntax, expr: inner } => {
            rebuild(|| {
                Ok(Expr::Extract {
                    field: field.clone(),
                    syntax: syntax.clone(),
                    expr: Box::new(f(inner)?),
                })
            })?
        }
        Expr::Ceil { expr: inner, field } => {
            rebuild(|| Ok(Expr::Ceil { expr: Box::new(f(inner)?), field: field.clone() }))?
        }
        Expr::Floor { expr: inner, field } => {
            rebuild(|| Ok(Expr::Floor { expr: Box::new(f(inner)?), field: field.clone() }))?
        }
        Expr::Collate { expr: inner, collation } => {
            rebuild(|| {
                Ok(Expr::Collate { expr: Box::new(f(inner)?), collation: collation.clone() })
            })?
        }
        Expr::Convert { is_try, expr: inner, data_type, charset, target_before_value, styles } => {
            rebuild(|| {
                Ok(Expr::Convert {
                    is_try: *is_try,
                    expr: Box::new(f(inner)?),
                    data_type: data_type.clone(),
                    charset: charset.clone(),
                    target_before_value: *target_before_value,
                    styles: styles.iter().map(&mut *f).collect::<Result<_, _>>()?,
                })
            })?
        }

        Expr::IsDistinctFrom(a, b) => {
            rebuild(|| Ok(Expr::IsDistinctFrom(Box::new(f(a)?), Box::new(f(b)?))))?
        }
        Expr::IsNotDistinctFrom(a, b) => {
            rebuild(|| Ok(Expr::IsNotDistinctFrom(Box::new(f(a)?), Box::new(f(b)?))))?
        }
        Expr::BinaryOp { left, op, right } => {
            rebuild(|| {
                Ok(Expr::BinaryOp {
                    left: Box::new(f(left)?),
                    op: op.clone(),
                    right: Box::new(f(right)?),
                })
            })?
        }
        Expr::AnyOp { left, compare_op, right, is_some } => {
            rebuild(|| {
                Ok(Expr::AnyOp {
                    left: Box::new(f(left)?),
                    compare_op: compare_op.clone(),
                    right: Box::new(f(right)?),
                    is_some: *is_some,
                })
            })?
        }
        Expr::AllOp { left, compare_op, right } => {
            rebuild(|| {
                Ok(Expr::AllOp {
                    left: Box::new(f(left)?),
                    compare_op: compare_op.clone(),
                    right: Box::new(f(right)?),
                })
            })?
        }
        Expr::Like { negated, any, kind, expr: inner, pattern, escape_char } => {
            rebuild(|| {
                Ok(Expr::Like {
                    negated: *negated,
                    any: *any,
                    kind: *kind,
                    expr: Box::new(f(inner)?),
                    pattern: Box::new(f(pattern)?),
                    escape_char: escape_char.clone(),
                })
            })?
        }
        Expr::ILike { negated, any, expr: inner, pattern, escape_char } => {
            rebuild(|| {
                Ok(Expr::ILike {
                    negated: *negated,
                    any: *any,
                    expr: Box::new(f(inner)?),
                    pattern: Box::new(f(pattern)?),
                    escape_char: escape_char.clone(),
                })
            })?
        }
        Expr::SimilarTo { negated, expr: inner, pattern, escape_char } => {
            rebuild(|| {
                Ok(Expr::SimilarTo {
                    negated: *negated,
                    expr: Box::new(f(inner)?),
                    pattern: Box::new(f(pattern)?),
                    escape_char: escape_char.clone(),
                })
            })?
        }
        Expr::RLike { negated, expr: inner, pattern, regexp } => {
            rebuild(|| {
                Ok(Expr::RLike {
                    negated: *negated,
                    expr: Box::new(f(inner)?),
                    pattern: Box::new(f(pattern)?),
                    regexp: *regexp,
                })
            })?
        }
        Expr::AtTimeZone { timestamp, time_zone } => {
            rebuild(|| {
                Ok(Expr::AtTimeZone {
                    timestamp: Box::new(f(timestamp)?),
                    time_zone: Box::new(f(time_zone)?),
                })
            })?
        }
        Expr::Position { expr: inner, r#in } => {
            rebuild(|| Ok(Expr::Position { expr: Box::new(f(inner)?), r#in: Box::new(f(r#in)?) }))?
        }

        Expr::Between { expr: inner, negated, low, high } => {
            rebuild(|| {
                Ok(Expr::Between {
                    expr: Box::new(f(inner)?),
                    negated: *negated,
                    low: Box::new(f(low)?),
                    high: Box::new(f(high)?),
                })
            })?
        }
        Expr::Overlay { expr: inner, overlay_what, overlay_from, overlay_for } => {
            rebuild(|| {
                Ok(Expr::Overlay {
                    expr: Box::new(f(inner)?),
                    overlay_what: Box::new(f(overlay_what)?),
                    overlay_from: Box::new(f(overlay_from)?),
                    overlay_for: overlay_for.as_ref().map(|e| f(e)).transpose()?.map(Box::new),
                })
            })?
        }

        Expr::In { expr: inner, target, negated, global } => {
            rebuild(|| {
                let inner = Box::new(f(inner)?);
                let target = match target {
                    InTarget::List(list) => {
                        InTarget::List(list.iter().map(&mut *f).collect::<Result<_, _>>()?)
                    }
                    InTarget::Subquery(subquery) => {
                        InTarget::Subquery(Box::new(f_query(subquery)?))
                    }
                    InTarget::Unnest(array_expr) => InTarget::Unnest(Box::new(f(array_expr)?)),
                    InTarget::Table { name, args } => {
                        InTarget::Table {
                            name: name.clone(),
                            args: args
                                .as_ref()
                                .map(|args| {
                                    args.iter()
                                        .map(|arg| try_map_function_arg(arg, f))
                                        .collect::<Result<_, _>>()
                                })
                                .transpose()?,
                        }
                    }
                };
                Ok(Expr::In { expr: inner, target, negated: *negated, global: *global })
            })?
        }
        Expr::Tuple(items) => {
            rebuild(|| Ok(Expr::Tuple(items.iter().map(&mut *f).collect::<Result<_, _>>()?)))?
        }
        Expr::Array(arr) => {
            rebuild(|| {
                Ok(Expr::Array(sqlparser::ast::Array {
                    elem: arr.elem.iter().map(&mut *f).collect::<Result<_, _>>()?,
                    named: arr.named,
                }))
            })?
        }
        Expr::GroupingSets(sets) => {
            rebuild(|| {
                Ok(Expr::GroupingSets(
                    sets.iter()
                        .map(|s| s.iter().map(&mut *f).collect::<Result<_, _>>())
                        .collect::<Result<_, _>>()?,
                ))
            })?
        }
        Expr::Cube(sets) => {
            rebuild(|| {
                Ok(Expr::Cube(
                    sets.iter()
                        .map(|s| s.iter().map(&mut *f).collect::<Result<_, _>>())
                        .collect::<Result<_, _>>()?,
                ))
            })?
        }
        Expr::Rollup(sets) => {
            rebuild(|| {
                Ok(Expr::Rollup(
                    sets.iter()
                        .map(|s| s.iter().map(&mut *f).collect::<Result<_, _>>())
                        .collect::<Result<_, _>>()?,
                ))
            })?
        }
        Expr::Struct { values, fields } => {
            rebuild(|| {
                Ok(Expr::Struct {
                    values: values.iter().map(&mut *f).collect::<Result<_, _>>()?,
                    fields: fields.clone(),
                })
            })?
        }

        Expr::Substring { expr: inner, substring_from, substring_for, special, shorthand } => {
            rebuild(|| {
                Ok(Expr::Substring {
                    expr: Box::new(f(inner)?),
                    substring_from: substring_from
                        .as_ref()
                        .map(|e| f(e))
                        .transpose()?
                        .map(Box::new),
                    substring_for: substring_for.as_ref().map(|e| f(e)).transpose()?.map(Box::new),
                    special: *special,
                    shorthand: *shorthand,
                })
            })?
        }
        Expr::Trim { expr: inner, trim_where, trim_what, trim_characters } => {
            rebuild(|| {
                Ok(Expr::Trim {
                    expr: Box::new(f(inner)?),
                    trim_where: *trim_where,
                    trim_what: trim_what.as_ref().map(|e| f(e)).transpose()?.map(Box::new),
                    trim_characters: trim_characters
                        .as_ref()
                        .map(|v| v.iter().map(f).collect::<Result<_, _>>())
                        .transpose()?,
                })
            })?
        }
        Expr::Case { case_token, end_token, operand, conditions, else_result } => {
            rebuild(|| {
                Ok(Expr::Case {
                    case_token: case_token.clone(),
                    end_token: end_token.clone(),
                    operand: operand.as_ref().map(|e| f(e)).transpose()?.map(Box::new),
                    conditions: conditions
                        .iter()
                        .map(|cw| {
                            Ok(sqlparser::ast::CaseWhen {
                                condition: f(&cw.condition)?,
                                result: f(&cw.result)?,
                            })
                        })
                        .collect::<Result<Vec<_>, E>>()?,
                    else_result: else_result.as_ref().map(|e| f(e)).transpose()?.map(Box::new),
                })
            })?
        }
        Expr::Interval(interval) => {
            rebuild(|| {
                Ok(Expr::Interval(sqlparser::ast::Interval {
                    value: Box::new(f(&interval.value)?),
                    leading_field: interval.leading_field.clone(),
                    leading_precision: interval.leading_precision,
                    last_field: interval.last_field.clone(),
                    fractional_seconds_precision: interval.fractional_seconds_precision,
                }))
            })?
        }

        Expr::CompoundFieldAccess { root, access_chain } => {
            rebuild(|| {
                Ok(Expr::CompoundFieldAccess {
                    root: Box::new(f(root)?),
                    access_chain: access_chain
                        .iter()
                        .map(|a| try_map_access_expr(a, f))
                        .collect::<Result<_, _>>()?,
                })
            })?
        }
        Expr::JsonAccess { value, path } => {
            rebuild(|| {
                Ok(Expr::JsonAccess {
                    value: Box::new(f(value)?),
                    path: try_map_json_path(path, f)?,
                })
            })?
        }

        // Subquery and Exists nodes are walked via f_query.
        Expr::Subquery(q) => rebuild(|| Ok(Expr::Subquery(Box::new(f_query(q)?))))?,
        Expr::Exists { subquery, negated } => {
            rebuild(|| {
                Ok(Expr::Exists { subquery: Box::new(f_query(subquery)?), negated: *negated })
            })?
        }

        // Dictionary, Map, Lambda, and MemberOf recurse into their children.
        Expr::Dictionary(fields) => {
            rebuild(|| {
                Ok(Expr::Dictionary(
                    fields
                        .iter()
                        .map(|field| {
                            Ok(sqlparser::ast::DictionaryField {
                                key: field.key.clone(),
                                value: Box::new(f(&field.value)?),
                            })
                        })
                        .collect::<Result<Vec<_>, E>>()?,
                ))
            })?
        }
        Expr::Map(map) => {
            rebuild(|| {
                Ok(Expr::Map(sqlparser::ast::Map {
                    entries: map
                        .entries
                        .iter()
                        .map(|entry| {
                            Ok(sqlparser::ast::MapEntry {
                                key: Box::new(f(&entry.key)?),
                                value: Box::new(f(&entry.value)?),
                            })
                        })
                        .collect::<Result<Vec<_>, E>>()?,
                }))
            })?
        }
        Expr::Lambda(lambda) => {
            rebuild(|| {
                Ok(Expr::Lambda(sqlparser::ast::LambdaFunction {
                    params: lambda.params.clone(),
                    body: Box::new(f(&lambda.body)?),
                    syntax: lambda.syntax,
                }))
            })?
        }
        Expr::MemberOf(member) => {
            rebuild(|| {
                Ok(Expr::MemberOf(sqlparser::ast::MemberOf {
                    value: Box::new(f(&member.value)?),
                    array: Box::new(f(&member.array)?),
                }))
            })?
        }

        Expr::Function(function) => {
            rebuild(|| Ok(Expr::Function(try_map_function_children(function, f, f_query)?)))?
        }
    })
}

/// Maps every expression a call carries: its parameters, its arguments and
/// their clauses, its `FILTER`, its `WITHIN GROUP` keys and its `OVER` window.
///
/// Every field is named, with no `..`, so a field added upstream fails to
/// compile here rather than quietly escaping the walk. That was the shape of
/// the defect this replaced: a call was skipped entirely, so a caller that
/// fell through to this table never saw an argument, and both the `RETURNING`
/// scope check and the RLS cycle detection read past one.
fn try_map_function_children<E>(
    function: &sqlparser::ast::Function,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
    f_query: &mut impl FnMut(&sqlparser::ast::Query) -> Result<sqlparser::ast::Query, E>,
) -> Result<sqlparser::ast::Function, E> {
    let sqlparser::ast::Function {
        name,
        uses_odbc_syntax,
        parameters,
        args,
        within_group,
        filter,
        null_treatment,
        over,
        keep,
    } = function;

    Ok(sqlparser::ast::Function {
        name: name.clone(),
        uses_odbc_syntax: *uses_odbc_syntax,
        parameters: try_map_function_arguments(parameters, f, f_query)?,
        args: try_map_function_arguments(args, f, f_query)?,
        within_group: try_map_order_by_exprs(within_group, f)?,
        keep: match keep {
            Some(clause) => {
                Some(Box::new(sqlparser::ast::KeepClause {
                    rank: clause.rank,
                    order_by: try_map_order_by_exprs(&clause.order_by, f)?,
                }))
            }
            None => None,
        },
        filter: match filter {
            Some(predicate) => Some(Box::new(f(predicate)?)),
            None => None,
        },
        null_treatment: *null_treatment,
        over: match over {
            Some(sqlparser::ast::WindowType::WindowSpec(spec)) => {
                Some(sqlparser::ast::WindowType::WindowSpec(try_map_window_spec(spec, f)?))
            }
            Some(named @ sqlparser::ast::WindowType::NamedWindow(_)) => Some(named.clone()),
            None => None,
        },
    })
}

fn try_map_function_arguments<E>(
    arguments: &sqlparser::ast::FunctionArguments,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
    f_query: &mut impl FnMut(&sqlparser::ast::Query) -> Result<sqlparser::ast::Query, E>,
) -> Result<sqlparser::ast::FunctionArguments, E> {
    Ok(match arguments {
        sqlparser::ast::FunctionArguments::None => sqlparser::ast::FunctionArguments::None,
        sqlparser::ast::FunctionArguments::Subquery(query) => {
            sqlparser::ast::FunctionArguments::Subquery(Box::new(f_query(query)?))
        }
        sqlparser::ast::FunctionArguments::List(list) => {
            let sqlparser::ast::FunctionArgumentList { duplicate_treatment, args, clauses } = list;
            sqlparser::ast::FunctionArguments::List(sqlparser::ast::FunctionArgumentList {
                duplicate_treatment: *duplicate_treatment,
                args: args
                    .iter()
                    .map(|arg| try_map_function_arg(arg, f))
                    .collect::<Result<Vec<_>, E>>()?,
                clauses: clauses
                    .iter()
                    .map(|clause| try_map_function_argument_clause(clause, f))
                    .collect::<Result<Vec<_>, E>>()?,
            })
        }
    })
}

fn try_map_function_arg<E>(
    arg: &sqlparser::ast::FunctionArg,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::FunctionArg, E> {
    Ok(match arg {
        sqlparser::ast::FunctionArg::Named { name, arg, operator } => {
            sqlparser::ast::FunctionArg::Named {
                name: name.clone(),
                arg: try_map_function_arg_expr(arg, f)?,
                operator: operator.clone(),
            }
        }
        sqlparser::ast::FunctionArg::ExprNamed { name, arg, operator } => {
            sqlparser::ast::FunctionArg::ExprNamed {
                name: f(name)?,
                arg: try_map_function_arg_expr(arg, f)?,
                operator: operator.clone(),
            }
        }
        sqlparser::ast::FunctionArg::Unnamed(arg) => {
            sqlparser::ast::FunctionArg::Unnamed(try_map_function_arg_expr(arg, f)?)
        }
    })
}

fn try_map_function_arg_expr<E>(
    arg: &sqlparser::ast::FunctionArgExpr,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::FunctionArgExpr, E> {
    Ok(match arg {
        sqlparser::ast::FunctionArgExpr::Expr(expr) => {
            sqlparser::ast::FunctionArgExpr::Expr(f(expr)?)
        }
        wildcard => wildcard.clone(),
    })
}

fn try_map_function_argument_clause<E>(
    clause: &sqlparser::ast::FunctionArgumentClause,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::FunctionArgumentClause, E> {
    use sqlparser::ast::FunctionArgumentClause as Clause;

    Ok(match clause {
        Clause::Where(predicate) => Clause::Where(f(predicate)?),
        Clause::OrderBy(keys) => Clause::OrderBy(try_map_order_by_exprs(keys, f)?),
        Clause::Limit(limit) => Clause::Limit(f(limit)?),
        Clause::Having(sqlparser::ast::HavingBound(kind, bound)) => {
            Clause::Having(sqlparser::ast::HavingBound(*kind, f(bound)?))
        }
        // `IgnoreOrRespectNulls`, `OnOverflow`, `Separator`, and the JSON
        // clauses carry no expression.
        other => other.clone(),
    })
}

fn try_map_order_by_exprs<E>(
    keys: &[sqlparser::ast::OrderByExpr],
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<Vec<sqlparser::ast::OrderByExpr>, E> {
    keys.iter()
        .map(|key| {
            Ok(sqlparser::ast::OrderByExpr {
                expr: f(&key.expr)?,
                options: key.options.clone(),
                with_fill: key.with_fill.clone(),
            })
        })
        .collect()
}

fn try_map_window_spec<E>(
    spec: &sqlparser::ast::WindowSpec,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::WindowSpec, E> {
    let sqlparser::ast::WindowSpec { window_name, partition_by, order_by, window_frame } = spec;

    Ok(sqlparser::ast::WindowSpec {
        window_name: window_name.clone(),
        partition_by: partition_by.iter().map(&mut *f).collect::<Result<Vec<_>, E>>()?,
        order_by: try_map_order_by_exprs(order_by, f)?,
        window_frame: match window_frame {
            Some(frame) => {
                Some(sqlparser::ast::WindowFrame {
                    units: frame.units,
                    start_bound: try_map_window_frame_bound(&frame.start_bound, f)?,
                    end_bound: match &frame.end_bound {
                        Some(bound) => Some(try_map_window_frame_bound(bound, f)?),
                        None => None,
                    },
                    exclusion: frame.exclusion,
                })
            }
            None => None,
        },
    })
}

fn try_map_window_frame_bound<E>(
    bound: &sqlparser::ast::WindowFrameBound,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::WindowFrameBound, E> {
    use sqlparser::ast::WindowFrameBound as Bound;

    Ok(match bound {
        Bound::Preceding(Some(offset)) => Bound::Preceding(Some(Box::new(f(offset)?))),
        Bound::Following(Some(offset)) => Bound::Following(Some(Box::new(f(offset)?))),
        // `CURRENT ROW` and the unbounded spellings carry no offset.
        other => other.clone(),
    })
}

fn try_map_access_expr<E>(
    access: &sqlparser::ast::AccessExpr,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::AccessExpr, E> {
    Ok(match access {
        sqlparser::ast::AccessExpr::Dot(e) => sqlparser::ast::AccessExpr::Dot(f(e)?),
        sqlparser::ast::AccessExpr::Subscript(sub) => {
            sqlparser::ast::AccessExpr::Subscript(try_map_subscript(sub, f)?)
        }
    })
}

fn try_map_subscript<E>(
    sub: &sqlparser::ast::Subscript,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::Subscript, E> {
    Ok(match sub {
        sqlparser::ast::Subscript::Index { index } => {
            sqlparser::ast::Subscript::Index { index: f(index)? }
        }
        sqlparser::ast::Subscript::Slice { lower_bound, upper_bound, stride } => {
            sqlparser::ast::Subscript::Slice {
                lower_bound: lower_bound.as_ref().map(&mut *f).transpose()?,
                upper_bound: upper_bound.as_ref().map(&mut *f).transpose()?,
                stride: stride.as_ref().map(&mut *f).transpose()?,
            }
        }
    })
}

fn try_map_json_path<E>(
    path: &sqlparser::ast::JsonPath,
    f: &mut impl FnMut(&Expr) -> Result<Expr, E>,
) -> Result<sqlparser::ast::JsonPath, E> {
    Ok(sqlparser::ast::JsonPath {
        path: path
            .path
            .iter()
            .map(|elem| {
                Ok(match elem {
                    JsonPathElem::Dot { key, quoted } => {
                        JsonPathElem::Dot { key: key.clone(), quoted: *quoted }
                    }
                    JsonPathElem::Bracket { key } => JsonPathElem::Bracket { key: f(key)? },
                    JsonPathElem::ColonBracket { key } => {
                        JsonPathElem::ColonBracket { key: f(key)? }
                    }
                })
            })
            .collect::<Result<Vec<_>, E>>()?,
    })
}

/// Read-only variant of [`map_expr_children`] that does not rebuild the tree.
#[allow(clippy::too_many_lines, clippy::match_same_arms)]
pub(crate) fn for_each_child_expr(expr: &Expr, f: &mut impl FnMut(&Expr)) {
    match expr {
        // leaf nodes
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::TypedString(_)
        | Expr::Wildcard(_)
        | Expr::QualifiedWildcard(..)
        | Expr::MatchAgainst { .. } => {}

        // single child
        Expr::IsFalse(e)
        | Expr::IsNotFalse(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsNull { expr: e, .. }
        | Expr::IsNotNull { expr: e, .. }
        | Expr::IsUnknown(e)
        | Expr::IsNotUnknown(e)
        | Expr::Nested(e)
        | Expr::OuterJoin(e)
        | Expr::Prior(e) => f(e),

        Expr::Prefixed { value, .. } => f(value),
        Expr::Named { expr: inner, .. }
        | Expr::IsNormalized { expr: inner, .. }
        | Expr::IsJson { expr: inner, .. } => f(inner),
        Expr::UnaryOp { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Extract { expr: inner, .. }
        | Expr::Ceil { expr: inner, .. }
        | Expr::Floor { expr: inner, .. }
        | Expr::Collate { expr: inner, .. } => f(inner),
        Expr::Convert { expr: inner, styles, .. } => {
            f(inner);
            for s in styles {
                f(s);
            }
        }

        // two children
        Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => {
            f(a);
            f(b);
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::AnyOp { left, right, .. }
        | Expr::AllOp { left, right, .. } => {
            f(left);
            f(right);
        }
        Expr::Like { expr: inner, pattern, .. }
        | Expr::ILike { expr: inner, pattern, .. }
        | Expr::SimilarTo { expr: inner, pattern, .. }
        | Expr::RLike { expr: inner, pattern, .. } => {
            f(inner);
            f(pattern);
        }
        Expr::AtTimeZone { timestamp, time_zone } => {
            f(timestamp);
            f(time_zone);
        }
        Expr::Position { expr: inner, r#in } => {
            f(inner);
            f(r#in);
        }

        // three children
        Expr::Between { expr: inner, low, high, .. } => {
            f(inner);
            f(low);
            f(high);
        }
        Expr::Overlay { expr: inner, overlay_what, overlay_from, overlay_for } => {
            f(inner);
            f(overlay_what);
            f(overlay_from);
            if let Some(e) = overlay_for {
                f(e);
            }
        }

        // Subquery targets stay untouched.
        Expr::In { expr: inner, target, .. } => {
            f(inner);
            match target {
                InTarget::List(list) => {
                    for e in list {
                        f(e);
                    }
                }
                InTarget::Subquery(_) => {}
                InTarget::Unnest(array_expr) => f(array_expr),
                InTarget::Table { name: _, args } => {
                    if let Some(args) = args {
                        for arg in args {
                            for_each_function_arg_expr(arg, f);
                        }
                    }
                }
            }
        }
        Expr::Tuple(items) => {
            for e in items {
                f(e);
            }
        }
        Expr::Array(arr) => {
            for e in &arr.elem {
                f(e);
            }
        }
        Expr::GroupingSets(sets) | Expr::Cube(sets) | Expr::Rollup(sets) => {
            for set in sets {
                for e in set {
                    f(e);
                }
            }
        }
        Expr::Struct { values, .. } => {
            for e in values {
                f(e);
            }
        }

        // structured with optional children
        Expr::Substring { expr: inner, substring_from, substring_for, .. } => {
            f(inner);
            if let Some(e) = substring_from {
                f(e);
            }
            if let Some(e) = substring_for {
                f(e);
            }
        }
        Expr::Trim { expr: inner, trim_what, trim_characters, .. } => {
            f(inner);
            if let Some(e) = trim_what {
                f(e);
            }
            if let Some(chars) = trim_characters {
                for c in chars {
                    f(c);
                }
            }
        }
        Expr::Case { operand, conditions, else_result, .. } => {
            if let Some(e) = operand {
                f(e);
            }
            for cw in conditions {
                f(&cw.condition);
                f(&cw.result);
            }
            if let Some(e) = else_result {
                f(e);
            }
        }
        Expr::Interval(interval) => f(&interval.value),

        // compound access
        Expr::CompoundFieldAccess { root, access_chain } => {
            f(root);
            for a in access_chain {
                match a {
                    sqlparser::ast::AccessExpr::Dot(e) => f(e),
                    sqlparser::ast::AccessExpr::Subscript(sub) => {
                        for_each_subscript_expr(sub, f);
                    }
                }
            }
        }
        Expr::JsonAccess { value, path } => {
            f(value);
            for elem in &path.path {
                if let JsonPathElem::Bracket { key } = elem {
                    f(key);
                }
            }
        }

        Expr::Function(function) => for_each_function_child_expr(function, f),

        // A subquery's expressions live under a `Query`, which this walk has
        // no callback for; callers that need them match these two themselves.
        Expr::Subquery(_) | Expr::Exists { .. } => {}

        // Remaining leaf-like variants
        // Dictionary and Map recurse into their children
        Expr::Dictionary(fields) => {
            for field in fields {
                f(&field.value);
            }
        }
        Expr::Map(map) => {
            for entry in &map.entries {
                f(&entry.key);
                f(&entry.value);
            }
        }
        Expr::Lambda(lambda) => f(&lambda.body),
        Expr::MemberOf(member) => {
            f(&member.value);
            f(&member.array);
        }
    }
}

/// Calls `f` on every direct child `&mut Expr`, mutating in place.
///
/// Adapter over [`try_map_expr_children`], the single variant table: each
/// direct child is cloned, mutated, and written back, so the tax is one clone
/// per child per level. Every caller is a plpgsql trigger-body pass over
/// small expressions, which is why the rebuilding walker is the core and this
/// one pays the adapter cost rather than the other way around.
pub(crate) fn mutate_expr_children(expr: &mut Expr, f: &mut impl FnMut(&mut Expr)) {
    let result = try_map_expr_children::<core::convert::Infallible>(
        expr,
        &mut |child| {
            let mut owned = child.clone();
            f(&mut owned);
            Ok(owned)
        },
        &mut |query| Ok(query.clone()),
    );
    match result {
        Ok(rebuilt) => *expr = rebuilt,
        Err(never) => match never {},
    }
}

/// The read-only mirror of [`try_map_function_children`], kept beside it so
/// the two tables are read together.
fn for_each_function_child_expr(function: &sqlparser::ast::Function, f: &mut impl FnMut(&Expr)) {
    let sqlparser::ast::Function {
        name: _,
        uses_odbc_syntax: _,
        parameters,
        args,
        within_group,
        filter,
        null_treatment: _,
        over,
        keep,
    } = function;

    for arguments in [parameters, args] {
        if let sqlparser::ast::FunctionArguments::List(list) = arguments {
            for arg in &list.args {
                for_each_function_arg_expr(arg, f);
            }
            for clause in &list.clauses {
                for_each_function_argument_clause_expr(clause, f);
            }
        }
    }

    for key in within_group {
        f(&key.expr);
    }
    for key in keep.iter().flat_map(|clause| &clause.order_by) {
        f(&key.expr);
    }
    if let Some(predicate) = filter {
        f(predicate);
    }
    if let Some(sqlparser::ast::WindowType::WindowSpec(spec)) = over {
        for key in &spec.partition_by {
            f(key);
        }
        for key in &spec.order_by {
            f(&key.expr);
        }
        if let Some(frame) = &spec.window_frame {
            for bound in [Some(&frame.start_bound), frame.end_bound.as_ref()].into_iter().flatten()
            {
                if let sqlparser::ast::WindowFrameBound::Preceding(Some(offset))
                | sqlparser::ast::WindowFrameBound::Following(Some(offset)) = bound
                {
                    f(offset);
                }
            }
        }
    }
}

/// Visits argument values and expression-valued argument names.
fn for_each_function_arg_expr(arg: &sqlparser::ast::FunctionArg, f: &mut impl FnMut(&Expr)) {
    if let sqlparser::ast::FunctionArg::ExprNamed { name, .. } = arg {
        f(name);
    }
    let (sqlparser::ast::FunctionArg::Named { arg, .. }
    | sqlparser::ast::FunctionArg::ExprNamed { arg, .. }
    | sqlparser::ast::FunctionArg::Unnamed(arg)) = arg;
    if let sqlparser::ast::FunctionArgExpr::Expr(expr) = arg {
        f(expr);
    }
}

fn for_each_function_argument_clause_expr(
    clause: &sqlparser::ast::FunctionArgumentClause,
    f: &mut impl FnMut(&Expr),
) {
    use sqlparser::ast::FunctionArgumentClause as Clause;

    match clause {
        Clause::Where(predicate) | Clause::Limit(predicate) => f(predicate),
        Clause::OrderBy(keys) => {
            for key in keys {
                f(&key.expr);
            }
        }
        Clause::Having(sqlparser::ast::HavingBound(_, bound)) => f(bound),
        _ => {}
    }
}

fn for_each_subscript_expr(sub: &sqlparser::ast::Subscript, f: &mut impl FnMut(&Expr)) {
    match sub {
        sqlparser::ast::Subscript::Index { index } => f(index),
        sqlparser::ast::Subscript::Slice { lower_bound, upper_bound, stride } => {
            if let Some(e) = lower_bound {
                f(e);
            }
            if let Some(e) = upper_bound {
                f(e);
            }
            if let Some(e) = stride {
                f(e);
            }
        }
    }
}

/// `CASE WHEN <condition> THEN <then_expr> [ELSE <else_expr>] END`.
///
/// Omitting `else_expr` yields NULL when the condition is false or NULL, which
/// is how the translators express a guarded value.
#[must_use]
pub(crate) fn case_when(condition: Expr, then_expr: Expr, else_expr: Option<Expr>) -> Expr {
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![CaseWhen { condition, result: then_expr }],
        else_result: else_expr.map(Box::new),
    }
}

/// `<left> IS NOT DISTINCT FROM <right>`, null-safe equality.
///
/// SQLite has taken this spelling since 3.39 and the floor is 3.47, so the bare
/// `IS` this used to render through `BinaryOperator::Custom` buys nothing and
/// costs the round trip: `a IS b` is valid SQLite that `sqlparser` refuses,
/// taking only `IS [NOT] NULL|TRUE|FALSE|DISTINCT FROM` after `IS`, so the
/// emitted script could not be read back by the reverse direction, which parses
/// SQLite with that same dialect.
#[must_use]
pub(crate) fn null_safe_eq(left: Expr, right: Expr) -> Expr {
    Expr::IsNotDistinctFrom(Box::new(left), Box::new(right))
}

/// `expr` in parentheses unless it is atomic, so it keeps its grouping where
/// it lands.
#[must_use]
pub(crate) fn nested(expr: Expr) -> Expr {
    match expr {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::Nested(_)
        | Expr::Function(_)
        | Expr::Subquery(_) => expr,
        other => Expr::Nested(Box::new(other)),
    }
}

/// `NOT (<expr>)`, parenthesized so the negation binds the whole predicate
/// rather than its leftmost operand.
#[must_use]
pub(crate) fn not_predicate(expr: Expr) -> Expr {
    Expr::UnaryOp {
        op: sqlparser::ast::UnaryOperator::Not,
        expr: Box::new(Expr::Nested(Box::new(expr))),
    }
}

/// `<left> IS DISTINCT FROM <right>`, null-safe inequality, native since the
/// same version as its complement above.
#[must_use]
pub(crate) fn null_safe_neq(left: Expr, right: Expr) -> Expr {
    Expr::IsDistinctFrom(Box::new(left), Box::new(right))
}

/// `<expr> IS NULL`.
#[must_use]
pub(crate) fn is_null(expr: Expr) -> Expr {
    Expr::IsNull { expr: Box::new(expr), syntax: IsNullSyntax::IsNull }
}

/// `<expr> IS NOT NULL`.
#[must_use]
pub(crate) fn is_not_null(expr: Expr) -> Expr {
    Expr::IsNotNull { expr: Box::new(expr), syntax: IsNotNullSyntax::IsNotNull }
}

/// `<left> AND <right>`.
#[must_use]
pub(crate) fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
}

/// The translated `condition` of a `WHERE` or an `ON`, its full-text searches
/// written for SQLite to find their rows by key.
///
/// A search answers NULL through a `CASE`, under which SQLite reads every row.
/// Both false and NULL leave a row out here, so `AND` serves as well.
#[must_use]
pub(crate) fn filtering(condition: Expr) -> Expr {
    match condition {
        Expr::Nested(inner) => Expr::Nested(Box::new(filtering(*inner))),
        Expr::BinaryOp { left, op: op @ (BinaryOperator::And | BinaryOperator::Or), right } => {
            Expr::BinaryOp {
                left: Box::new(filtering(*left)),
                op,
                right: Box::new(filtering(*right)),
            }
        }
        Expr::Case { operand: None, mut conditions, else_result: None, .. }
            if conditions.len() == 1 && finds_by_key(&conditions[0].result) =>
        {
            let CaseWhen { condition, result } = conditions.remove(0);
            Expr::Nested(Box::new(and(result, condition)))
        }
        other => other,
    }
}

/// Whether `expression` looks a key up among the rows an FTS5 index matches.
fn finds_by_key(expression: &Expr) -> bool {
    let (Expr::In { target: InTarget::Subquery(query), negated: false, .. }
    | Expr::Subquery(query)) = expression
    else {
        return false;
    };
    walk_expressions(&**query, |inner| {
        if matches!(inner, Expr::BinaryOp { op: BinaryOperator::Match, .. }) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// `<left> || <right>`, SQLite's text concatenation.
#[must_use]
pub(crate) fn concat(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(left),
        op: sqlparser::ast::BinaryOperator::StringConcat,
        right: Box::new(right),
    }
}

/// The NULL-ignoring extremum over `arguments`, one `coalesce` rotation per
/// argument, so a slot is NULL only when every argument is.
#[must_use]
pub(crate) fn null_ignoring_extremum(arguments: &[Expr], greatest: bool) -> Expr {
    crate::impls::function_helpers::simple_function_expr(
        if greatest { "MAX" } else { "MIN" },
        (0..arguments.len())
            .map(|start| {
                let rotated =
                    arguments.iter().cycle().skip(start).take(arguments.len()).cloned().collect();
                crate::impls::function_helpers::simple_function_expr("coalesce", rotated, None)
            })
            .collect(),
        None,
    )
}
