//! What row-level security applies to a table for each role, settled once per
//! role and statement shape and kept for the batch.

use alloc::rc::Rc;

use sql_traits::{
    structs::{ActingRole, GatedCommand, PolicyClause, RowGate, RowStatement, RowVersion},
    traits::{DatabaseLike, PolicyLike, RoleLike, TableLike},
};
use sqlparser::ast::Expr;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address, role_set::RoleSet, session_variable,
        translator_impls::rls::row_security_for,
    },
    options::TranslationContext,
};

/// What row-level security applies to one statement shape for one role, the
/// policies named by their position on the table.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RowAnswer {
    /// The role is exempt, so every row passes.
    Exempt,
    /// The gates a row passes.
    Gated(Vec<GateAnswer>),
}

/// One gate of a [`RowAnswer`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GateAnswer {
    command: GatedCommand,
    row: RowVersion,
    permissive: Vec<(usize, PolicyClause)>,
    restrictive: Vec<(usize, PolicyClause)>,
}

/// What row-level security applies to one statement shape, for one role or
/// for each role a translation serves.
pub(crate) enum Rows<'s, DB: DatabaseLike> {
    /// Every role is exempt, so every row passes.
    Exempt,
    /// The gates a row passes.
    Gated(Vec<PolicyGate<'s, DB>>),
}

/// The policies one row version passes.
pub(crate) struct PolicyGate<'s, DB: DatabaseLike> {
    command: GatedCommand,
    row: RowVersion,
    /// The roles the gate holds, the others being exempt.
    held: RoleSet,
    permissive: Vec<GateTerm<'s, DB>>,
    restrictive: Vec<GateTerm<'s, DB>>,
}

/// One policy's clause in a gate, `USING` where a check falls back to it.
pub(crate) struct GateTerm<'s, DB: DatabaseLike> {
    policy: &'s DB::Policy,
    clause: PolicyClause,
    expression: &'s Expr,
    /// The roles the policy binds.
    bound: RoleSet,
    /// The role the clause is translated as, where the policy does not bind
    /// the one in force.
    reader: Option<&'s str>,
}

impl<'s, DB: DatabaseLike> Rows<'s, DB> {
    /// The gate `command`'s policies put on `row`, or `None` where the role is
    /// exempt or the statement puts no such gate.
    pub(crate) fn gate(
        &self,
        command: GatedCommand,
        row: RowVersion,
    ) -> Option<&PolicyGate<'s, DB>> {
        match self {
            Self::Exempt => None,
            Self::Gated(gates) => {
                gates.iter().find(|gate| gate.command == command && gate.row == row)
            }
        }
    }

    /// Whether no policy at all gates `command`'s `row` for any role, which
    /// PostgreSQL reports as the command having no policy.
    pub(crate) fn has_no_policy(&self, command: GatedCommand, row: RowVersion) -> bool {
        self.gate(command, row).is_some_and(|gate| {
            gate.held.is_every() && gate.permissive.is_empty() && gate.restrictive.is_empty()
        })
    }
}

impl<'s, DB: DatabaseLike> PolicyGate<'s, DB> {
    pub(crate) fn command(&self) -> GatedCommand {
        self.command
    }

    pub(crate) fn row(&self) -> RowVersion {
        self.row
    }

    /// The roles the gate holds, the others being exempt.
    pub(crate) fn held(&self) -> &RoleSet {
        &self.held
    }

    pub(crate) fn permissive(&self) -> &[GateTerm<'s, DB>] {
        &self.permissive
    }

    pub(crate) fn restrictive(&self) -> &[GateTerm<'s, DB>] {
        &self.restrictive
    }
}

