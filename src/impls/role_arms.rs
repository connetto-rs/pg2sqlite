//! What each role one translation serves gets of an expression or a query, and
//! the SQL choosing among them on a connection.

use sqlparser::ast::{
    CaseWhen, Expr, Ident, Join, JoinConstraint, JoinOperator, LimitClause, ObjectName, Query,
    Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator, SetQuantifier,
    TableAlias, TableFactor, WildcardAdditionalOptions, helpers::attached_token::AttachedToken,
};
use sqlstate::{SqlState, pg};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        function_helpers::integer_literal,
        query_builder::{from_relation, make_query, make_simple_select, single_expr_query},
        role_set::{RoleSet, no_acting_role, role_choice, role_test},
        translator_impls::{expr::raised_error, query::limit_parts},
    },
    options::TranslationContext,
    warnings::{TranslationWarning, WarningSink},
};

/// The alias of a query read as an arm of another.
const ARM: &str = "pg2sqlite_arm";

/// What some of the served roles get.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Arm<T> {
    /// What they read.
    Answer(T),
    /// The SQLSTATE and the message PostgreSQL refuses them with.
    Denied(SqlState, String),
}

/// What each set of roles gets, a role in one set at most. One of the sets
/// at least gets an answer.
pub(crate) type Arms<T> = Vec<(RoleSet, Arm<T>)>;

/// What `answer` gives each acting role of `asked`, or each one served where
/// that is `None`, the roles it gives the same gathered. Where `options`
/// settle for one role already and `asked` is `None`, and without a runtime
/// role function, `answer` is asked once.
///
/// # Errors
///
/// Fails as `answer` does for one role, naming the role where another gets an
/// answer, and with PostgreSQL's refusal where it refuses every role.
pub(crate) fn per_role<T: PartialEq, DB: sql_traits::traits::DatabaseLike>(
    asked: Option<&RoleSet>,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
    mut answer: impl FnMut(&TranslationContext<'_, DB>, WarningSink<'_>) -> Result<T, Error>,
) -> Result<Arms<T>, Error> {
    // A role a trigger does not fire for never reaches its body.
    let asked = asked.or_else(|| options.firing_roles().filter(|_| !options.is_settled()));
    let served = options.get_runtime_role_function().and_then(|_| options.get_deployment());
    let Some(deployment) = served.filter(|_| asked.is_some() || !options.is_settled()) else {
        let roles = asked.cloned().unwrap_or_else(|| RoleSet::single(true));
        return Ok(vec![(roles, Arm::Answer(answer(options, emit)?))]);
    };
    let count = deployment.acting_roles().count();
    let mut arms: Arms<T> = Vec::new();
    let mut warnings: Vec<TranslationWarning> = Vec::new();
    let mut denied = None;
    let mut refused = None;
    for (position, role) in deployment.acting_roles().enumerate() {
        if asked.is_some_and(|asked| !asked.held().any(|held| held == position)) {
            continue;
        }
        let settled = options.settled_for(Some(role));
        let mut raised = Vec::new();
        let arm = match answer(&settled, &mut |warning| raised.push(warning)) {
            Ok(answer) => Arm::Answer(answer),
            Err(error) => {
                let Some(message) = error.denial().map(str::to_owned) else {
                    refused.get_or_insert((role, error));
                    continue;
                };
                denied.get_or_insert(error);
                Arm::Denied(pg::INSUFFICIENT_PRIVILEGE, message)
            }
        };
        for warning in raised {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        let at = arms.iter().position(|(_, listed)| *listed == arm).unwrap_or_else(|| {
            arms.push((RoleSet::empty(count), arm));
            arms.len() - 1
        });
        arms[at].0.insert(position);
    }
    if let Some((role, error)) = refused {
        return Err(match error {
            Error::TranslationRefusal(refusal) if !arms.is_empty() => {
                Error::forward_refusal(format!(
                    "The acting role '{role}' reaches what does not translate, where another \
                     acting role does not: {}",
                    refusal.detail()
                ))
            }
            error => error,
        });
    }
    if let Some(error) =
        denied.filter(|_| !arms.iter().any(|(_, arm)| matches!(arm, Arm::Answer(_))))
    {
        return Err(error);
    }
    for warning in warnings {
        emit(warning);
    }
    Ok(arms)
}

/// The first role of `roles`, which a translation serving them settles for.
/// `None` without a runtime role function.
pub(crate) fn first_role<'o, DB: sql_traits::traits::DatabaseLike>(
    roles: &RoleSet,
    options: &'o TranslationContext<'_, DB>,
) -> Option<&'o str> {
    options.get_runtime_role_function()?;
    options.get_deployment()?.acting_roles().nth(roles.held().next()?)
}

/// `options` for translating what `roles` alone run, one of them in force
/// where the role in force is another.
pub(crate) fn in_force_among<'o, DB: sql_traits::traits::DatabaseLike>(
    roles: &RoleSet,
    options: &'o TranslationContext<'_, DB>,
) -> TranslationContext<'o, DB> {
    let role = if options.position_in_force().is_none_or(|position| roles.holds(position)) {
        None
    } else {
        first_role(roles, options)
    };
    options.with_role_in_force(role)
}

/// What `translate` answers of a trigger the replica leaves to the server
/// for `left` and `never` never fires, in a context firing it for the other
/// roles alone.
pub(crate) fn firing_besides<T, DB: sql_traits::traits::DatabaseLike>(
    left: Option<&RoleSet>,
    never: Option<&RoleSet>,
    options: &TranslationContext<'_, DB>,
    translate: impl FnOnce(&TranslationContext<'_, DB>) -> T,
) -> T {
    let firing = match (left, never) {
        (Some(left), Some(never)) => left.union(never).complement(),
        (Some(besides), None) | (None, Some(besides)) => besides.complement(),
        (None, None) => return translate(options),
    };
    // The privilege check refuses the writes of a role never firing it, so
    // the trigger itself tests for none.
    translate(&in_force_among(&firing, options).firing_for(&firing, left.is_some()))
}

/// What `translate` answers for the acting roles, raising PostgreSQL's refusal
/// when one of them it denies evaluates it.
///
/// # Errors
///
/// Fails as `translate` does, a denial excepted.
pub(crate) fn raising_denials<DB: sql_traits::traits::DatabaseLike>(
    translate: impl Fn(&TranslationContext<'_, DB>, WarningSink<'_>) -> Result<Expr, Error>,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Expr, Error> {
    let arms = match per_role(None, options, &mut |_| {}, &translate) {
        Ok(arms) => arms,
        Err(error) => {
            return error
                .denial()
                .map(|message| raised_error(pg::INSUFFICIENT_PRIVILEGE, message))
                .ok_or(error);
        }
    };
    let mut denied = arms
        .into_iter()
        .filter_map(|(roles, arm)| {
            match arm {
                Arm::Denied(sqlstate, message) => Some((roles, raised_error(sqlstate, &message))),
                Arm::Answer(_) => None,
            }
        })
        .peekable();
    let Some((refused, _)) = denied.peek() else { return translate(options, emit) };
    let asked = options.firing_roles().cloned().unwrap_or_else(|| refused.every());
    let denied: Vec<_> = denied.collect();
    let answered = denied.iter().fold(asked, |held, (roles, _)| held.without(roles));
    let answer = translate(&in_force_among(&answered, options), emit)?;
    Ok(denied
        .into_iter()
        .fold(answer, |otherwise, (roles, raise)| role_choice(&roles, &raise, otherwise, options)))
}

/// The answer of `arms` where every role asked gets the same one, and `arms`
/// again otherwise.
pub(crate) fn alike<T>(mut arms: Arms<T>) -> Result<T, Arms<T>> {
    match (arms.len(), arms.pop()) {
        (1, Some((_, Arm::Answer(answer)))) => Ok(answer),
        (_, last) => {
            arms.extend(last);
            Err(arms)
        }
    }
}

/// What `answer` gives every role [`per_role`] asks it for, for what has no
/// form choosing by the role.
///
/// # Errors
///
/// Fails as [`per_role`] does, and refuses roles getting different answers,
/// with PostgreSQL's message where it denies one of them.
pub(crate) fn same_for_all<T: PartialEq, DB: sql_traits::traits::DatabaseLike>(
    options: &TranslationContext<'_, DB>,
    mut answer: impl FnMut(&TranslationContext<'_, DB>) -> Result<T, Error>,
) -> Result<T, Error> {
    let arms = per_role(None, options, &mut |_| {}, |options, _| answer(options))?;
    alike(arms).map_err(|arms| {
        let denial = arms.iter().find_map(|(roles, arm)| {
            match arm {
                Arm::Denied(_, message) => {
                    Some(format!(
                        " The acting role '{}' gets: {message}",
                        first_role(roles, options)?
                    ))
                }
                Arm::Answer(_) => None,
            }
        });
        Error::forward_refusal(format!(
            "The acting roles run this part of the statement differently, and it has no form that \
             chooses by the role.{}",
            denial.unwrap_or_default()
        ))
    })
}

/// The expression answering each role what `arms` gives it, failing the
/// statement for a role denied and a connection acting as no served role. A
/// `CASE` evaluates the arm it takes alone.
pub(crate) fn chosen<DB: sql_traits::traits::DatabaseLike>(
    arms: Arms<Expr>,
    options: &TranslationContext<'_, DB>,
) -> Expr {
    let arms = match alike(arms) {
        Ok(answer) => return answer,
        Err(arms) => arms,
    };
    // A `CASE` has no affinity, which a comparison reads off a `CAST`.
    let cast = arms.iter().try_fold(None, |shared, (_, arm)| {
        match arm {
            Arm::Denied(..) => Some(shared),
            Arm::Answer(Expr::Cast { kind, data_type, .. })
                if shared.as_ref().is_none_or(|(_, listed)| listed == data_type) =>
            {
                Some(Some((kind.clone(), data_type.clone())))
            }
            Arm::Answer(_) => None,
        }
    });
    let mut arms: Vec<(RoleSet, Expr)> = arms
        .into_iter()
        .map(|(roles, arm)| {
            let expr = match arm {
                Arm::Answer(answer) => answer,
                Arm::Denied(sqlstate, message) => raised_error(sqlstate, &message),
            };
            (roles, expr)
        })
        .collect();
    let choice = if options.allows_subqueries() {
        // The first test fails a connection acting as no served role.
        let last = arms.pop().map(|(_, expr)| Box::new(expr));
        let conditions = arms
            .into_iter()
            .filter_map(|(roles, result)| {
                Some(CaseWhen { condition: role_test(&roles, options)?, result })
            })
            .collect();
        Expr::Case {
            case_token: AttachedToken::empty(),
            end_token: AttachedToken::empty(),
            operand: None,
            conditions,
            else_result: last,
        }
    } else {
        let function = options.get_runtime_role_function().unwrap_or_default();
        arms.into_iter().fold(no_acting_role(function), |otherwise, (roles, expr)| {
            role_choice(&roles, &expr, otherwise, options)
        })
    };
    match cast.flatten() {
        Some((kind, data_type)) => {
            Expr::Cast { kind, expr: Box::new(choice), data_type, format: None }
        }
        None => choice,
    }
}

/// The query reading for each role the rows `arms` gives it, the queries of
/// the others left unrun, failing the statement for a role denied. A `LIMIT`
/// of none is met before SQLite calls a table-valued function of the query
/// it cuts.
pub(crate) fn united<DB: sql_traits::traits::DatabaseLike>(
    arms: Arms<Query>,
    options: &TranslationContext<'_, DB>,
) -> Query {
    let arms = match alike(arms) {
        Ok(answer) => return answer,
        Err(arms) => arms,
    };
    let mut refusals: Vec<CaseWhen> = Vec::new();
    let mut read: Vec<(RoleSet, Query)> = Vec::new();
    for (roles, arm) in arms {
        match arm {
            Arm::Answer(query) => read.push((roles, query)),
            Arm::Denied(sqlstate, message) => {
                refusals.extend(role_test(&roles, options).map(|condition| {
                    CaseWhen { condition, result: raised_error(sqlstate, &message) }
                }));
            }
        }
    }
    let mut selects = read
        .into_iter()
        .map(|(roles, query)| limited_to(&roles, query, core::mem::take(&mut refusals), options));
    let first = selects.next().expect("one set of roles gets an answer");
    make_query(None, selects.fold(first, union_all))
}

/// The rows of `query` for `roles` and none for the others, whose queries a
/// `LIMIT` of none leaves unrun, once `refusals`, met first, let the role
/// through.
fn limited_to<DB: sql_traits::traits::DatabaseLike>(
    roles: &RoleSet,
    mut query: Query,
    refusals: Vec<CaseWhen>,
    options: &TranslationContext<'_, DB>,
) -> SetExpr {
    let (limit, offset, limit_by) = limit_parts(query.limit_clause.take());
    let mut conditions = refusals;
    conditions.extend(role_test(roles, options).map(|condition| {
        // A negative `LIMIT` reads every row.
        CaseWhen { condition, result: limit.unwrap_or_else(|| integer_literal(-1)) }
    }));
    query.limit_clause = Some(LimitClause::LimitOffset {
        limit: Some(Expr::Case {
            case_token: AttachedToken::empty(),
            end_token: AttachedToken::empty(),
            operand: None,
            conditions,
            else_result: Some(Box::new(integer_literal(0))),
        }),
        offset,
        limit_by,
    });
    SetExpr::Select(Box::new(select_all(query, None)))
}

/// Every row of `query` that `selection` admits.
fn select_all(query: Query, selection: Option<Expr>) -> Select {
    let rows = TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias: Some(TableAlias {
            explicit: true,
            name: Ident::new(ARM),
            columns: Vec::new(),
            at: None,
        }),
        sample: None,
    };
    let every = SelectItem::Wildcard(WildcardAdditionalOptions::default());
    make_simple_select(vec![every], from_relation(rows), selection)
}

/// The rows of each query of `arms` whose condition, which reads no row of it,
/// holds. SQLite reads the one row a condition yields ahead of the query
/// beside it, so a query left out evaluates nothing, and one read takes on the
/// conditions of the statement reading it.
pub(crate) fn gated(arms: impl Iterator<Item = (Expr, Query)>) -> Query {
    let derived = |query: Query, name: &str| {
        TableFactor::Derived {
            lateral: false,
            subquery: Box::new(query),
            alias: Some(TableAlias {
                explicit: true,
                name: Ident::new(name),
                columns: Vec::new(),
                at: None,
            }),
            sample: None,
        }
    };
    let selects = arms.map(|(condition, query)| {
        let gate = single_expr_query(integer_literal(1), Vec::new(), Some(condition));
        let mut from = from_relation(derived(gate, "pg2sqlite_gate"));
        from[0].joins.push(Join {
            relation: derived(query, ARM),
            global: false,
            join_operator: JoinOperator::CrossJoin(JoinConstraint::None),
        });
        let every = SelectItem::QualifiedWildcard(
            SelectItemQualifiedWildcardKind::ObjectName(ObjectName::from(vec![Ident::new(ARM)])),
            WildcardAdditionalOptions::default(),
        );
        SetExpr::Select(Box::new(make_simple_select(vec![every], from, None)))
    });
    make_query(None, selects.reduce(union_all).expect("one arm at least"))
}

fn union_all(left: SetExpr, right: SetExpr) -> SetExpr {
    SetExpr::SetOperation {
        op: SetOperator::Union,
        set_quantifier: SetQuantifier::All,
        left: Box::new(left),
        right: Box::new(right),
    }
}

/// The query reading `stored`, a select of a table's columns, for its roles
/// and `computed` for its own, the first naming the columns. Each passes the
/// conditions of the statement reading it on to its relations, unless
/// `alone` says `computed` may fail on the rows of a role that is not its
/// own, which a `LIMIT` leaves unread.
pub(crate) fn split<DB: sql_traits::traits::DatabaseLike>(
    (stored_for, mut stored): (&RoleSet, Select),
    (computed_for, computed): (&RoleSet, Query),
    alone: bool,
    options: &TranslationContext<'_, DB>,
) -> Query {
    stored.selection = role_test(stored_for, options);
    let computed = if alone {
        limited_to(computed_for, computed, Vec::new(), options)
    } else {
        SetExpr::Select(Box::new(select_all(computed, role_test(computed_for, options))))
    };
    make_query(None, union_all(SetExpr::Select(Box::new(stored)), computed))
}