impl<'s, DB: DatabaseLike> GateTerm<'s, DB> {
    pub(crate) fn policy(&self) -> &'s DB::Policy {
        self.policy
    }

    pub(crate) fn clause(&self) -> PolicyClause {
        self.clause
    }

    pub(crate) fn expression(&self) -> &'s Expr {
        self.expression
    }

    /// The roles the policy binds.
    pub(crate) fn bound(&self) -> &RoleSet {
        &self.bound
    }

    /// The role the clause is translated as, where the policy does not bind
    /// the one in force.
    pub(crate) fn reader(&self) -> Option<&'s str> {
        self.reader
    }
}

/// What row-level security applies to `statement` on `table` for `role`, kept
/// for the batch `options` translates when it holds `schema`.
///
/// # Errors
///
/// Refuses policies PostgreSQL cannot settle for `role` or finds recursive,
/// and propagates a lookup failure.
pub(crate) fn row_answer<'s, DB: DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    statement: RowStatement,
    role: ActingRole<'s, <DB as DatabaseLike>::Role>,
    options: &TranslationContext<'_, DB>,
) -> Result<Rc<RowAnswer>, Error> {
    let role_address = match role {
        ActingRole::Declared(role) => Some(address(role)),
        ActingRole::Public => None,
    };
    let at = (address(schema), address(table), role_address);
    let cache = options.batch_cache();
    if let Some(kept) = cache.borrow().row_answers.of(at, statement) {
        return Ok(kept);
    }
    let answer = Rc::new(row_security_for(table, schema, statement, role)?);
    let mut cache = cache.borrow_mut();
    if cache.holds(at.0) {
        cache.row_answers.keep(at, statement, Rc::clone(&answer));
    }
    Ok(answer)
}

/// [`row_answer`] with each policy it names, binding every role the
/// translation serves, whose session evaluates them.
///
/// # Errors
///
/// As [`row_answer`] and [`served_roles`](session_variable::served_roles).
pub(crate) fn settled_rows<'s, DB: DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    statement: RowStatement,
    role: ActingRole<'s, <DB as DatabaseLike>::Role>,
    options: &TranslationContext<'_, DB>,
) -> Result<Rows<'s, DB>, Error> {
    let answer = row_answer(table, schema, statement, role, options)?;
    if options.get_runtime_role_function().is_none() {
        return merged(table, schema, &[(None, answer)], options);
    }
    let answers: Vec<_> = session_variable::served_roles(schema, options)?
        .into_iter()
        .map(|role| (Some(role.name()), Rc::clone(&answer)))
        .collect();
    merged(table, schema, &answers, options)
}

/// What row-level security applies to `statement` on `table` for each of
/// `roles`, the ones the translation serves.
///
/// # Errors
///
/// As [`row_answer`].
pub(crate) fn served_rows<'s, DB: DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    statement: RowStatement,
    roles: &[&'s <DB as DatabaseLike>::Role],
    options: &TranslationContext<'_, DB>,
) -> Result<Rows<'s, DB>, Error> {
    let answers = roles
        .iter()
        .map(|&role| {
            let answer = row_answer(table, schema, statement, ActingRole::Declared(role), options)?;
            Ok((Some(role.name()), answer))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    merged(table, schema, &answers, options)
}

/// The gates `answers` hold together, each policy once under the roles it
/// binds.
fn merged<'s, DB: DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    answers: &[(Option<&'s str>, Rc<RowAnswer>)],
    options: &TranslationContext<'_, DB>,
) -> Result<Rows<'s, DB>, Error> {
    if answers.iter().all(|(_, answer)| matches!(**answer, RowAnswer::Exempt)) {
        return Ok(Rows::Exempt);
    }
    let policies: Vec<&'s DB::Policy> = table.policies(schema)?.collect();
    let mut merged: Vec<MergedGate> = Vec::new();
    for (role, (_, answer)) in answers.iter().enumerate() {
        let RowAnswer::Gated(gates) = &**answer else { continue };
        for gate in gates {
            let at = merged
                .iter()
                .position(|merged| merged.command == gate.command && merged.row == gate.row)
                .unwrap_or_else(|| {
                    merged.push(MergedGate {
                        command: gate.command,
                        row: gate.row,
                        held: RoleSet::empty(answers.len()),
                        permissive: Vec::new(),
                        restrictive: Vec::new(),
                    });
                    merged.len() - 1
                });
            merged[at].held.insert(role);
            bind(&mut merged[at].permissive, &gate.permissive, role, answers.len());
            bind(&mut merged[at].restrictive, &gate.restrictive, role, answers.len());
        }
    }
    let in_force = options.role_in_force();
    let terms = |bindings: Vec<Binding>| {
        bindings
            .into_iter()
            .map(|(position, clause, bound)| {
                let policy = policies[position];
                let expression = match clause {
                    PolicyClause::Using => policy.using_clause(schema)?,
                    PolicyClause::WithCheck => policy.check_clause(schema)?,
                }
                .expect("a gate names a clause the policy writes")
                .expression();
                let names = |role: usize| answers[role].0;
                let binds_force = bound.held().any(|role| names(role) == in_force);
                let reader = if binds_force { None } else { bound.held().find_map(names) };
                Ok(GateTerm { policy, clause, expression, bound, reader })
            })
            .collect::<Result<Vec<_>, Error>>()
    };
    // PostgreSQL evaluates the permissive policies in descending name order and
    // the restrictive ones in ascending name order.
    let name = |(position, ..): &Binding| policies[*position].name();
    merged
        .into_iter()
        .map(|mut gate| {
            gate.permissive.sort_by(|left, right| name(right).cmp(name(left)));
            gate.restrictive.sort_by(|left, right| name(left).cmp(name(right)));
            Ok(PolicyGate {
                command: gate.command,
                row: gate.row,
                held: gate.held,
                permissive: terms(gate.permissive)?,
                restrictive: terms(gate.restrictive)?,
            })
        })
        .collect::<Result<_, Error>>()
        .map(Rows::Gated)
}

/// A policy by its position on the table, the clause a gate reads of it and
/// the roles it binds there.
type Binding = (usize, PolicyClause, RoleSet);

/// The gates several roles pass on one row version.
struct MergedGate {
    command: GatedCommand,
    row: RowVersion,
    held: RoleSet,
    permissive: Vec<Binding>,
    restrictive: Vec<Binding>,
}

/// Binds the role at `role`, of `served`, to each of `terms` in `bindings`,
/// which keep the order of the table's policies.
fn bind(bindings: &mut Vec<Binding>, terms: &[(usize, PolicyClause)], role: usize, served: usize) {
    for &(position, clause) in terms {
        let at = bindings
            .iter()
            .position(|(listed, read, _)| *listed == position && *read == clause)
            .unwrap_or_else(|| {
                let at = bindings.partition_point(|(listed, ..)| *listed <= position);
                bindings.insert(at, (position, clause, RoleSet::empty(served)));
                at
            });
        bindings[at].2.insert(role);
    }
}

impl RowAnswer {
    /// `gates` with each policy named by its position in `policies`.
    pub(crate) fn gated<P>(gates: &[RowGate<'_, P>], policies: &[&P]) -> Self {
        Self::Gated(gates.iter().map(|gate| gate_answer(gate, policies)).collect())
    }
}

/// `gate` with each policy named by its position in `policies`.
fn gate_answer<P>(gate: &RowGate<'_, P>, policies: &[&P]) -> GateAnswer {
    let positions = |terms: &[sql_traits::structs::GateTerm<'_, P>]| {
        terms
            .iter()
            .map(|term| {
                let position = policies
                    .iter()
                    .position(|policy| core::ptr::eq(*policy, term.policy()))
                    .expect("a table's gate names the table's own policies");
                (position, term.clause())
            })
            .collect()
    };
    GateAnswer {
        command: gate.command(),
        row: gate.row(),
        permissive: positions(gate.permissive()),
        restrictive: positions(gate.restrictive()),
    }
}
