//! RLS (Row-Level Security) translation from PostgreSQL to SQLite.
//!
//! This module handles the translation of PostgreSQL RLS policies to SQLite
//! by generating:
//! 1. A renamed inner table (e.g., `documents_rls`) containing the actual data
//! 2. A view with the original table name that filters rows based on policies
//! 3. INSTEAD OF triggers on the view for INSERT, UPDATE, DELETE operations
//!
//! The triggers are the only writers left once a table is split, so they carry
//! what a view cannot: a column's `DEFAULT`, which the INSERT trigger applies
//! itself, and a computed column, which it refuses to be told. A view gives
//! SQLite no way to tell an omitted column from one written NULL, so a default
//! answers for both.

use alloc::rc::Rc;
use core::ops::ControlFlow;

use pg2sqlite_runtime::write_guard::{
    RLS_VIOLATION, WriteCommand, no_policy, permission_denied, read_only,
    sequence_permission_denied,
};
use sql_traits::{
    errors::{LookupError, RowSecurityError},
    structs::{
        ActingRole, ExpressionContext, ExpressionScope, GatedCommand, IdentifierCase, RowSecurity,
        RowStatement, RowVersion, TargetName,
    },
    traits::{ColumnLike, DatabaseLike, PolicyLike, RoleLike, TableLike},
    utils::walk::{walk_expressions, walk_mut},
};
use sqlparser::{
    ast::{
        Assignment, AssignmentTarget, BinaryOperator, ColumnDef, ColumnOption, ColumnOptionDef,
        ConditionalStatements, CreateTable, CreateTrigger, Cte, CteAsMaterialized, DataType, Expr,
        Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList,
        FunctionArguments, FunctionDesc, HavingBound, Ident, InTarget, JoinConstraint,
        JoinOperator, ListAggOnOverflow, ObjectName, ObjectNamePart, OnConflict, OnConflictAction,
        OnInsert, Query, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement, TableAlias,
        TableFactor, TriggerEvent, TriggerExecBody, TriggerExecBodyType, TriggerObject,
        TriggerObjectKind, TriggerPeriod, UnaryOperator, Value, ValueWithSpan, VisitorMut,
        WindowType,
    },
    tokenizer::{Token, Word},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        batch_cache::{BatchCache, Hiding, RoleAnswers, TermAt, TermKey, address},
        column_access::{from_names, holds},
        emitted_namespace,
        expr_helpers::{concat, for_each_child_expr, is_not_null, is_null, map_expr_children},
        function_helpers::{
            integer_literal, scalar_subquery_projection, simple_function_expr, string_literal,
        },
        helper_functions::read_items,
        object_name::{
            append_suffix, last_ident, quote_identifier, quoted_ident, stored_table_name,
        },
        privileges::{RoleTable, has_backing_table},
        query_builder::{
            from_relation, make_query, make_simple_select, plain_table_factor, single_expr_query,
        },
        replay::{is_replayable, reject_duplicated_operand},
        role_arms::{self, Arm, Arms, raising_denials},
        role_merge::gathered,
        role_set::{
            RoleSet, by_roles, for_known_role, for_roles, keep_operand_order, neutral_operand,
            role_test, tested_roles, unless_roles,
        },
        row_answers::{GateTerm, PolicyGate, RowAnswer, Rows, served_rows, settled_rows},
        session_variable,
        session_variable::SessionRead,
        shared_helpers::{
            join_constraint_mut, join_constraint_ref, minor_unit_scale, relations_scope_query,
        },
        translator_impls::{
            check_triggers::{Judged, and, breaks_stored},
            column::declared_default,
            data_type::translate_data_type,
            definer_helper::{SharedSets, with_item},
            keyed_membership::look_up_by_key,
            policy_reads::read_in_place,
            reentry::MaintainedEvent,
            replica_filled::{filled_on, moved_row, numbered_key},
        },
    },
    options::{Pg2SqliteOptions, TranslationContext},
    traits::translator::TranslatorWithContext,
};

/// A column of a guarded table, as the write triggers have to see it.
///
/// A view is not a table: it carries no defaults, and it cannot compute a
/// generated column. Both facts have to reach the triggers, which are the only
/// writers left once the table is split.
pub(super) struct TriggerColumn {
    /// The column's name as the table declares it.
    pub(super) name: String,
    /// The `DEFAULT` in stored minor units (scaled). Used for the forwarding
    /// write.
    default: Option<Expr>,
    /// The `DEFAULT` in original user-facing units. Used for guard
    /// substitutions that pass through `translate_with_warnings`, which
    /// handles NUMERIC scaling.
    guard_default: Option<Expr>,
    /// The expression SQLite computes the column from, for a generated column.
    generated: Option<Expr>,
}

impl TriggerColumn {
    /// The value the forwarding write hands the backing table.
    ///
    /// A column the caller omitted arrives NULL, so a declared default answers
    /// for both.
    ///
    /// # Errors
    ///
    /// Propagates a default that cannot be translated. One that an acting role
    /// is denied raises where that role draws it.
    pub(super) fn forwarded_value<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Expr, Error> {
        let new_value = prefixed_column_expr("NEW", &self.name);
        let Some(default) = &self.default else {
            return new_value.translate_with_warnings(schema, options, emit);
        };
        match coalesce(new_value.clone(), default.clone())
            .translate_with_warnings(schema, options, emit)
        {
            Err(error) if error.denial().is_some() => {
                let new_value = new_value.translate_with_warnings(schema, options, emit)?;
                let default = raising_denials(
                    |options: &crate::options::TranslationContext<'_, DB>,
                     emit: crate::warnings::WarningSink<'_>| {
                        default.translate_with_warnings(schema, options, emit)
                    },
                    options,
                    emit,
                )?;
                Ok(coalesce(new_value, default))
            }
            value => value,
        }
    }

    /// The value a row leaving the column out holds in it.
    ///
    /// # Errors
    ///
    /// Propagates a default that cannot be translated.
    pub(super) fn omitted_value<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Expr, Error> {
        match &self.default {
            Some(default) => default.translate_with_warnings(schema, options, emit),
            None => Ok(Expr::Value(Value::Null.with_empty_span())),
        }
    }

    /// `COALESCE(NEW.col, guard_default)` for the guard substitution path.
    ///
    /// Uses the unscaled default so `translate_with_warnings` scales it once.
    fn guard_coalesce(&self) -> Expr {
        let new_value = prefixed_column_expr("NEW", &self.name);
        match &self.guard_default {
            Some(default) => coalesce(new_value, default.clone()),
            None => new_value,
        }
    }

    const fn is_generated(&self) -> bool {
        self.generated.is_some()
    }

    /// Whether the forwarding write supplies this column.
    pub(super) const fn is_forwarded(&self) -> bool {
        !self.is_generated()
    }
}

/// Reads every column of the guarded table the way the write triggers need it.
///
/// # Errors
///
/// Propagates a lookup failure, and a default that cannot be expressed at the
/// column's scale, or a UUID BLOB column whose default is not a valid UUID.
pub(super) fn trigger_columns<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<TriggerColumn>, Error> {
    table
        .columns(schema)?
        .map(|column| {
            let generated = column
                .generation_expression()
                .cloned()
                .map(crate::impls::scope_context::stored_spelling);
            // A serial's stored default draws its sequence, which the rowid
            // alias answers for.
            let declared = if column.is_serial(schema) {
                None
            } else {
                declared_default(column, schema, options)?
            };
            // The guard path scales a NUMERIC default itself, so it takes the
            // raw one.
            let guard_default =
                if minor_unit_scale(crate::impls::type_kind::column_type(column, schema), schema)
                    .is_some()
                {
                    super::column::bare_default(column, schema, options)?
                } else {
                    declared.clone()
                };
            Ok(TriggerColumn {
                name: column.column_name().to_owned(),
                default: declared,
                guard_default,
                generated,
            })
        })
        .collect()
}

/// `NEW."column"` and friends, as an expression rather than rendered text,
/// quoted exactly where [`quote_identifier`] quotes so the emitted trigger
/// reads the way the rest of it does.
pub(super) fn prefixed_column_expr(prefix: &str, column: &str) -> Expr {
    let ident = if quote_identifier(column).starts_with('"') {
        Ident::with_quote('"', column)
    } else {
        Ident::new(column)
    };
    Expr::CompoundIdentifier(vec![Ident::new(prefix), ident])
}

fn coalesce(value: Expr, fallback: Expr) -> Expr {
    simple_function_expr("COALESCE", vec![value, fallback], None)
}

/// What a `NEW.<column>` or `OLD.<column>` reference in a write guard stands
/// for, when the value reaching the trigger is not the value the row carries.
type GuardSubstitution = (String, Expr);
#[derive(Clone, Copy)]
struct PolicyBindings<'a> {
    prefix: Option<&'a str>,
    /// Folded before translation, so a default lands as the SQL the backing
    /// table declares.
    substitutions: &'a [GuardSubstitution],
    /// The columns a trigger the replica leaves to the server fills before
    /// PostgreSQL judges the row `prefix` names, as
    /// [`ServerFilled::of_roles`](super::key_derived::ServerFilled::of_roles)
    /// answers them.
    filled: &'a [super::key_derived::ServerFilled],
}

/// Rewrites those references, so a guard judges the row as it will be stored.
struct GuardFolder<'a> {
    prefix: &'a str,
    substitutions: &'a [GuardSubstitution],
}

impl VisitorMut for GuardFolder<'_> {
    type Break = ();
    /// Folded on the way out, so a reference the fold itself writes is not
    /// folded again.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        if let Some(column) = prefixed_column(expr, self.prefix)
            && let Some((_, replacement)) =
                self.substitutions.iter().find(|(name, _)| name.eq_ignore_ascii_case(&column.value))
        {
            *expr = replacement.clone();
        }
        ControlFlow::Continue(())
    }
}

/// The column `expr` reads when it is `<prefix>.<column>`.
fn prefixed_column<'e>(expr: &'e Expr, prefix: &str) -> Option<&'e Ident> {
    if let Expr::CompoundIdentifier(parts) = expr
        && let [qualifier, column] = parts.as_slice()
        && qualifier.value.eq_ignore_ascii_case(prefix)
    {
        Some(column)
    } else {
        None
    }
}

/// Whether `expr` reads `column` through `prefix`.
pub(crate) fn reads_prefixed_column(expr: &Expr, prefix: &str, column: &str) -> bool {
    walk_expressions(expr, |node| {
        if prefixed_column(node, prefix).is_some_and(|read| read.value.eq_ignore_ascii_case(column))
        {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// Qualifies with `prefix` every bare column name in `expression` that reads
/// the row of `table` a policy or a generation expression judges.
///
/// A name binds as PostgreSQL binds it, to the innermost relation holding it,
/// so a name a subquery's own `FROM` item exposes, a table, a derived table,
/// a function's column definition list, keeps reading that item.
///
/// # Errors
///
/// Returns the lookup errors resolving the names runs into.
fn qualify_row_columns<DB: sql_traits::traits::DatabaseLike>(
    expression: &mut Expr,
    prefix: &str,
    table: &DB::Table,
    schema: &DB,
) -> Result<(), Error> {
    let row_reads = {
        let context = ExpressionContext::for_expression(
            &*expression,
            &ExpressionScope::Table(table),
            schema,
            IdentifierCase::AsWritten,
        )?;
        let mut row_reads = Vec::new();
        let mut failure = None;
        let _ = walk_expressions(&*expression, |node| {
            if !matches!(node, Expr::Identifier(_)) {
                return ControlFlow::Continue(());
            }
            match context.reference(node) {
                // Under a table's scope the table is the one relation a name
                // reaches with no `FROM` item.
                Ok(Some((_, binding)))
                    if binding.entry().is_none() && binding.relation().is_some() =>
                {
                    row_reads.push(core::ptr::from_ref(node).addr());
                }
                Ok(_) => {}
                Err(error) => {
                    failure = Some(error);
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        if let Some(error) = failure {
            return Err(error.into());
        }
        row_reads
    };
    if row_reads.is_empty() {
        return Ok(());
    }
    let _: ControlFlow<()> = walk_mut(expression, &mut RowQualifier { prefix, row_reads });
    Ok(())
}

/// Qualifies the bare names at the addresses [`qualify_row_columns`] bound to
/// the judged row.
struct RowQualifier<'a> {
    prefix: &'a str,
    row_reads: Vec<usize>,
}

impl VisitorMut for RowQualifier<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        let address = core::ptr::from_ref(&*expr).addr();
        if let Expr::Identifier(name) = expr
            && self.row_reads.contains(&address)
        {
            let name = core::mem::replace(name, Ident::new(""));
            *expr = Expr::CompoundIdentifier(vec![Ident::new(self.prefix), name]);
        }
        ControlFlow::Continue(())
    }
}

fn fold_guard(expr: &mut Expr, prefix: &str, substitutions: &[GuardSubstitution]) {
    if substitutions.is_empty() {
        return;
    }
    let _: ControlFlow<()> = walk_mut(expr, &mut GuardFolder { prefix, substitutions });
}

/// Which write a guard sits in, which decides what a `NEW.<column>` reference
/// is missing.
#[derive(Clone, Copy, Eq, PartialEq)]
enum GuardKind {
    /// A column the caller left out arrives NULL, so a default answers for it.
    /// A generated column arrives NULL too, and SQLite will compute it.
    Insert,
    /// SQLite fills `NEW` from the row on disk, so only a generated column is
    /// missing: the view holds the value computed before the update.
    Update,
}

/// What each `NEW.<column>` reference in a guard has to be replaced by before
/// translation.
///
/// # Errors
///
/// Propagates a schema lookup failure.
fn guard_substitutions<DB: sql_traits::traits::DatabaseLike>(
    columns: &[TriggerColumn],
    kind: GuardKind,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
) -> Result<Vec<GuardSubstitution>, Error> {
    let supplied: Vec<GuardSubstitution> = if kind == GuardKind::Insert {
        columns
            .iter()
            .filter(|column| !column.is_generated() && column.guard_default.is_some())
            .map(|column| (column.name.clone(), column.guard_coalesce()))
            .collect()
    } else {
        Vec::new()
    };

    let ctx = RlsTriggerContext::new(table, options);

    let mut substitutions = supplied.clone();
    for column in columns.iter().filter(|column| column.is_generated()) {
        let Some(expression) = column.generated.as_ref() else { continue };
        // PostgreSQL forbids a generation expression from reading another
        // generated column, so one pass is enough.
        let mut computed = transform_expr(
            expression,
            options,
            table,
            schema,
            Some("NEW"),
            Some(ctx.as_rename_tuple()),
        );
        // A generation expression holds no subquery, so every bare name in it
        // still reads the row once the qualified ones are renamed.
        qualify_row_columns(&mut computed, "NEW", table, schema)?;
        fold_guard(&mut computed, "NEW", &supplied);
        substitutions.push((column.name.clone(), Expr::Nested(Box::new(computed))));
    }

    Ok(substitutions)
}

fn refuse_computed_write_statements(
    columns: &[TriggerColumn],
    table_name: &str,
    guard: GuardKind,
) -> Vec<Statement> {
    columns
        .iter()
        .filter(|column| column.is_generated())
        .map(|column| {
            let new_value = prefixed_column_expr("NEW", &column.name);
            let supplied = match guard {
                GuardKind::Insert => is_not_null(new_value),
                GuardKind::Update => Expr::IsDistinctFrom(
                    Box::new(new_value),
                    Box::new(prefixed_column_expr("OLD", &column.name)),
                ),
            };
            ast_builder::raise_statement("ABORT",
            Some(&format!(
                "cannot write to generated column \"{}\" of \"{table_name}\": SQLite computes it from the other columns",
                column.name
            )),
            Some(supplied),)
        })
        .collect()
}

/// The value `expr` has on every row, when it is built of boolean literals,
/// `NOT`, `AND`, `OR` and subqueries selecting one from nothing.
#[cfg_attr(feature = "std", recursive::recursive)]
fn constant_truth(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Value(value) => {
            match value.value {
                Value::Boolean(value) => Some(value),
                _ => None,
            }
        }
        Expr::Nested(inner) => constant_truth(inner),
        Expr::Subquery(_) => constant_truth(scalar_subquery_projection(expr)?),
        Expr::UnaryOp { op: UnaryOperator::Not, expr } => constant_truth(expr).map(|value| !value),
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            Some(constant_truth(left)? && constant_truth(right)?)
        }
        Expr::BinaryOp { left, op: BinaryOperator::Or, right } => {
            Some(constant_truth(left)? || constant_truth(right)?)
        }
        _ => None,
    }
}

/// How a policy set constrains rows once permissive and restrictive policies
/// are combined.
enum PolicyPredicate {
    DenyAll,
    AllowAll,
    Expr(Box<Expr>),
}

/// What `answer` gives each role `term` binds, asked under options settling
/// for the role. A term reading nothing that depends on the role is asked
/// once, for the role in force where the policy binds it and a role it binds
/// otherwise.
///
/// # Errors
///
/// Fails as [`per_role`](role_arms::per_role) does.
fn term_arms<T: PartialEq, DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
    mut answer: impl FnMut(
        &crate::options::TranslationContext<'_, DB>,
        crate::warnings::WarningSink<'_>,
    ) -> Result<T, Error>,
) -> Result<Arms<T>, Error> {
    if options.get_runtime_role_function().is_none()
        || !super::sql_helper::depends_on_the_role(term.expression(), schema)
    {
        let answer = answer(&options.settled_for(term.reader()), emit)?;
        return Ok(vec![(term.bound().clone(), Arm::Answer(answer))]);
    }
    role_arms::per_role(Some(term.bound()), options, emit, answer)
}

/// What the batch keeps `term`'s conditions under, `None` where `options`
/// carry something the key does not name or the batch does not hold a schema
/// they read.
fn term_key<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Option<(TermAt, TermKey)> {
    let written = options.written_schema().map(address);
    let cache = options.batch_cache().borrow();
    let held = options.stands_alone()
        && cache.holds(address(schema))
        && written.is_none_or(|written| cache.holds(written));
    held.then(|| {
        (
            (address(schema), address(table), address(term.policy())),
            TermKey {
                clause: term.clause(),
                bound: term.bound().clone(),
                role: options.role_in_force().map(str::to_owned),
                settled: options.is_settled(),
                written,
                schema_is_complete: options.schema_is_complete(),
                subqueries_allowed: options.allows_subqueries(),
                literal_casts_normalized: options.literal_casts_normalized(),
            },
        )
    })
}

/// The condition `term` holds a row of `table` to, with each condition in it
/// the role `options` settle for decides written as its value, as
/// [`decided_condition`](super::sql_helper::decided_condition) reads it, kept
/// for the batch.
///
/// # Errors
///
/// Fails as `decided_condition` does.
fn decided_term<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Rc<Expr>, Error> {
    let key = term_key(term, table, schema, options);
    let cache = options.batch_cache();
    if let Some((at, key)) = &key
        && let Some(kept) = cache.borrow().policy_terms.decided(*at, key)
    {
        return Ok(kept);
    }
    let condition = Rc::new(decide_term(term, table, schema, options)?);
    if let Some((at, key)) = key {
        cache.borrow_mut().policy_terms.keep_decided(at, key, Rc::clone(&condition));
    }
    Ok(condition)
}

/// [`decided_term`], worked out anew.
///
/// # Errors
///
/// Fails as [`decided_term`] does.
fn decide_term<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    let scope =
        sql_traits::structs::ColumnScope::for_table(table, schema, IdentifierCase::AsWritten);
    let declared = options.with_declaration(crate::options::Declaration::Policy(term.policy()));
    let scoped = declared.with_pseudo_row_scope(&scope);
    let expression = crate::impls::scope_context::bare_literals(
        term.expression().clone(),
        Some(&sqlparser::ast::DataType::Boolean),
        schema,
        &scoped,
    )?;
    super::sql_helper::decided_condition(&expression, schema, &scoped)
        .map(|expression| sqlparser_expr_eval::minimal_parentheses(expression.into_owned()))
}

/// Combines a gate the way PostgreSQL does:
/// `(PERMISSIVE_1 OR PERMISSIVE_2 OR ...) AND RESTRICTIVE_1 AND RESTRICTIVE_2`,
/// so a gate with no permissive term denies every row.
///
/// Where several roles pass the gate, a permissive term binding some of them
/// admits a row for those alone, a restrictive one holds those alone, and an
/// exempt role passes every row.
///
/// `bindings` says what a `NEW.<column>` or `OLD.<column>` reference stands
/// for where the value reaching the trigger is not the value the row carries.
fn combine_policy_predicates<DB: sql_traits::traits::DatabaseLike>(
    gate: Option<&PolicyGate<'_, DB>>,
    bindings: PolicyBindings<'_>,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<PolicyPredicate, Error> {
    combine_with_denied(gate, bindings, options, table, schema, emit)
        .map(|(predicate, _)| predicate)
}

/// [`combine_policy_predicates`], with the roles the gate denies every row,
/// `None` where it denies none.
fn combine_with_denied<DB: sql_traits::traits::DatabaseLike>(
    gate: Option<&PolicyGate<'_, DB>>,
    bindings: PolicyBindings<'_>,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(PolicyPredicate, Option<RoleSet>), Error> {
    let Some(gate) = gate else { return Ok((PolicyPredicate::AllowAll, None)) };
    let mut permissive = Vec::new();
    let mut restrictive = Vec::new();
    // The roles a permissive term admits to every row, or none binds, and the
    // ones a restrictive term admits to none.
    let mut open = gate.held().complement();
    let mut closed = gate.held().none_of();

    let terms = gate
        .permissive()
        .iter()
        .map(|term| (false, term))
        .chain(gate.restrictive().iter().map(|term| (true, term)));
    for (is_restrictive, term) in terms {
        let translate = |options: &crate::options::TranslationContext<'_, DB>,
                         emit: crate::warnings::WarningSink<'_>| {
            translated_term(term, bindings, options, table, schema, emit)
        };
        let arms = if bindings.filled.len() > 1 {
            role_arms::per_role(Some(term.bound()), options, emit, translate)?
        } else {
            term_arms(term, schema, options, emit, translate)?
        };
        for (bound, arm) in arms {
            let transformed = match arm {
                Arm::Answer(transformed) => transformed,
                Arm::Denied(sqlstate, message) => super::expr::raised_error(sqlstate, &message),
            };
            // A constant condition would leave the exemption beside it
            // redundant.
            match constant_truth(&transformed) {
                Some(true) if !is_restrictive => open = open.union(&bound),
                Some(false) if is_restrictive => closed = closed.union(&bound),
                Some(_) => {}
                None => {
                    let terms = if is_restrictive { &mut restrictive } else { &mut permissive };
                    terms.push((bound, Expr::Nested(Box::new(transformed))));
                }
            }
        }
    }
    let admitted =
        permissive.iter().fold(open.clone(), |admitted, (bound, _)| admitted.union(bound));
    let denied = admitted.complement().union(&closed);
    // A term adds nothing for the roles another one already decides.
    permissive.retain(|(bound, _)| !bound.without(&open).is_none());

    if denied.is_every() {
        return Ok((PolicyPredicate::DenyAll, Some(denied)));
    }
    // PostgreSQL drops the terms of a gate one of them decides, so a term that
    // may fail is evaluated for the roles left alone.
    let mut fails = false;
    for (bound, term) in &mut permissive {
        if super::plpgsql::may_raise(&*term, options) {
            *bound = bound.without(&open).without(&closed);
            fails = true;
        }
    }
    for (bound, term) in &mut restrictive {
        if super::plpgsql::may_raise(&*term, options) {
            *bound = bound.without(&closed);
            fails = true;
        }
    }
    // PostgreSQL holds the row a statement writes to the permissive terms
    // first.
    let ReadOrder { early, restrictive, late } = if fails && gate.row() == RowVersion::Existing {
        read_order(open, &permissive, restrictive, options)
    } else {
        ReadOrder { early: Some((open, permissive)), restrictive, late: None }
    };
    let restrictive: Vec<Expr> = gathered(restrictive, options)
        .into_iter()
        .flat_map(|(bound, terms)| {
            if bound.is_every() {
                return terms;
            }
            joined(terms, &BinaryOperator::And)
                .map(|held| unless_roles(&bound, held, options))
                .into_iter()
                .collect()
        })
        .chain((!closed.is_none()).then(|| role_test(&closed.complement(), options)).flatten())
        .collect();
    let [early, late] =
        [early, late].map(|part| part.and_then(|(open, terms)| admits(&open, terms, options)));

    // Each condition is already parenthesised, so a grouping paren is only
    // needed when several permissive conditions are ORed together AND a
    // restrictive conjunct follows. Adding it unconditionally would churn every
    // snapshot with semantically identical output.
    let alone = restrictive.is_empty() && (early.is_none() || late.is_none());
    let grouped = |admits| if alone { admits } else { Expr::Nested(Box::new(admits)) };
    let conjuncts: Vec<Expr> =
        early.map(grouped).into_iter().chain(restrictive).chain(late.map(grouped)).collect();

    let predicate = joined(conjuncts, &BinaryOperator::And).map_or(
        PolicyPredicate::AllowAll,
        |mut predicate| {
            keep_operand_order(&mut predicate, options);
            // A trigger judges one row, and refuses or leaves out a row the
            // predicate answers NULL for as one it answers false for.
            if bindings.prefix.is_some() {
                look_up_by_key(&mut predicate, options);
            }
            PolicyPredicate::Expr(Box::new(predicate))
        },
    );
    Ok((predicate, (!denied.is_none()).then_some(denied)))
}

/// The condition holding where a term of `terms` admits the row for a role it
/// binds, the ones in `open` admitted to every row. `None` where every role is.
fn admits<DB: sql_traits::traits::DatabaseLike>(
    open: &RoleSet,
    terms: RoleTerms,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Option<Expr> {
    if open.is_every() {
        return None;
    }
    let terms = gathered(terms, options).into_iter().flat_map(|(bound, terms)| {
        if bound.is_every() {
            return terms;
        }
        for_roles(&bound, joined(terms, &BinaryOperator::Or), options).into_iter().collect()
    });
    let open = (!open.is_none()).then(|| role_test(open, options)).flatten();
    joined(open.into_iter().chain(terms).collect(), &BinaryOperator::Or)
}

/// Conditions each binding a set of roles.
type RoleTerms = Vec<(RoleSet, Expr)>;

/// The terms of a gate in the order a row meets them, the permissive ones
/// beside the roles admitted to every row.
struct ReadOrder {
    early: Option<(RoleSet, RoleTerms)>,
    restrictive: RoleTerms,
    late: Option<(RoleSet, RoleTerms)>,
}

/// Orders the terms of a gate on the rows a statement reads, so that none
/// fails on a row PostgreSQL spares it.
///
/// PostgreSQL evaluates the restrictive policies before the permissive ones.
/// It splits the `AND` of a restrictive policy, and of the permissive one where
/// a role has no other, and evaluates the leakproof conditions among all of
/// them first. The ones that cannot fail stand for those here, and join the
/// restrictive terms.
fn read_order(
    open: RoleSet,
    permissive: &[(RoleSet, Expr)],
    restrictive: RoleTerms,
    options: &Pg2SqliteOptions,
) -> ReadOrder {
    let (mut first, mut failing) = (Vec::new(), Vec::new());
    // The roles bound by a restrictive term that may fail, and by a permissive
    // one.
    let (mut refused, mut risking) = (open.none_of(), open.none_of());
    for (bound, term) in restrictive {
        if !super::plpgsql::may_raise(&term, options) {
            first.push((bound, term));
            continue;
        }
        let follows = refused.meets(&bound);
        refused = refused.union(&bound);
        let term = match split_failing(&term, follows, options) {
            Some((spared, rest)) => {
                first.extend(spared.into_iter().map(|part| (bound.clone(), part)));
                rest
            }
            None => term,
        };
        failing.push((bound, term));
    }
    let mut admitting = Vec::with_capacity(permissive.len());
    for (place, (bound, term)) in permissive.iter().enumerate() {
        if !super::plpgsql::may_raise(term, options) {
            admitting.push((bound.clone(), term.clone()));
            continue;
        }
        risking = risking.union(bound);
        let alone = permissive
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != place)
            .fold(bound.clone(), |alone, (_, (others, _))| alone.without(others));
        let split = (!alone.is_none())
            .then(|| split_failing(term, refused.meets(&alone), options))
            .flatten();
        let Some((spared, rest)) = split else {
            admitting.push((bound.clone(), term.clone()));
            continue;
        };
        first.extend(spared.into_iter().map(|part| (alone.clone(), part)));
        let beside_others = bound.without(&alone);
        admitting.push((alone, rest));
        if !beside_others.is_none() {
            admitting.push((beside_others, term.clone()));
        }
    }
    first.append(&mut failing);
    let others = risking.complement();
    let (early, late) = if risking.is_none() {
        (Some((open, admitting)), None)
    } else if refused.meets(&others) {
        // The terms of the roles outside `passed`, every row passing for it.
        let without = |passed: &RoleSet| {
            let terms = admitting.iter().map(|(bound, term)| (bound.without(passed), term.clone()));
            Some((open.union(passed), terms.collect()))
        };
        (without(&risking), without(&others))
    } else {
        (None, Some((open, admitting)))
    };
    ReadOrder { early, restrictive: first, late }
}

/// The operands of the `AND` in `term` that cannot fail, and the `AND` of the
/// others. `None` where the term has only one of the two, or has them in this
/// order already and no term that may fail comes before it, which `follows`
/// tells.
fn split_failing(
    term: &Expr,
    follows: bool,
    options: &Pg2SqliteOptions,
) -> Option<(Vec<Expr>, Expr)> {
    let grouped = |part: &Expr| Expr::Nested(Box::new(part.clone()));
    let (mut spared, mut rest) = (Vec::new(), Vec::new());
    let mut ordered = true;
    for part in super::insert::conjuncts(term) {
        if super::plpgsql::may_raise(part, options) {
            rest.push(grouped(part));
        } else {
            ordered &= rest.is_empty();
            spared.push(grouped(part));
        }
    }
    if spared.is_empty() || (ordered && !follows) {
        return None;
    }
    Some((spared, grouped(&joined(rest, &BinaryOperator::And)?)))
}

/// `term` as SQLite reads it for the role `options` settle for, over the
/// values `bindings` names.
fn translated_term<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    bindings: PolicyBindings<'_>,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let PolicyBindings { prefix, substitutions, filled } = bindings;
    let mut transformed =
        unfilled_term(term, (prefix, substitutions), options, table, schema, emit)?;
    if let Some(prefix) = prefix {
        let filled = match filled {
            [filled] => Some(filled),
            by_role => options.position_in_force().and_then(|position| by_role.get(position)),
        };
        if let Some(filled) = filled
            && let Some(warning) =
                filled.rewrite(&mut transformed, prefix, ("POLICY", term.policy().name()))
        {
            emit(warning);
        }
    }
    Ok(transformed)
}

/// `term` as SQLite reads it over the row `prefix` names, its columns
/// standing for `substitutions`, before the columns the server fills and the
/// stored ones are written in. It is kept for the batch, and a kept one
/// raises its warnings again.
///
/// # Errors
///
/// Fails as [`row_term`] and the translation of the condition do.
fn unfilled_term<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    (prefix, substitutions): (Option<&str>, &[GuardSubstitution]),
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let row = (prefix, substitutions);
    let Some((at, key)) = term_key(term, table, schema, options) else {
        return translate_term(term, row, options, table, schema, emit);
    };
    let cache = options.batch_cache();
    let kept = cache.borrow().policy_terms.translated(at, &key, prefix, substitutions);
    if let Some(kept) = kept {
        let (condition, warnings) = &*kept;
        for warning in warnings {
            emit(warning.clone());
        }
        return Ok(condition.clone());
    }
    let mut warnings = Vec::new();
    let condition = translate_term(term, row, options, table, schema, &mut |warning| {
        warnings.push(warning.clone());
        emit(warning);
    })?;
    cache.borrow_mut().policy_terms.keep_translated(
        at,
        key,
        prefix,
        substitutions,
        Rc::new((condition.clone(), warnings)),
    );
    Ok(condition)
}

/// [`unfilled_term`], translated anew.
///
/// # Errors
///
/// Fails as [`unfilled_term`] does.
fn translate_term<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    (prefix, substitutions): (Option<&str>, &[GuardSubstitution]),
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    // The backing table's name is what a policy naming its own table has to
    // resolve to, and it follows from the table and the options, so it is read
    // here rather than passed in and risked disagreeing with the trigger.
    let ctx = RlsTriggerContext::new(table, options);
    let (_, renamed) = ctx.as_rename_tuple();

    let mut transformed = row_term(term, prefix, options, table, schema)?;
    // Folded before translation so a substituted default lands as the same
    // SQL the backing table declares.
    if let Some(prefix) = prefix {
        fold_guard(&mut transformed, prefix, substitutions);
    }
    // The transformer above owns the RLS rewrites, which are session
    // variables, `NEW` and `OLD` prefixes and backing table renames. The
    // forward expression translator then owns the PostgreSQL to SQLite
    // semantics, so a policy cannot smuggle an untranslated operator or
    // function into the emitted view or trigger guard, where it would fail at
    // apply time (ILIKE) or lie dormant until the first read (now, date_trunc).
    // The emitted backing-table name is an alias of the declared table for
    // type resolution.
    let mut relation = plain_table_factor(stored_table_name(table));
    let TableFactor::Table { alias, .. } = &mut relation else { unreachable!() };
    *alias = Some(TableAlias {
        explicit: true,
        name: Ident::new(renamed),
        columns: Vec::new(),
        at: None,
    });
    let scope_query = relations_scope_query(from_relation(relation));
    let policy_scope = sql_traits::structs::ColumnScope::from_query(
        &scope_query,
        schema,
        IdentifierCase::AsWritten,
    )?;
    let declared = options.with_declaration(crate::options::Declaration::Policy(term.policy()));
    let scoped = declared.with_pseudo_row_scope(&policy_scope);
    transformed.translate_with_warnings(schema, &scoped, emit)
}

/// `conditions` joined by `op`, `None` where there is none.
pub(crate) fn joined(conditions: Vec<Expr>, op: &BinaryOperator) -> Option<Expr> {
    conditions.into_iter().reduce(|left, right| {
        Expr::BinaryOp { left: Box::new(left), op: op.clone(), right: Box::new(right) }
    })
}

/// `predicate` failing the statement of a connection acting as no role the
/// translation serves, where it is a runtime role function that answers the
/// role and `table` has row-level security. A predicate denying every row
/// stays as it is.
///
/// # Errors
///
/// Propagates a failed lookup of the table's row-level security.
fn known_role_alone<DB: sql_traits::traits::DatabaseLike>(
    predicate: PolicyPredicate,
    table: &DB::Table,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<PolicyPredicate, Error> {
    if options.get_runtime_role_function().is_none() || !table.has_row_level_security(schema)? {
        return Ok(predicate);
    }
    let predicate = match predicate {
        PolicyPredicate::DenyAll => return Ok(PolicyPredicate::DenyAll),
        PolicyPredicate::AllowAll => None,
        PolicyPredicate::Expr(predicate) => Some(*predicate),
    };
    Ok(for_known_role(predicate, options)
        .map_or(PolicyPredicate::AllowAll, |known| PolicyPredicate::Expr(Box::new(known))))
}

/// The `WHERE` clause of a read of `table` by the acting role through the
/// rows `predicate` admits, as [`read_filter`] writes it. The read fails for
/// a connection acting as no role the translation serves.
///
/// # Errors
///
/// Fails as [`known_role_alone`] does.
fn acting_read_filter<DB: sql_traits::traits::DatabaseLike>(
    predicate: PolicyPredicate,
    table: &DB::Table,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<Expr>, Error> {
    let predicate = match known_role_alone(predicate, table, schema, options)? {
        PolicyPredicate::DenyAll => {
            no_role(options)
                .map_or(PolicyPredicate::DenyAll, |none| PolicyPredicate::Expr(Box::new(none)))
        }
        predicate => predicate,
    };
    Ok(read_filter(predicate, options))
}

/// A condition holding for no role a runtime role function answers, which
/// fails the statement where it answers none of them.
fn no_role(options: &Pg2SqliteOptions) -> Option<Expr> {
    let served = options.get_deployment()?.acting_roles().count();
    role_test(&RoleSet::empty(served), options)
}

/// `term` with every read of the judged row named through `prefix`, or through
/// the backing table where there is no prefix.
///
/// # Errors
///
/// Fails as [`decided_term`] and [`qualify_row_columns`] do.
fn row_term<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    prefix: Option<&str>,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
) -> Result<Expr, Error> {
    let mut expr = decided_term(term, table, schema, options)?;
    if let Some(prefix) = prefix {
        qualify_row_columns(Rc::make_mut(&mut expr), prefix, table, schema)?;
    }
    let ctx = RlsTriggerContext::new(table, options);
    Ok(transform_expr(&expr, options, table, schema, prefix, Some(ctx.as_rename_tuple())))
}

fn collect_column_names<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
) -> Result<Vec<String>, LookupError> {
    Ok(table.columns(schema)?.map(|c| c.column_name().to_string()).collect())
}

fn collect_pk_column_names<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
) -> Result<Vec<String>, LookupError> {
    Ok(table.primary_key_columns(schema)?.map(|c| c.column_name().to_string()).collect())
}

/// Returns `expr` with session-variable calls, subqueries, and caller-declared
/// functions replaced by replayable placeholders, so `is_replayable` focuses
/// on scalar volatile calls rather than flagging these stable constructs.
fn scrub_policy_stable_exprs<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Expr {
    struct Scrubber<'a, 'o, DB: sql_traits::traits::DatabaseLike> {
        options: &'a crate::options::TranslationContext<'o, DB>,
    }
    impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for Scrubber<'_, '_, DB> {
        type Break = ();
        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
            match expr {
                Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::In { target: InTarget::Subquery(_), .. }
                | Expr::Function(Function { args: FunctionArguments::Subquery(_), .. }) => {
                    *expr = Expr::Value(ValueWithSpan::from(Value::Boolean(true)));
                }
                Expr::Function(func)
                    if session_variable::session_read_of_function(func).is_some()
                        || last_ident(&func.name).is_some_and(|n| {
                            self.options.declares_user_defined_function(&n.value)
                                || self
                                    .options
                                    .get_session_variables()
                                    .iter()
                                    .any(|m| m.sqlite_function.eq_ignore_ascii_case(&n.value))
                        }) =>
                {
                    *expr = Expr::Identifier(Ident::new("__sv__"));
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut copy = expr.clone();
    let _: ControlFlow<()> = walk_mut(&mut copy, &mut Scrubber { options });
    copy
}

/// The predicates guarding one DML event, each `None` where the event has no
/// such gate.
struct WriteGuard {
    columns: Vec<TriggerColumn>,
    /// `USING` on the existing row, for UPDATE.
    using: Option<PolicyPredicate>,
    /// The roles `USING` denies every row, `None` where it denies none.
    denied: Option<RoleSet>,
    /// The `SELECT` policies an upsert holds the existing row it updates to,
    /// for the backing table's UPDATE under strict validation.
    visible: Option<PolicyPredicate>,
    /// `WITH CHECK` on the written row.
    check: PolicyPredicate,
    /// The `SELECT` policies an UPDATE reading a column, or an INSERT reading
    /// its row back, holds the new row to.
    read_back: Option<PolicyPredicate>,
    /// The `WITH` items the predicates on the stored row read.
    items: Vec<Cte>,
}

/// Refuses a volatile default of a column the `INSERT` check `gate` reads,
/// which would reach both the guard and the forwarding `INSERT`, two
/// independent draws.
///
/// # Errors
///
/// Returns the refusal, or the errors resolving the check's names.
fn refuse_volatile_checked_defaults<DB: sql_traits::traits::DatabaseLike>(
    columns: &[TriggerColumn],
    gate: Option<&PolicyGate<'_, DB>>,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
) -> Result<(), Error> {
    let Some(gate) = gate else { return Ok(()) };
    let volatile: Vec<_> = columns
        .iter()
        .filter_map(|column| Some((column, column.guard_default.as_ref()?)))
        .filter(|(_, default)| !is_replayable(default, options))
        .collect();
    if volatile.is_empty() {
        return Ok(());
    }
    for term in gate.permissive().iter().chain(gate.restrictive()) {
        let guards = term_arms(term, schema, options, &mut |_| {}, |options, _| {
            row_term(term, Some("NEW"), options, table, schema)
        })?;
        let reads = |name: &str| {
            guards.iter().any(|(_, arm)| {
                matches!(arm, Arm::Answer(guard) if reads_prefixed_column(guard, "NEW", name))
            })
        };
        if let Some((column, default)) = volatile.iter().find(|(column, _)| reads(&column.name)) {
            return Err(reject_duplicated_operand(
                &format!(
                    "column \"{}\" DEFAULT in the RLS insert path of table \"{}\"",
                    column.name,
                    table.table_name()
                ),
                default,
            ));
        }
    }
    Ok(())
}

/// The condition of `term` where it draws a value anew on each evaluation,
/// for the role `options` settle for.
///
/// # Errors
///
/// Fails as [`decided_term`] does, and where a function it calls cannot be
/// read.
fn redrawn_condition<DB: sql_traits::traits::DatabaseLike>(
    term: &GateTerm<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Rc<Expr>>, Error> {
    let condition = decided_term(term, table, schema, options)?;
    let key = term_key(term, table, schema, options);
    let cache = options.batch_cache();
    if let Some((at, key)) = &key
        && let Some(redrawn) = cache.borrow().policy_terms.redrawn(*at, key)
    {
        return Ok(redrawn.then_some(condition));
    }
    let scope =
        sql_traits::structs::ColumnScope::for_table(table, schema, IdentifierCase::AsWritten);
    let declared = options.with_declaration(crate::options::Declaration::Policy(term.policy()));
    let inlined = super::sql_helper::inlined_calls(
        &condition,
        schema,
        &declared.with_pseudo_row_scope(&scope),
    )?;
    let redrawn = !is_replayable(&scrub_policy_stable_exprs(&inlined, options), options);
    if let Some((at, key)) = &key {
        cache.borrow_mut().policy_terms.keep_redrawn(*at, key, redrawn);
    }
    Ok(redrawn.then_some(condition))
}

/// Refuses a policy of `gates` whose predicate draws a value anew for a role
/// it binds, since it reaches both the trigger guard and the forwarding
/// `WHERE` or backing check, two independent draws.
///
/// # Errors
///
/// Refuses the first such policy, naming it, and propagates a failure to
/// translate a policy.
fn refuse_redrawn_policies<'g, 'db: 'g, DB: sql_traits::traits::DatabaseLike>(
    gates: impl Iterator<Item = &'g PolicyGate<'db, DB>>,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
) -> Result<(), Error> {
    for gate in gates {
        for term in gate.permissive().iter().chain(gate.restrictive()) {
            let arms = term_arms(term, schema, options, &mut |_| {}, |options, _| {
                redrawn_condition(term, table, schema, options)
            })?;
            let Some(expr) = arms.into_iter().find_map(|(_, arm)| {
                match arm {
                    Arm::Answer(expr) => expr,
                    Arm::Denied(..) => None,
                }
            }) else {
                continue;
            };
            let clause = match (term.clause(), gate.row()) {
                (sql_traits::structs::PolicyClause::WithCheck, _) => "WITH CHECK",
                (_, RowVersion::Existing) => "USING",
                (_, _) if gate.command() == GatedCommand::Select => "USING (on the new row)",
                (_, _) => "USING (as WITH CHECK)",
            };
            return Err(reject_duplicated_operand(
                &format!(
                    "policy \"{}\" {clause} predicate on table \"{}\"",
                    term.policy().name(),
                    table.table_name()
                ),
                &expr,
            ));
        }
    }
    Ok(())
}

/// Builds the write-guard predicates for one DML event from `rows`, the
/// answer for the statement the event stands for, on the view or, when
/// `on_backing` holds, on the backing table. The stored row a guard judges
/// already holds its defaults and generated columns.
fn build_write_guard<DB: sql_traits::traits::DatabaseLike>(
    rows: &Rows<'_, DB>,
    (kind, judged): (GuardKind, Judged),
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    on_backing: bool,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<WriteGuard, Error> {
    let columns = trigger_columns(table, schema, options)?;
    let subs = match judged {
        Judged::Written => guard_substitutions(&columns, kind, options, table, schema)?,
        Judged::Stored => Vec::new(),
    };
    let (using_gate, check_gate, read_back_gate) = match kind {
        GuardKind::Insert => {
            (
                None,
                rows.gate(GatedCommand::Insert, RowVersion::Inserted),
                rows.gate(GatedCommand::Select, RowVersion::Inserted),
            )
        }
        GuardKind::Update => {
            (
                rows.gate(GatedCommand::Update, RowVersion::Existing),
                rows.gate(GatedCommand::Update, RowVersion::Updated),
                rows.gate(GatedCommand::Select, RowVersion::Updated),
            )
        }
    };
    // Strict validation sends an upsert past the view, so the backing table's
    // UPDATE has to hold the row it updates to the SELECT policies the view
    // reads through.
    let visible_gate =
        (kind == GuardKind::Update && on_backing && options.is_strict_rls_validation())
            .then(|| rows.gate(GatedCommand::Select, RowVersion::Existing))
            .flatten();
    if kind == GuardKind::Insert {
        refuse_volatile_checked_defaults(&columns, check_gate, options, table, schema)?;
    }
    let gates = [using_gate, visible_gate, check_gate, read_back_gate];
    refuse_redrawn_policies(gates.into_iter().flatten(), options, table, schema)?;
    let event = match kind {
        GuardKind::Insert => TriggerEvent::Insert,
        GuardKind::Update => TriggerEvent::Update(Vec::new()),
    };
    let filled = super::key_derived::ServerFilled::of_roles(table, &event, schema, options)?;
    let mut combine = |gate: Option<&PolicyGate<'_, DB>>, prefix: &str, substitutions| {
        let fills = prefix == "NEW" && filled.iter().any(|filled| !filled.is_empty());
        let filled = if fills { filled.as_slice() } else { &[] };
        combine_with_denied(
            gate,
            PolicyBindings { prefix: Some(prefix), substitutions, filled },
            options,
            table,
            schema,
            emit,
        )
    };
    // An exempt role has no gate, which combines to every row.
    let (using, denied) = match kind {
        GuardKind::Update => {
            let (using, denied) = combine(using_gate, "OLD", &[])?;
            (Some(known_role_alone(using, table, schema, options)?), denied)
        }
        GuardKind::Insert => (None, None),
    };
    let visible = match visible_gate {
        Some(gate) => Some(combine(Some(gate), "OLD", &[])?.0),
        None => None,
    };
    let check = combine(check_gate, "NEW", &subs)?.0;
    let check = match kind {
        GuardKind::Insert => known_role_alone(check, table, schema, options)?,
        GuardKind::Update => check,
    };
    let read_back = match read_back_gate {
        Some(gate) => Some(combine(Some(gate), "NEW", &subs)?.0),
        None => None,
    };
    Ok(WriteGuard { columns, using, denied, visible, check, read_back, items: Vec::new() })
}

/// The `WITH` item of a guard judging the stored row that holds its table's
/// [`unwritten_rows`].
const UNWRITTEN: &str = "pg2sqlite_unwritten";
/// The one that holds those of them the table's view shows.
const SHOWN: &str = "pg2sqlite_shown";

/// The rows `backing`, the backing table of `table`, held before the write of
/// the judged row, which PostgreSQL's policies read while the replica has
/// already stored it.
fn unwritten_rows<DB: sql_traits::traits::DatabaseLike>(
    backing: &str,
    kind: GuardKind,
    table: &DB::Table,
    schema: &DB,
) -> Result<Query, Error> {
    let identity = super::reentry::row_identity(&stored_table_name(table), schema)?;
    let columns = || -> Result<Vec<Ident>, LookupError> {
        Ok(collect_column_names(table, schema)?.iter().map(|name| quoted_ident(name)).collect())
    };
    let others = SetExpr::Select(Box::new(make_simple_select(
        ast_builder::select_items(columns()?.into_iter().map(Expr::Identifier).collect()),
        from_relation(plain_table_factor(generated_object_name(backing))),
        Some(Expr::BinaryOp {
            left: Box::new(Expr::Identifier(Ident::new(identity))),
            op: BinaryOperator::NotEq,
            right: Box::new(prefixed_column_expr("NEW", identity)),
        }),
    )));
    let rows = match kind {
        GuardKind::Insert => others,
        GuardKind::Update => {
            let old = columns()?
                .into_iter()
                .map(|column| Expr::CompoundIdentifier(vec![Ident::new("OLD"), column]))
                .collect();
            SetExpr::SetOperation {
                op: SetOperator::Union,
                set_quantifier: SetQuantifier::All,
                left: Box::new(others),
                right: Box::new(SetExpr::Select(Box::new(make_simple_select(
                    ast_builder::select_items(old),
                    Vec::new(),
                    None,
                )))),
            }
        }
    };
    Ok(make_query(None, rows))
}

/// Reads the `WITH` item `item` wherever a predicate reads `relation`.
struct ReadInstead {
    relation: Ident,
    item: Ident,
}

impl VisitorMut for ReadInstead {
    type Break = ();

    fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table { name, alias, args: None, .. } = factor
            && last_ident(name)
                .is_some_and(|named| named.value.eq_ignore_ascii_case(&self.relation.value))
        {
            alias.get_or_insert_with(|| {
                TableAlias {
                    explicit: true,
                    name: self.relation.clone(),
                    columns: Vec::new(),
                    at: None,
                }
            });
            *name = ObjectName::from(vec![self.item.clone()]);
        }
        ControlFlow::Continue(())
    }
}

/// [`build_write_guard`] on the backing table, with the row its predicates on
/// the new row judge. That is the stored row where one of them reads a column
/// a `BEFORE` trigger the replica runs after the write fills. Their subqueries
/// on the table then read its [`unwritten_rows`], through its `SELECT` policies
/// where they read its view. One reading it through a view the source declares,
/// or through the policies of another table, reads the stored row too.
///
/// # Errors
///
/// Fails as [`build_write_guard`] and [`filled_on`] do, and refuses to judge
/// the stored row of a table keeping an overlay or of one whose rows SQLite
/// numbers by a key a trigger assigns.
fn build_backing_guard<DB: sql_traits::traits::DatabaseLike>(
    rows: &Rows<'_, DB>,
    kind: GuardKind,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(WriteGuard, Judged), Error> {
    let event = match kind {
        GuardKind::Insert => MaintainedEvent::Insert,
        GuardKind::Update => MaintainedEvent::Update,
    };
    let written = (kind, Judged::Written);
    let filled = filled_on(table, event, schema, options)?;
    if filled.is_empty() {
        let guard = build_write_guard(rows, written, table, schema, options, true, emit)?;
        return Ok((guard, Judged::Written));
    }
    let mut raised = Vec::new();
    let guard = build_write_guard(rows, written, table, schema, options, true, &mut |warning| {
        raised.push(warning);
    })?;
    let mut reads_filled = false;
    let mut admits_none = false;
    for predicate in core::iter::once(&guard.check).chain(&guard.read_back) {
        match predicate {
            PolicyPredicate::DenyAll => admits_none = true,
            PolicyPredicate::AllowAll => {}
            PolicyPredicate::Expr(predicate) => {
                reads_filled |=
                    filled.iter().any(|column| reads_prefixed_column(predicate, "NEW", column));
            }
        }
    }
    if admits_none || !reads_filled {
        raised.into_iter().for_each(emit);
        return Ok((guard, Judged::Written));
    }
    if super::overlay::is_overlaid(table, options) {
        return Err(Error::forward_refusal(format!(
            "A row-level security policy on {} reads a column a BEFORE trigger fills, which the \
             replica judges after the write, and the table keeps an overlay, whose TEMP triggers \
             SQLite fires in the order they were created, so the judgement would run before the \
             trigger fills the row.",
            table.table_name()
        )));
    }
    if let Some(key) = numbered_key(table, schema)?
        && filled.iter().any(|column| column == key.column_name())
    {
        return Err(moved_row(
            table.table_name(),
            key.column_name(),
            "a row-level security policy reading a column a trigger fills",
        ));
    }
    // Helpers reading the table are items of the guard's `WITH`, where the
    // rewrite reaches the relations they read.
    let ctx = RlsTriggerContext::new(table, options);
    let relations = [ctx.table_name, &ctx.inner_table_name]
        .map(|name| emitted_namespace::key(&generated_object_name(name)));
    let shared = SharedSets::default();
    let judging = options.with_judging(&relations, &shared);
    let stored = (kind, Judged::Stored);
    let WriteGuard { mut check, mut read_back, .. } =
        build_write_guard(rows, stored, table, schema, &judging, true, emit)?;
    let shown = rls_read_predicate(table, schema, &judging, &mut |_| {})?;
    let shown = acting_read_filter(shown, table, schema, &judging)?;
    let grants = RoleTable::acting(table, schema, options)?;
    // SQLite reads an item it does not materialize through the table's indexes.
    let through_indexes = Some(CteAsMaterialized::NotMaterialized);
    let shown =
        with_item(Ident::new(SHOWN), &[], backing_rows(&ctx, &grants, shown), through_indexes);
    let mut unwritten =
        ReadInstead { relation: quoted_ident(&ctx.inner_table_name), item: Ident::new(UNWRITTEN) };
    let mut view = ReadInstead { relation: quoted_ident(ctx.table_name), item: Ident::new(SHOWN) };
    let mut items = shared.into_items();
    items.push(shown);
    for item in &mut items {
        let _: ControlFlow<()> = walk_mut(&mut item.query, &mut unwritten);
        let _: ControlFlow<()> = walk_mut(&mut item.query, &mut view);
    }
    for predicate in core::iter::once(&mut check).chain(&mut read_back) {
        if let PolicyPredicate::Expr(predicate) = predicate {
            let _: ControlFlow<()> = walk_mut(predicate.as_mut(), &mut unwritten);
            let _: ControlFlow<()> = walk_mut(predicate.as_mut(), &mut view);
        }
    }
    let rows = unwritten_rows(&ctx.inner_table_name, kind, table, schema)?;
    items.insert(0, with_item(Ident::new(UNWRITTEN), &[], rows, through_indexes));
    let predicates = core::iter::once(&check).chain(&read_back).filter_map(|predicate| {
        match predicate {
            PolicyPredicate::Expr(predicate) => Some(&**predicate),
            PolicyPredicate::AllowAll | PolicyPredicate::DenyAll => None,
        }
    });
    let items = read_items(items, predicates);
    let guard = WriteGuard { check, read_back, items, ..guard };
    Ok((guard, Judged::Stored))
}

/// Returns whether the table named `table_name` has a backing table behind a
/// view, as [`has_backing_table`] answers.
///
/// # Errors
///
/// As [`has_backing_table`].
pub(crate) fn table_has_backing<DB: sql_traits::traits::DatabaseLike>(
    table_name: &str,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    match schema.table_by_target(TargetName::new(table_name, false), IdentifierCase::AsWritten)? {
        Some(table) => has_backing_table(table, schema, options),
        None => Ok(false),
    }
}

/// Resolves the name of the table that stores `table`'s rows, where AFTER
/// triggers attach.
///
/// A table with a backing table is split into a view and the backing table
/// (e.g., `table_rls`), and views don't fire AFTER triggers in SQLite. An
/// overlaid table keeps its rows in the storage table the
/// [`overlay`](super::overlay) names after its rows name.
///
/// # Errors
///
/// As [`has_backing_table`] and [`super::overlay::is_overlaid`].
pub(crate) fn resolve_trigger_table_name<DB: sql_traits::traits::DatabaseLike>(
    base_name: &str,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<String, Error> {
    let rows = if has_backing_table(table, schema, options)? {
        let suffix = options.get_rls_table_suffix();
        format!("{base_name}{suffix}")
    } else {
        base_name.to_string()
    };
    if super::overlay::is_overlaid(table, options) {
        return Ok(super::overlay::storage_name(&rows));
    }
    Ok(rows)
}

/// Refuses a backing table suffix that cannot separate a secured table from the
/// view that replaces it.
///
/// The empty string is the one value that breaks the scheme outright: forward
/// translation would give the backing table and its view one name, and reverse
/// translation would read every name as a backing table, since every name ends
/// with nothing.
///
/// # Errors
///
/// Returns [`Error::EmptyRlsTableSuffix`]
/// when the configured suffix is empty.
pub fn ensure_usable_rls_table_suffix(
    options: &Pg2SqliteOptions,
) -> Result<(), crate::errors::Error> {
    if options.get_rls_table_suffix().is_empty() {
        return Err(crate::errors::Error::EmptyRlsTableSuffix);
    }
    Ok(())
}

fn build_row_identity_clause(columns: &[String], pk_columns: &[String]) -> Expr {
    let use_null_safe = pk_columns.is_empty();
    let identity_columns = if use_null_safe { columns } else { pk_columns };
    identity_columns
        .iter()
        .map(|column| {
            let current = Expr::Identifier(quoted_ident(column));
            let old = prefixed_column_expr("OLD", column);
            if use_null_safe {
                Expr::IsNotDistinctFrom(Box::new(current), Box::new(old))
            } else {
                Expr::BinaryOp {
                    left: Box::new(current),
                    op: BinaryOperator::Eq,
                    right: Box::new(old),
                }
            }
        })
        .reduce(|left, right| {
            Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
        })
        .expect("a table has at least one identity column")
}

/// What row-level security applies to `statement` on `table`, as `sql-traits`
/// answers it for the deployment acting role this translation runs as, or for
/// each acting role a runtime role function answers, or for a caller holding
/// no role.
///
/// The schema owner role owns what the schema creates, and has to be declared
/// too.
fn row_security<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    statement: RowStatement,
    options: &TranslationContext<'_, DB>,
) -> Result<Rows<'s, DB>, Error> {
    if let Some(name) = options.get_schema_owner_role()
        && schema.role(name).is_none()
    {
        return Err(Error::forward_refusal(format!(
            "the schema owner role '{name}' is not declared in the schema. Declare it with \
             CREATE ROLE, as PostgreSQL requires before a role can act or own."
        )));
    }
    let roles = session_variable::served_roles(schema, options)?;
    if roles.is_empty() {
        return settled_rows(table, schema, statement, ActingRole::Public, options);
    }
    served_rows(table, schema, statement, &roles, options)
}

/// What `sql-traits` answers for `statement` on `table` for `role`.
///
/// # Errors
///
/// Refuses policies PostgreSQL cannot settle for `role` or finds recursive,
/// and propagates a lookup failure.
pub(crate) fn row_security_for<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    statement: RowStatement,
    role: ActingRole<'s, <DB as DatabaseLike>::Role>,
) -> Result<RowAnswer, Error> {
    let answer = table.row_security(statement, role, schema);
    let refusal = |reason: String| Err(Error::forward_refusal(reason));
    match answer {
        Ok(RowSecurity::Exempt(_)) => Ok(RowAnswer::Exempt),
        Ok(RowSecurity::Gated(gates)) => {
            let policies: Vec<_> = table.policies(schema)?.collect();
            Ok(RowAnswer::gated(&gates, &policies))
        }
        Ok(RowSecurity::InfiniteRecursion { relation }) => {
            refusal(format!(
                "the policies on '{}' expand back into '{relation}' while its own policies are \
                 still being expanded, so PostgreSQL answers `infinite recursion detected in \
                 policy for relation \"{relation}\"`. Rewrite one of the policies to read a \
                 table its expansion does not reach.",
                table.table_name()
            ))
        }
        Err(RowSecurityError::RoleRequired { policy }) => {
            refusal(format!(
                "policy '{policy}' on table '{}' is scoped to a specific role. Call \
                 with_runtime_role_function to serve the deployment's acting roles.",
                table.table_name()
            ))
        }
        Err(RowSecurityError::UnsettledViewOwner { view }) => {
            refusal(format!(
                "the policies on '{}' read view '{view}', which reads its tables as its owner, \
                 and the schema never names that owner. Name it with ALTER VIEW {view} OWNER \
                 TO, or call with_schema_owner_role with the role that runs the schema.",
                table.table_name()
            ))
        }
        Err(RowSecurityError::Lookup(error)) => Err(error.into()),
        Err(error) => refusal(error.to_string()),
    }
}

struct RlsTriggerContext<'a> {
    table_name: &'a str,
    inner_table_name: String,
}

impl<'a> RlsTriggerContext<'a> {
    fn new<T: TableLike>(table: &'a T, options: &Pg2SqliteOptions) -> Self {
        let table_name = table.table_name();
        let inner_table_name = format!("{}{}", table_name, options.get_rls_table_suffix());
        Self { table_name, inner_table_name }
    }

    const fn as_rename_tuple(&self) -> (&str, &str) {
        (self.table_name, self.inner_table_name.as_str())
    }
}

/// The trigger context and the row-security answer a write trigger generator
/// reads for `statement` on `table`.
fn write_trigger_prologue<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    statement: RowStatement,
    options: &TranslationContext<'_, DB>,
) -> Result<(RlsTriggerContext<'s>, Rows<'s, DB>), Error> {
    Ok((RlsTriggerContext::new(table, options), row_security(table, schema, statement, options)?))
}

fn push_pattern_unique(patterns: &mut Vec<SessionRead>, pattern: SessionRead) {
    if !patterns.contains(&pattern) {
        patterns.push(pattern);
    }
}

fn collect_patterns_from_function(func: &Function, patterns: &mut Vec<SessionRead>) {
    if let Some(pattern) = session_variable::session_read_of_function(func) {
        push_pattern_unique(patterns, pattern);
    }

    match &func.args {
        FunctionArguments::List(arg_list) => {
            for arg in &arg_list.args {
                match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
                    | FunctionArg::Named { arg: FunctionArgExpr::Expr(expr), .. }
                    | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(expr), .. } => {
                        collect_session_variable_patterns(expr, patterns);
                    }
                    _ => {}
                }
            }
        }
        // `ARRAY(<subquery>)`, the one call sqlparser gives a bare subquery.
        FunctionArguments::Subquery(query) => collect_patterns_from_query(query, patterns),
        FunctionArguments::None => {}
    }

    if let Some(filter) = &func.filter {
        collect_session_variable_patterns(filter, patterns);
    }

    if let Some(over) = &func.over
        && let sqlparser::ast::WindowType::WindowSpec(window_spec) = over
    {
        for expr in &window_spec.partition_by {
            collect_session_variable_patterns(expr, patterns);
        }
        for order_by_expr in &window_spec.order_by {
            collect_session_variable_patterns(&order_by_expr.expr, patterns);
        }
    }

    for order_by_expr in &func.within_group {
        collect_session_variable_patterns(&order_by_expr.expr, patterns);
    }
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn collect_patterns_from_table_factor(factor: &TableFactor, patterns: &mut Vec<SessionRead>) {
    match factor {
        TableFactor::Derived { subquery, .. } => {
            collect_patterns_from_query(subquery, patterns);
        }
        TableFactor::NestedJoin { table_with_joins, .. } => {
            collect_patterns_from_table_factor(&table_with_joins.relation, patterns);
            for join in &table_with_joins.joins {
                collect_patterns_from_table_factor(&join.relation, patterns);
            }
        }
        _ => {}
    }
}

fn collect_patterns_from_select(select: &sqlparser::ast::Select, patterns: &mut Vec<SessionRead>) {
    for table_with_joins in &select.from {
        collect_patterns_from_table_factor(&table_with_joins.relation, patterns);
        for join in &table_with_joins.joins {
            collect_patterns_from_table_factor(&join.relation, patterns);
            if let Some(JoinConstraint::On(expr)) = join_constraint_ref(&join.join_operator) {
                collect_session_variable_patterns(expr, patterns);
            }
            if let JoinOperator::AsOf { match_condition, .. } = &join.join_operator {
                collect_session_variable_patterns(match_condition, patterns);
            }
        }
    }

    if let Some(selection) = &select.selection {
        collect_session_variable_patterns(selection, patterns);
    }
    if let Some(having) = &select.having {
        collect_session_variable_patterns(having, patterns);
    }
    if let Some(qualify) = &select.qualify {
        collect_session_variable_patterns(qualify, patterns);
    }

    for item in &select.projection {
        if let sqlparser::ast::SelectItem::UnnamedExpr(expr)
        | sqlparser::ast::SelectItem::ExprWithAlias { expr, .. } = item
        {
            collect_session_variable_patterns(expr, patterns);
        }
    }

    if let sqlparser::ast::GroupByExpr::Expressions(exprs, _) = &select.group_by {
        for expr in exprs {
            collect_session_variable_patterns(expr, patterns);
        }
    }
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn collect_patterns_from_set_expr(
    set_expr: &sqlparser::ast::SetExpr,
    patterns: &mut Vec<SessionRead>,
) {
    match set_expr {
        sqlparser::ast::SetExpr::Select(select) => collect_patterns_from_select(select, patterns),
        sqlparser::ast::SetExpr::Query(query) => collect_patterns_from_query(query, patterns),
        sqlparser::ast::SetExpr::SetOperation { left, right, .. } => {
            collect_patterns_from_set_expr(left, patterns);
            collect_patterns_from_set_expr(right, patterns);
        }
        sqlparser::ast::SetExpr::Values(values) => {
            for row in &values.rows {
                for expr in &row.content {
                    collect_session_variable_patterns(expr, patterns);
                }
            }
        }
        _ => {}
    }
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn collect_patterns_from_query(query: &sqlparser::ast::Query, patterns: &mut Vec<SessionRead>) {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            collect_patterns_from_query(&cte.query, patterns);
        }
    }
    collect_patterns_from_set_expr(query.body.as_ref(), patterns);

    if let Some(order_by) = &query.order_by
        && let sqlparser::ast::OrderByKind::Expressions(exprs) = &order_by.kind
    {
        for order_expr in exprs {
            collect_session_variable_patterns(&order_expr.expr, patterns);
        }
    }

    if let Some(limit_clause) = &query.limit_clause {
        match limit_clause {
            sqlparser::ast::LimitClause::LimitOffset { limit, offset, limit_by } => {
                if let Some(limit) = limit {
                    collect_session_variable_patterns(limit, patterns);
                }
                if let Some(offset) = offset {
                    collect_session_variable_patterns(&offset.value, patterns);
                }
                for expr in limit_by {
                    collect_session_variable_patterns(expr, patterns);
                }
            }
            sqlparser::ast::LimitClause::OffsetCommaLimit { offset, limit } => {
                collect_session_variable_patterns(offset, patterns);
                collect_session_variable_patterns(limit, patterns);
            }
        }
    }

    if let Some(fetch) = &query.fetch
        && let Some(quantity) = &fetch.quantity
    {
        collect_session_variable_patterns(quantity, patterns);
    }
}

/// Collect every reading of the session an expression tree makes.
#[cfg_attr(feature = "std", recursive::recursive)]
fn collect_session_variable_patterns(expr: &Expr, patterns: &mut Vec<SessionRead>) {
    match expr {
        Expr::Identifier(_) => {
            if let Some(read) = session_variable::session_read(expr) {
                push_pattern_unique(patterns, read);
            }
        }
        Expr::Function(func) => collect_patterns_from_function(func, patterns),
        Expr::Subquery(query) | Expr::Exists { subquery: query, .. } => {
            collect_patterns_from_query(query, patterns);
        }
        Expr::In { expr: inner, target: InTarget::Subquery(subquery), .. } => {
            collect_session_variable_patterns(inner, patterns);
            collect_patterns_from_query(subquery, patterns);
        }
        _ => {
            for_each_child_expr(expr, &mut |child| {
                collect_session_variable_patterns(child, patterns);
            });
        }
    }
}

/// Validates that everything an expression reads of the session is declared:
/// each setting by the deployment and paired by a mapping, the acting role by
/// `with_runtime_role_function`, and the login role by the deployment.
///
/// # Errors
///
/// Returns the error naming the first missing declaration, the table and the
/// policy.
pub fn validate_session_variables(
    expr: &Expr,
    options: &Pg2SqliteOptions,
    table_name: &str,
    policy_name: &str,
) -> Result<(), Error> {
    let mut patterns = Vec::new();
    collect_session_variable_patterns(expr, &mut patterns);
    let context = format!(" in table '{table_name}', policy '{policy_name}'");
    for pattern in patterns {
        session_variable::check_read(&pattern, options, &context)?;
    }
    Ok(())
}

/// Validates stored policy literals and session mappings before translation.
///
/// # Errors
///
/// Returns a refusal naming the table and the policy when a clause holds a
/// literal whose stored value the input does not settle, and
/// `Error::SessionVariableMappingNotFound` if any policy contains a session
/// variable pattern without a corresponding SQLite function mapping.
pub fn validate_table_policies<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<(), Error> {
    for policy in table.policies(schema)? {
        for clause in [policy.using_expression(schema), policy.check_expression(schema)] {
            let clause = clause.map_err(|error| unreadable_clause(table.table_name(), error))?;
            if let Some(expr) = clause {
                validate_session_variables(expr, options, table.table_name(), policy.name())?;
            }
        }
    }
    Ok(())
}

/// The refusal of a policy on `table_name` holding a literal `sql-traits`
/// cannot read as the value PostgreSQL stored, or `error` itself when it is
/// another lookup failure.
fn unreadable_clause(table_name: &str, error: LookupError) -> Error {
    use sql_values::postgres::DateTimeError;

    let LookupError::PolicyLiteralUnreadable { policy, literal, data_type, reason } = error else {
        return error.into();
    };
    let remedy = match reason {
        DateTimeError::NeedsTimeZone => {
            " Declare the server's zone with `Deployment::with_default_time_zone`, or write the \
             literal with its offset."
        }
        DateTimeError::NeedsDateOrder => " Write the date as YYYY-MM-DD.",
        DateTimeError::NeedsCurrentTime => {
            " PostgreSQL stores the moment it created the policy, which the translation cannot \
             know. Write that moment as the literal."
        }
        _ => "",
    };
    Error::forward_refusal(format!(
        "policy '{policy}' on table '{table_name}' holds the literal '{literal}', which \
         PostgreSQL reads as {data_type} when it creates the policy, and the translation cannot \
         read it that way ({reason}).{remedy}"
    ))
}

/// How qualified column references are rewritten during expression
/// transformation.
///
/// `prefix` replaces the guarded table's name in a reference qualified by it,
/// with `NEW` or `OLD` depending on which row the surrounding trigger clause
/// constrains. `table_rename` rewrites such a reference to the renamed backing
/// table when there is no prefix. A bare reference to the guarded row is
/// qualified before the transformation, by [`qualify_row_columns`].
struct ColumnRefStrategy<'a> {
    prefix: Option<&'a str>,
    table_rename: Option<(&'a str, &'a str)>,
}

impl ColumnRefStrategy<'_> {
    fn table_rename(&self) -> Option<(&str, &str)> {
        self.table_rename
    }

    fn subquery_prefix(&self) -> Option<&str> {
        self.prefix
    }
}

fn transform_function_argument_clause_rls<DB: sql_traits::traits::DatabaseLike>(
    clause: &FunctionArgumentClause,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    strategy: &ColumnRefStrategy<'_>,
) -> FunctionArgumentClause {
    match clause {
        FunctionArgumentClause::OrderBy(order_by_exprs) => {
            FunctionArgumentClause::OrderBy(
                order_by_exprs
                    .iter()
                    .map(|ob| {
                        let mut transformed = ob.clone();
                        transformed.expr =
                            transform_expr_generic(&ob.expr, options, table, schema, strategy);
                        transformed
                    })
                    .collect(),
            )
        }
        FunctionArgumentClause::Limit(e) => {
            FunctionArgumentClause::Limit(transform_expr_generic(
                e, options, table, schema, strategy,
            ))
        }
        FunctionArgumentClause::Having(HavingBound(kind, e)) => {
            FunctionArgumentClause::Having(HavingBound(
                *kind,
                transform_expr_generic(e, options, table, schema, strategy),
            ))
        }
        FunctionArgumentClause::OnOverflow(ListAggOnOverflow::Truncate { filler, with_count }) => {
            FunctionArgumentClause::OnOverflow(ListAggOnOverflow::Truncate {
                filler: filler
                    .as_ref()
                    .map(|e| Box::new(transform_expr_generic(e, options, table, schema, strategy))),
                with_count: *with_count,
            })
        }
        other => other.clone(),
    }
}

fn transform_window_frame_bound_rls<DB: sql_traits::traits::DatabaseLike>(
    bound: &sqlparser::ast::WindowFrameBound,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    strategy: &ColumnRefStrategy<'_>,
) -> sqlparser::ast::WindowFrameBound {
    match bound {
        sqlparser::ast::WindowFrameBound::Preceding(Some(e)) => {
            sqlparser::ast::WindowFrameBound::Preceding(Some(Box::new(transform_expr_generic(
                e, options, table, schema, strategy,
            ))))
        }
        sqlparser::ast::WindowFrameBound::Following(Some(e)) => {
            sqlparser::ast::WindowFrameBound::Following(Some(Box::new(transform_expr_generic(
                e, options, table, schema, strategy,
            ))))
        }
        other => other.clone(),
    }
}

#[allow(clippy::too_many_lines)]
#[cfg_attr(feature = "std", recursive::recursive)]
fn transform_expr_generic<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    strategy: &ColumnRefStrategy<'_>,
) -> Expr {
    let recurse = |e: &Expr| transform_expr_generic(e, options, table, schema, strategy);

    match expr {
        // A cast over the caller's identity is left standing here and resolved
        // by the expression translator, which owns the mapping for every
        // statement kind. Doing it twice was how the type check the mapping
        // records came to apply to a query but not to a policy.
        Expr::Cast { expr: inner, data_type, format, kind } => {
            Expr::Cast {
                expr: Box::new(recurse(inner)),
                data_type: data_type.clone(),
                format: format.clone(),
                kind: kind.clone(),
            }
        }

        Expr::Function(func) => {
            let transform_list = |list: &FunctionArgumentList| {
                FunctionArgumentList {
                    duplicate_treatment: list.duplicate_treatment,
                    args: list
                        .args
                        .iter()
                        .map(|arg| transform_function_arg_with_rls(arg, &recurse))
                        .collect(),
                    clauses: list
                        .clauses
                        .iter()
                        .map(|clause| {
                            transform_function_argument_clause_rls(
                                clause, options, table, schema, strategy,
                            )
                        })
                        .collect(),
                }
            };
            let transformed_args = match &func.args {
                FunctionArguments::List(arg_list) => {
                    FunctionArguments::List(transform_list(arg_list))
                }
                FunctionArguments::Subquery(query) => {
                    FunctionArguments::Subquery(Box::new(transform_query(
                        query,
                        options,
                        table,
                        schema,
                        strategy.subquery_prefix(),
                        strategy.table_rename(),
                    )))
                }
                FunctionArguments::None => FunctionArguments::None,
            };

            let transformed_filter = func.filter.as_ref().map(|expr| Box::new(recurse(expr)));

            let transformed_over = func.over.as_ref().map(|window| {
                match window {
                    WindowType::WindowSpec(window_spec) => {
                        WindowType::WindowSpec(sqlparser::ast::WindowSpec {
                            window_name: window_spec.window_name.clone(),
                            partition_by: window_spec.partition_by.iter().map(&recurse).collect(),
                            order_by: window_spec
                                .order_by
                                .iter()
                                .map(|order_by_expr| {
                                    let mut transformed = order_by_expr.clone();
                                    transformed.expr = recurse(&order_by_expr.expr);
                                    transformed
                                })
                                .collect(),
                            window_frame: window_spec.window_frame.as_ref().map(|frame| {
                                sqlparser::ast::WindowFrame {
                                    units: frame.units,
                                    start_bound: transform_window_frame_bound_rls(
                                        &frame.start_bound,
                                        options,
                                        table,
                                        schema,
                                        strategy,
                                    ),
                                    end_bound: frame.end_bound.as_ref().map(|b| {
                                        transform_window_frame_bound_rls(
                                            b, options, table, schema, strategy,
                                        )
                                    }),
                                    exclusion: frame.exclusion,
                                }
                            }),
                        })
                    }
                    WindowType::NamedWindow(named_window) => {
                        WindowType::NamedWindow(named_window.clone())
                    }
                }
            });

            let transformed_within_group = func
                .within_group
                .iter()
                .map(|order_by_expr| {
                    let mut transformed = order_by_expr.clone();
                    transformed.expr = recurse(&order_by_expr.expr);
                    transformed
                })
                .collect();

            let transformed_parameters = match &func.parameters {
                FunctionArguments::List(param_list) => {
                    FunctionArguments::List(transform_list(param_list))
                }
                other => other.clone(),
            };

            Expr::Function(Function {
                name: func.name.clone(),
                uses_odbc_syntax: func.uses_odbc_syntax,
                keep: func.keep.clone(),
                parameters: transformed_parameters,
                args: transformed_args,
                filter: transformed_filter,
                null_treatment: func.null_treatment,
                over: transformed_over,
                within_group: transformed_within_group,
            })
        }

        // Handle already-qualified identifiers (e.g., table.column)
        Expr::CompoundIdentifier(idents) => {
            if let Some((old_name, new_name)) = strategy.table_rename()
                && idents.len() >= 2
                && idents[0].value.to_lowercase() == old_name.to_lowercase()
            {
                let mut new_idents = idents.clone();
                new_idents[0] = Ident::new(strategy.prefix.unwrap_or(new_name));
                return Expr::CompoundIdentifier(new_idents);
            }
            Expr::CompoundIdentifier(idents.clone())
        }

        // Handle subqueries with transform_query (not just expr recursion)
        Expr::Exists { subquery, negated } => {
            Expr::Exists {
                subquery: Box::new(transform_query(
                    subquery,
                    options,
                    table,
                    schema,
                    strategy.subquery_prefix(),
                    strategy.table_rename(),
                )),
                negated: *negated,
            }
        }

        Expr::Subquery(subquery) => {
            Expr::Subquery(Box::new(transform_query(
                subquery,
                options,
                table,
                schema,
                strategy.subquery_prefix(),
                strategy.table_rename(),
            )))
        }

        Expr::In { expr: inner, target: InTarget::Subquery(subquery), negated, global } => {
            Expr::In {
                expr: Box::new(recurse(inner)),
                target: InTarget::Subquery(Box::new(transform_query(
                    subquery,
                    options,
                    table,
                    schema,
                    strategy.subquery_prefix(),
                    strategy.table_rename(),
                ))),
                negated: *negated,
                global: *global,
            }
        }

        // All other variants: delegate structural recursion to
        // map_expr_children
        other => map_expr_children(other, &recurse),
    }
}

fn transform_expr<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    prefix: Option<&str>,
    table_rename: Option<(&str, &str)>,
) -> Expr {
    transform_expr_generic(
        expr,
        options,
        table,
        schema,
        &ColumnRefStrategy { prefix, table_rename },
    )
}

fn transform_query<DB: sql_traits::traits::DatabaseLike>(
    query: &sqlparser::ast::Query,
    options: &crate::options::TranslationContext<'_, DB>,
    table: &DB::Table,
    schema: &DB,
    prefix: Option<&str>,
    outer_table: Option<(&str, &str)>,
) -> sqlparser::ast::Query {
    let mut transformed = query.clone();
    let context = SubqueryTransformContext { options, table, schema, prefix, outer_table };

    *transformed.body = transform_set_expr(&query.body, &context);

    // ORDER BY, LIMIT and FETCH sit outside the body's expressions.
    let scope = match query.body.as_ref() {
        sqlparser::ast::SetExpr::Select(select) => context.within(&select.from),
        _ => context,
    };
    let Some((outer_name, renamed)) = scope.outer_table else { return transformed };
    let rewrite = |expr: &Expr| transform_outer_table_refs(expr, outer_name, prefix, Some(renamed));

    if let Some(order_by) = &mut transformed.order_by
        && let sqlparser::ast::OrderByKind::Expressions(exprs) = &mut order_by.kind
    {
        for order_expr in exprs {
            order_expr.expr = rewrite(&order_expr.expr);
        }
    }

    if let Some(limit_clause) = &mut transformed.limit_clause {
        match limit_clause {
            sqlparser::ast::LimitClause::LimitOffset { limit, offset, limit_by } => {
                if let Some(limit) = limit {
                    *limit = rewrite(limit);
                }
                if let Some(offset) = offset {
                    offset.value = rewrite(&offset.value);
                }
                for key in limit_by {
                    *key = rewrite(key);
                }
            }
            sqlparser::ast::LimitClause::OffsetCommaLimit { offset, limit } => {
                *offset = rewrite(offset);
                *limit = rewrite(limit);
            }
        }
    }

    if let Some(fetch) = &mut transformed.fetch
        && let Some(quantity) = &mut fetch.quantity
    {
        *quantity = rewrite(quantity);
    }

    transformed
}

/// Transforms every position inside a `SetExpr`: the `Select` case handles
/// `from`, `selection`, `projection`, `having`, `qualify`, and `group_by` as
/// before; the `SetOperation` case recurses into both arms so that an outer
/// table reference inside any arm (e.g. a `UNION ALL`) is reached; the `Query`
/// case calls `transform_query` on the nested query.
#[cfg_attr(feature = "std", recursive::recursive)]
fn transform_set_expr<DB: sql_traits::traits::DatabaseLike>(
    set_expr: &sqlparser::ast::SetExpr,
    context: &SubqueryTransformContext<'_, DB>,
) -> sqlparser::ast::SetExpr {
    match set_expr {
        sqlparser::ast::SetExpr::Select(select) => {
            let mut transformed = select.as_ref().clone();
            let inner = context.within(&select.from);
            for table_with_joins in &mut transformed.from {
                transform_table_with_joins_for_subquery(table_with_joins, context, &inner);
            }

            let rewrite_expr = |expr: &Expr| transform_subquery_expression(expr, &inner);

            if let Some(selection) = &mut transformed.selection {
                *selection = rewrite_expr(selection);
            }

            for item in &mut transformed.projection {
                if let sqlparser::ast::SelectItem::UnnamedExpr(expr)
                | sqlparser::ast::SelectItem::ExprWithAlias { expr, .. } = item
                {
                    *expr = rewrite_expr(expr);
                }
            }

            if let Some(having) = &mut transformed.having {
                *having = rewrite_expr(having);
            }

            if let Some(qualify) = &mut transformed.qualify {
                *qualify = rewrite_expr(qualify);
            }

            if let sqlparser::ast::GroupByExpr::Expressions(group_exprs, _) =
                &mut transformed.group_by
            {
                for group_expr in group_exprs {
                    *group_expr = rewrite_expr(group_expr);
                }
            }

            sqlparser::ast::SetExpr::Select(Box::new(transformed))
        }

        sqlparser::ast::SetExpr::SetOperation { op, set_quantifier, left, right } => {
            sqlparser::ast::SetExpr::SetOperation {
                op: *op,
                set_quantifier: *set_quantifier,
                left: Box::new(transform_set_expr(left, context)),
                right: Box::new(transform_set_expr(right, context)),
            }
        }

        sqlparser::ast::SetExpr::Query(inner_query) => {
            sqlparser::ast::SetExpr::Query(Box::new(transform_query(
                inner_query,
                context.options,
                context.table,
                context.schema,
                context.prefix,
                context.outer_table,
            )))
        }

        other => other.clone(),
    }
}

fn transform_subquery_expression<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    context: &SubqueryTransformContext<'_, DB>,
) -> Expr {
    transform_expr_generic(
        expr,
        context.options,
        context.table,
        context.schema,
        &ColumnRefStrategy { prefix: context.prefix, table_rename: context.outer_table },
    )
}

struct SubqueryTransformContext<'a, DB: sql_traits::traits::DatabaseLike> {
    options: &'a crate::options::TranslationContext<'a, DB>,
    table: &'a DB::Table,
    schema: &'a DB,
    prefix: Option<&'a str>,
    /// The guarded table's name and its backing table's, `None` once a `FROM`
    /// item in scope exposes the name and so shadows the guarded row.
    outer_table: Option<(&'a str, &'a str)>,
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for SubqueryTransformContext<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for SubqueryTransformContext<'_, DB> {}

impl<DB: sql_traits::traits::DatabaseLike> SubqueryTransformContext<'_, DB> {
    /// The context of the expressions a `SELECT` reading `from` holds.
    fn within(&self, from: &[sqlparser::ast::TableWithJoins]) -> Self {
        let Some((outer_name, _)) = self.outer_table else { return *self };
        let mut names = Vec::new();
        for item in from {
            from_names(item, &mut names);
        }
        if holds(&names, &Ident::new(outer_name)) {
            Self { outer_table: None, ..*self }
        } else {
            *self
        }
    }
}

/// Transforms the items of `table_with_joins`, whose `FROM` list `inner` is
/// the scope of and `context` the enclosing one.
fn transform_table_with_joins_for_subquery<DB: sql_traits::traits::DatabaseLike>(
    table_with_joins: &mut sqlparser::ast::TableWithJoins,
    context: &SubqueryTransformContext<'_, DB>,
    inner: &SubqueryTransformContext<'_, DB>,
) {
    transform_table_factor_for_subquery(&mut table_with_joins.relation, context, inner);

    for join in &mut table_with_joins.joins {
        transform_table_factor_for_subquery(&mut join.relation, context, inner);
        transform_join_operator_for_subquery(&mut join.join_operator, inner);
    }
}

fn transform_table_factor_for_subquery<DB: sql_traits::traits::DatabaseLike>(
    factor: &mut TableFactor,
    context: &SubqueryTransformContext<'_, DB>,
    inner: &SubqueryTransformContext<'_, DB>,
) {
    match factor {
        TableFactor::Derived { lateral, subquery, .. } => {
            // Only a `LATERAL` derived table sees its sibling `FROM` items.
            let scope = if *lateral { inner } else { context };
            **subquery = transform_query(
                subquery,
                scope.options,
                scope.table,
                scope.schema,
                scope.prefix,
                scope.outer_table,
            );
        }
        TableFactor::NestedJoin { table_with_joins, .. } => {
            transform_table_with_joins_for_subquery(table_with_joins, context, inner);
        }
        _ => {}
    }
}

fn transform_join_operator_for_subquery<DB: sql_traits::traits::DatabaseLike>(
    join_operator: &mut JoinOperator,
    context: &SubqueryTransformContext<'_, DB>,
) {
    if let Some(JoinConstraint::On(expr)) = join_constraint_mut(join_operator) {
        *expr = transform_subquery_expression(expr, context);
    }

    if let JoinOperator::AsOf { match_condition, .. } = join_operator {
        *match_condition = transform_subquery_expression(match_condition, context);
    }
}

fn transform_function_arg_with_rls(
    arg: &FunctionArg,
    transform_fn: &impl Fn(&Expr) -> Expr,
) -> FunctionArg {
    let transform_arg_expr = |arg_expr: &FunctionArgExpr| -> FunctionArgExpr {
        match arg_expr {
            FunctionArgExpr::Expr(e) => FunctionArgExpr::Expr(transform_fn(e)),
            other => other.clone(),
        }
    };
    match arg {
        FunctionArg::Named { name, arg, operator } => {
            FunctionArg::Named {
                name: name.clone(),
                arg: transform_arg_expr(arg),
                operator: operator.clone(),
            }
        }
        FunctionArg::ExprNamed { name, arg, operator } => {
            FunctionArg::ExprNamed {
                name: name.clone(),
                arg: transform_arg_expr(arg),
                operator: operator.clone(),
            }
        }
        FunctionArg::Unnamed(arg) => FunctionArg::Unnamed(transform_arg_expr(arg)),
    }
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn transform_outer_table_refs(
    expr: &Expr,
    outer_table_name: &str,
    prefix: Option<&str>,
    renamed_table: Option<&str>,
) -> Expr {
    let recurse = |e: &Expr| transform_outer_table_refs(e, outer_table_name, prefix, renamed_table);

    match expr {
        Expr::CompoundIdentifier(idents) => {
            // Check if this is a reference to the outer table
            if idents.len() >= 2
                && idents[0].value.to_lowercase() == outer_table_name.to_lowercase()
            {
                let mut new_idents = idents.clone();
                if let Some(pfx) = prefix {
                    // In trigger context: ownables.id -> OLD.id or NEW.id
                    new_idents[0] = Ident::new(pfx);
                } else if let Some(renamed) = renamed_table {
                    // In view context: ownables.id -> ownables_rls.id
                    new_idents[0] = Ident::new(renamed);
                }
                return Expr::CompoundIdentifier(new_idents);
            }
            Expr::CompoundIdentifier(idents.clone())
        }

        // A call falls through: `map_expr_children` walks every expression it
        // carries, arguments, `FILTER`, `WITHIN GROUP` and the `OVER` window
        // alike. The arm that used to stand here rewrote the first two and
        // cloned the rest, so an outer reference inside `PARTITION BY`
        // survived into the trigger.
        other => map_expr_children(other, &recurse),
    }
}

/// Computes the predicate the RLS view applies on the read path.
///
/// Single source of truth for whether a table's view denies every row, shared
/// by the view generator and the decision to emit validation triggers, so the
/// two cannot drift into disagreeing about the same table.
fn rls_read_predicate<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<PolicyPredicate, Error> {
    let rows = row_security(table, schema, RowStatement::Select, options)?;
    combine_policy_predicates(
        rows.gate(GatedCommand::Select, RowVersion::Existing),
        PolicyBindings { prefix: None, substitutions: &[], filled: &[] },
        options,
        table,
        schema,
        emit,
    )
}

/// What `read` answers of `table`, kept among `answers` for the batch
/// `options` translates when the batch holds `schema`.
///
/// The answer belongs to the table, so `read` is handed the context declaring
/// it, written against `schema`, whatever position the caller asks from.
///
/// # Errors
///
/// Fails as `read` does.
fn kept_for_table<T: Clone, DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    answers: impl Fn(&mut BatchCache) -> &mut RoleAnswers<T>,
    read: impl FnOnce(&crate::options::TranslationContext<'_, DB>) -> Result<T, Error>,
) -> Result<T, Error> {
    let holder = address(schema);
    let at = (holder, address(table));
    let role = options.role_in_force();
    let cache = options.batch_cache();
    if let Some(kept) = answers(&mut cache.borrow_mut()).of(at, role) {
        return Ok(kept.clone());
    }
    let declaring = options.declaring();
    let answer = read(&declaring.with_written_schema(schema))?;
    let mut cache = cache.borrow_mut();
    if cache.holds(holder) {
        answers(&mut cache).keep(at, role, answer.clone());
    }
    Ok(answer)
}

/// The `SELECT` policies that may hide rows of `table` from the acting role,
/// permissive ones first, or `None` when the role reads every row, as the
/// view [`rls_read_predicate`] builds reads them, kept as [`kept_for_table`]
/// does.
///
/// # Errors
///
/// Fails as [`rls_read_predicate`] does.
pub(crate) fn hiding_policies<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Hiding, Error> {
    if !table.has_row_level_security(schema)? {
        return Ok(None);
    }
    kept_for_table(
        table,
        schema,
        options,
        |cache| &mut cache.hiding_policies,
        |options| read_hiding_policies(table, schema, options),
    )
}

/// [`hiding_policies`] of `table`, under row-level security, read in
/// `options`, the context declaring it.
fn read_hiding_policies<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Hiding, Error> {
    // The view reports what its predicate loses, so this second reading of
    // the same policies reports nothing.
    if matches!(rls_read_predicate(table, schema, options, &mut |_| {})?, PolicyPredicate::AllowAll)
    {
        return Ok(None);
    }
    let rows = row_security(table, schema, RowStatement::Select, options)?;
    // A table whose policies hide rows gates its `SELECT`, every policy once.
    let names =
        rows.gate(GatedCommand::Select, RowVersion::Existing).map_or_else(Rc::default, |gate| {
            let terms = gate.permissive().iter().chain(gate.restrictive());
            terms.map(|term| term.policy().name().to_string()).collect()
        });
    Ok(Some(names))
}

/// The acting roles the `SELECT` policies of `table` may hide a row from,
/// `None` when every role reads every row, as [`hiding_policies`] answers,
/// kept as [`kept_for_table`] does.
///
/// # Errors
///
/// Fails as [`rls_read_predicate`] does.
pub(crate) fn roles_missing_rows<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<RoleSet>, Error> {
    if !table.has_row_level_security(schema)? {
        return Ok(None);
    }
    kept_for_table(
        table,
        schema,
        options,
        |cache| &mut cache.missing_rows,
        |options| read_roles_missing_rows(table, schema, options),
    )
}

/// [`roles_missing_rows`] of `table`, under row-level security, read in
/// `options`, the context declaring it.
fn read_roles_missing_rows<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<RoleSet>, Error> {
    let rows = row_security(table, schema, RowStatement::Select, options)?;
    let Some(gate) = rows.gate(GatedCommand::Select, RowVersion::Existing) else {
        return Ok(None);
    };
    // The roles `term` binds, by whether it passes them every row.
    let passing = |term: &GateTerm<'_, DB>| {
        let bindings = PolicyBindings { prefix: None, substitutions: &[], filled: &[] };
        term_arms(term, schema, options, &mut |_| {}, |options, emit| {
            translated_term(term, bindings, options, table, schema, emit)
                .map(|condition| constant_truth(&condition) == Some(true))
        })
        .map(|arms| {
            arms.into_iter()
                .filter(|(_, arm)| matches!(arm, Arm::Answer(true)))
                .fold(term.bound().none_of(), |passing, (roles, _)| passing.union(&roles))
        })
    };
    let mut admitted = gate.held().complement();
    for term in gate.permissive() {
        admitted = admitted.union(&passing(term)?);
    }
    let mut missing = admitted.complement();
    for term in gate.restrictive() {
        missing = missing.union(&term.bound().without(&passing(term)?));
    }
    Ok((!missing.is_none()).then_some(missing))
}

/// A clause of a policy the replica enforces.
pub(crate) struct EnforcedClause<'s> {
    /// The policy's name.
    pub(crate) policy: &'s str,
    /// The clause, each condition in it the acting role decides written as
    /// its value, as [`decided_term`] writes it.
    pub(crate) condition: Rc<Expr>,
    /// Whether the clause judges a row the table stores, its columns read
    /// from the stored row, rather than the row an `INSERT` proposes.
    pub(crate) stored: bool,
}

/// Each clause of a policy the replica enforces on `table` for a role it
/// serves, once for the roles deciding its conditions alike.
///
/// # Errors
///
/// Fails as [`row_security`] and [`decided_term`] do.
pub(crate) fn enforced_policy_clauses<'s, DB: sql_traits::traits::DatabaseLike>(
    table: &'s DB::Table,
    schema: &'s DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<EnforcedClause<'s>>, Error> {
    let mut clauses = Vec::new();
    if !table.has_row_level_security(schema)? {
        return Ok(clauses);
    }
    let mut seen: Vec<(&'s str, &'s Expr, bool)> = Vec::new();
    for statement in [
        RowStatement::Select,
        RowStatement::Insert { returning: false },
        RowStatement::Update { reads: true },
        RowStatement::Delete { reads: true },
    ] {
        let Rows::Gated(gates) = row_security(table, schema, statement, options)? else {
            continue;
        };
        for gate in &gates {
            for term in gate.permissive().iter().chain(gate.restrictive()) {
                let (policy, stored) = (term.policy().name(), gate.row() != RowVersion::Inserted);
                let clause = (policy, term.expression(), stored);
                if !seen.contains(&clause) {
                    seen.push(clause);
                    let arms = term_arms(term, schema, options, &mut |_| {}, |options, _| {
                        decided_term(term, table, schema, options)
                    })?;
                    clauses.extend(arms.into_iter().filter_map(|(_, arm)| {
                        match arm {
                            Arm::Answer(condition) => {
                                Some(EnforcedClause { policy, condition, stored })
                            }
                            Arm::Denied(..) => None,
                        }
                    }));
                }
            }
        }
    }
    Ok(clauses)
}

/// What the names of the guards that may judge the stored row end in, after
/// the backing table's.
const INSERT_CHECK: &str = "insert_check";
const UPDATE_STORED_CHECK: &str = "update_stored_check";

/// What ends the name of a guard refusing the roles that only read its table.
const READ_ONLY_CHECK: &str = "read_only_check";

/// What ends the name of a guard refusing the roles that lack one privilege
/// and hold another.
const PRIVILEGE_CHECK: &str = "privilege_check";

pub(super) fn generated_object_name(name: &str) -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(quoted_ident(name))])
}

fn generate_rls_view_statement_with_context<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    grants: &RoleTable,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Statement, Error> {
    let selection = shown_selection(table, schema, options, emit)?;
    Ok(backing_view(&RlsTriggerContext::new(table, options), grants, selection))
}

/// The rows of `table` its view shows the acting roles.
///
/// # Errors
///
/// Fails as [`shown_selection`] does.
pub(super) fn shown_rows<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Query, Error> {
    let grants = RoleTable::acting(table, schema, options)?;
    let selection = if table.has_row_level_security(schema)? {
        shown_selection(table, schema, options, &mut |_| {})?
    } else {
        None
    };
    Ok(backing_rows(&RlsTriggerContext::new(table, options), &grants, selection))
}

/// The condition the view of `table`, which has row-level security, shows a
/// row under.
///
/// # Errors
///
/// Fails as [`rls_read_predicate`] and [`read_in_place`] do.
fn shown_selection<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, Error> {
    let predicate = rls_read_predicate(table, schema, options, emit)?;
    let mut selection = acting_read_filter(predicate, table, schema, options)?;
    if let Some(selection) = &mut selection {
        read_in_place(selection, table, schema, options)?;
    }
    Ok(selection)
}

/// The relations standing for `table`, which no acting role reads, a backing
/// table holding its columns and nothing else the source declares, and the
/// view over it. Neither ever holds a row, so nothing left out would be
/// observed, and a definition SQLite has no form for refuses no batch.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(crate) fn unread_table<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    grants: &RoleTable,
) -> Result<Vec<Statement>, Error> {
    let ctx = RlsTriggerContext::new(table, options);
    let mut backing = ast_builder::blank_create_table(generated_object_name(&ctx.inner_table_name));
    backing.columns = table
        .columns(schema)?
        .map(|column| {
            let data_type = translate_data_type(
                crate::impls::type_kind::column_type(column, schema),
                schema,
                options,
            )
            .unwrap_or(DataType::Unspecified);
            ColumnDef { name: quoted_ident(column.column_name()), data_type, options: Vec::new() }
        })
        .collect();
    Ok(vec![Statement::CreateTable(backing), backing_view(&ctx, grants, None)])
}

/// The view named after the table, reading the columns `grants` list from the
/// backing table, filtered by `selection`.
fn backing_view(
    ctx: &RlsTriggerContext<'_>,
    grants: &RoleTable,
    selection: Option<Expr>,
) -> Statement {
    ast_builder::create_view(
        generated_object_name(ctx.table_name),
        Vec::new(),
        backing_rows(ctx, grants, selection),
    )
}

/// The columns of the backing table `grants` list, filtered by `selection`.
fn backing_rows(
    ctx: &RlsTriggerContext<'_>,
    grants: &RoleTable,
    selection: Option<Expr>,
) -> sqlparser::ast::Query {
    rows_of(generated_object_name(&ctx.inner_table_name), grants, selection)
}

/// The columns of `relation` that `grants` list, filtered by `selection`.
fn rows_of(
    relation: ObjectName,
    grants: &RoleTable,
    selection: Option<Expr>,
) -> sqlparser::ast::Query {
    let projection = grants
        .column_names()
        .map(|column| SelectItem::UnnamedExpr(Expr::Identifier(quoted_ident(column))))
        .collect();
    make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            projection,
            from_relation(plain_table_factor(relation)),
            selection,
        ))),
    )
}

/// The rows of `table` a view owned by `owner` reads, as the body of a
/// derived table standing for the table, every column of `backing`, the
/// backing table, read through `owner`'s `SELECT` policies. `None` where the
/// policies exempt `owner`, who reads `backing` itself.
///
/// The view runs in the caller's session, so a `current_user` in the policies
/// is the caller, as PostgreSQL evaluates it.
///
/// # Errors
///
/// Fails as [`rls_read_predicate`] does.
pub(crate) fn owner_read_rows<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    owner: &<DB as DatabaseLike>::Role,
    backing: &ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<sqlparser::ast::Query>, Error> {
    let owner = ActingRole::Declared(owner);
    let rows = settled_rows(table, schema, RowStatement::Select, owner, options)?;
    if matches!(rows, Rows::Exempt) {
        return Ok(None);
    }
    let predicate = combine_policy_predicates(
        rows.gate(GatedCommand::Select, RowVersion::Existing),
        PolicyBindings { prefix: None, substitutions: &[], filled: &[] },
        options,
        table,
        schema,
        emit,
    )?;
    let grants = RoleTable::of(table, None, schema)?;
    Ok(Some(rows_of(backing.clone(), &grants, read_filter(predicate, options))))
}

/// A write through a view running as `owner`, whom `table`'s policies bind.
pub(crate) struct OwnerWrite<'a, DB: sql_traits::traits::DatabaseLike> {
    /// The table the write lands on.
    pub(crate) table: &'a DB::Table,
    /// The view's owner.
    pub(crate) owner: &'a <DB as DatabaseLike>::Role,
    /// The command written.
    pub(crate) event: crate::impls::derived_writes::Event,
    /// The condition picking the backing row the trigger's `OLD` stands for,
    /// `None` for an insert.
    pub(crate) existing: Option<Expr>,
    /// The condition picking the backing row the write leaves, `None` where
    /// the write cannot name it.
    pub(crate) written: Option<Expr>,
}

impl<DB: sql_traits::traits::DatabaseLike> OwnerWrite<'_, DB> {
    /// The statements holding the write to `owner`'s policies, the first to
    /// run before the write and the second after it.
    ///
    /// Before an `UPDATE` or `DELETE`, the trigger leaves alone the backing
    /// row `existing` picks where the command's `USING` clauses hide it, as
    /// PostgreSQL skips such a row. The rows reach the trigger through the
    /// view, which has already read them through `owner`'s `SELECT` policies.
    /// After an `INSERT` or `UPDATE`, it refuses the stored row `written`
    /// picks where it fails `WITH CHECK` or, read back, the `SELECT` policies.
    /// A refusal after the write backs it out, and it judges the row a
    /// `BEFORE` trigger returned, as PostgreSQL does.
    ///
    /// The policies run in the caller's session, so a `current_user` in them
    /// is the caller, as PostgreSQL evaluates it.
    ///
    /// # Errors
    ///
    /// Fails as [`row_security`] and translating the policies do.
    pub(crate) fn guards(
        mut self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<(Vec<Statement>, Vec<Statement>), Error> {
        use crate::impls::derived_writes::Event;
        let statement = match self.event {
            Event::Insert => RowStatement::Insert { returning: false },
            Event::Update => RowStatement::Update { reads: true },
            Event::Delete | Event::Truncate => RowStatement::Delete { reads: true },
        };
        let owner = ActingRole::Declared(self.owner);
        let rows = settled_rows(self.table, schema, statement, owner, options)?;
        let mut combine = |command, row| {
            combine_policy_predicates(
                rows.gate(command, row),
                PolicyBindings { prefix: None, substitutions: &[], filled: &[] },
                options,
                self.table,
                schema,
                &mut *emit,
            )
        };
        let (skipped, check, read_back, command) = match self.event {
            Event::Insert => {
                (
                    None,
                    combine(GatedCommand::Insert, RowVersion::Inserted)?,
                    combine(GatedCommand::Select, RowVersion::Inserted)?,
                    WriteCommand::Insert,
                )
            }
            Event::Update => {
                (
                    Some((
                        GatedCommand::Update,
                        combine(GatedCommand::Update, RowVersion::Existing)?,
                    )),
                    combine(GatedCommand::Update, RowVersion::Updated)?,
                    combine(GatedCommand::Select, RowVersion::Updated)?,
                    WriteCommand::Update,
                )
            }
            Event::Delete | Event::Truncate => {
                (
                    Some((
                        GatedCommand::Delete,
                        combine(GatedCommand::Delete, RowVersion::Existing)?,
                    )),
                    PolicyPredicate::AllowAll,
                    PolicyPredicate::AllowAll,
                    WriteCommand::Delete,
                )
            }
        };
        let table_name = self.table.table_name();
        let before = match (skipped, self.existing.take()) {
            (Some((gated, using)), Some(existing)) => {
                let denies = rows.has_no_policy(gated, RowVersion::Existing);
                self.skip(existing, using, denies, command, options)
            }
            _ => None,
        };
        let message = if self.event == Event::Insert
            && rows.has_no_policy(GatedCommand::Insert, RowVersion::Inserted)
        {
            no_policy(command, table_name)
        } else {
            RLS_VIOLATION.to_string()
        };
        let written = self.written.take();
        let after = self.refuse(written, violation([check, read_back], options), &message, options);
        Ok((before.into_iter().collect(), after.into_iter().collect()))
    }

    /// The statement leaving alone the existing row `existing` picks where
    /// `using` does not admit it, or, where the command has no policy,
    /// `denies`, every row, which strict write denial refuses instead.
    fn skip(
        &self,
        existing: Expr,
        using: PolicyPredicate,
        denies: bool,
        command: WriteCommand,
        options: &Pg2SqliteOptions,
    ) -> Option<Statement> {
        let predicate = match using {
            PolicyPredicate::AllowAll if !denies => return None,
            PolicyPredicate::Expr(predicate) if !denies => predicate,
            _ if options.is_strict_rls_write_deny() => {
                return Some(ast_builder::raise_statement(
                    "ABORT",
                    Some(&no_policy(command, self.table.table_name())),
                    write_guard_condition_expr(None, options),
                ));
            }
            _ => {
                return Some(ast_builder::raise_statement(
                    "IGNORE",
                    None,
                    write_guard_condition_expr(None, options),
                ));
            }
        };
        let admitted = Expr::BinaryOp {
            left: Box::new(Expr::Nested(Box::new(existing))),
            op: BinaryOperator::And,
            right: Box::new(Expr::Nested(Box::new(policy_or_exemption_expr(*predicate, options)))),
        };
        Some(ast_builder::raise_statement(
            "IGNORE",
            None,
            Some(self.stored(admitted, true, options)),
        ))
    }

    /// The statement refusing with `message` the row `written` picks where
    /// `failing` describes it, `None` where no row fails.
    fn refuse(
        &self,
        written: Option<Expr>,
        failing: Violation,
        message: &str,
        options: &Pg2SqliteOptions,
    ) -> Option<Statement> {
        let failing = match failing {
            Violation::Rows(None) => return None,
            Violation::Every => None,
            Violation::Rows(Some(failing)) => Some(failing),
        };
        let condition = match (failing, written) {
            (None, _) => write_guard_condition_expr(None, options),
            (Some(failing), Some(written)) => {
                let failing = Expr::BinaryOp {
                    left: Box::new(Expr::Nested(Box::new(written))),
                    op: BinaryOperator::And,
                    right: Box::new(Expr::Nested(failing)),
                };
                write_guard_condition_expr(Some(self.stored(failing, false, options)), options)
            }
            (Some(_), None) => {
                let refusal = format!(
                    "{}cannot hold the new row of table \"{}\" to the row-level security \
                     policies of '{}', because the write does not pass every column of the \
                     table's primary key through, so the replica cannot read the row back",
                    crate::sqlstate::message_prefix(sqlstate::pg::FEATURE_NOT_SUPPORTED),
                    self.table.table_name(),
                    self.owner.name()
                );
                return Some(ast_builder::raise_statement("ABORT", Some(&refusal), None));
            }
        };
        Some(ast_builder::raise_statement("ABORT", Some(message), condition))
    }

    /// Whether some backing row matches `selection`, or, `negated`, none does.
    fn stored(&self, selection: Expr, negated: bool, options: &Pg2SqliteOptions) -> Expr {
        let ctx = RlsTriggerContext::new(self.table, options);
        Expr::Exists {
            subquery: Box::new(single_expr_query(
                integer_literal(1),
                from_relation(plain_table_factor(generated_object_name(&ctx.inner_table_name))),
                Some(selection),
            )),
            negated,
        }
    }
}

/// Whether `table`'s policies bind `owner` when it reads the table.
///
/// # Errors
///
/// Refuses policies PostgreSQL cannot settle for `owner`, and returns the
/// lookup errors settling them meets.
pub(crate) fn binds_owner<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    owner: &<DB as DatabaseLike>::Role,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let owner = ActingRole::Declared(owner);
    let rows = settled_rows(table, schema, RowStatement::Select, owner, options)?;
    Ok(!matches!(rows, Rows::Exempt))
}

/// Whether a locking read of `table` as `owner` reads fewer rows than a plain
/// read as `owner`, which is where the `USING` clauses of the `UPDATE` policies
/// binding `owner` hide a row.
///
/// # Errors
///
/// Fails as [`rls_read_predicate`] does.
pub(crate) fn owner_lock_narrows<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    owner: &<DB as DatabaseLike>::Role,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    let owner = ActingRole::Declared(owner);
    let rows = settled_rows(table, schema, RowStatement::SelectLocking, owner, options)?;
    if matches!(rows, Rows::Exempt) {
        return Ok(false);
    }
    let update = combine_policy_predicates(
        rows.gate(GatedCommand::Update, RowVersion::Existing),
        PolicyBindings { prefix: None, substitutions: &[], filled: &[] },
        options,
        table,
        schema,
        &mut |_| {},
    )?;
    Ok(!matches!(update, PolicyPredicate::AllowAll))
}

/// The condition a locking read holds a row to, `select` and `update` being
/// what the policies of each command do.
///
/// PostgreSQL evaluates the `UPDATE` policies first and the leakproof
/// conditions of both before them, for which the ones that cannot fail stand.
fn locked_rows(select: Box<Expr>, update: Box<Expr>, options: &Pg2SqliteOptions) -> Expr {
    let fails = |part: &Expr| {
        super::plpgsql::may_raise_beside(part, options, |expr| {
            tested_roles(expr, options).is_some()
        })
    };
    if !fails(&select) && !fails(&update) {
        return Expr::BinaryOp {
            left: Box::new(Expr::Nested(select)),
            op: BinaryOperator::And,
            right: Box::new(Expr::Nested(update)),
        };
    }
    let neutral = neutral_operand(&BinaryOperator::And);
    let (failing, first): (Vec<_>, Vec<_>) = [&update, &select]
        .into_iter()
        .flat_map(|condition| super::insert::conjuncts(condition))
        .filter(|part| **part != neutral)
        .partition(|part| fails(part));
    let parts =
        first.into_iter().chain(failing).map(|part| Expr::Nested(Box::new(part.clone()))).collect();
    let mut both = joined(parts, &BinaryOperator::And).expect("a condition has a part");
    keep_operand_order(&mut both, options);
    both
}

/// The rows of `table` a locking read of the acting role reads, as the body
/// of a derived table standing for the table, or `None` where the `UPDATE`
/// policies hide no row the view shows.
///
/// PostgreSQL filters the existing row of `SELECT ... FOR UPDATE` and `FOR
/// SHARE` by the `USING` clauses of the `UPDATE` policies as well as by the
/// `SELECT` policies, so the body reads the backing table through both and
/// projects the columns the view projects.
///
/// # Errors
///
/// Fails as [`rls_read_predicate`] does.
pub(crate) fn locking_read_rows<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<sqlparser::ast::Query>, Error> {
    let rows = row_security(table, schema, RowStatement::SelectLocking, options)?;
    let bindings = || PolicyBindings { prefix: None, substitutions: &[], filled: &[] };
    let gate = |command| rows.gate(command, RowVersion::Existing);
    let update = match combine_policy_predicates(
        gate(GatedCommand::Update),
        bindings(),
        options,
        table,
        schema,
        emit,
    )? {
        PolicyPredicate::AllowAll => return Ok(None),
        PolicyPredicate::DenyAll => None,
        PolicyPredicate::Expr(update) => Some(update),
    };
    let select = combine_policy_predicates(
        gate(GatedCommand::Select),
        bindings(),
        options,
        table,
        schema,
        emit,
    )?;
    let selection = match (select, update) {
        (PolicyPredicate::DenyAll, _) | (_, None) => PolicyPredicate::DenyAll,
        (PolicyPredicate::AllowAll, Some(update)) => PolicyPredicate::Expr(update),
        (PolicyPredicate::Expr(select), Some(update)) => {
            PolicyPredicate::Expr(Box::new(locked_rows(select, update, options)))
        }
    };
    let grants = RoleTable::acting(table, schema, options)?;
    let mut selection = acting_read_filter(selection, table, schema, options)?;
    if let Some(selection) = &mut selection {
        read_in_place(selection, table, schema, options)?;
    }
    Ok(Some(backing_rows(&RlsTriggerContext::new(table, options), &grants, selection)))
}

/// The view standing for `table` until every relation its policy view and
/// guards read exists. It reads every row and forwards every write to the
/// backing table, as PostgreSQL's table owner does before a policy binds it.
///
/// # Errors
///
/// Propagates a lookup failure and a default that cannot be translated.
pub(crate) fn generate_pass_through_view_statements<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let grants = RoleTable::of(table, None, schema)?;
    let mut statements = vec![backing_view(&RlsTriggerContext::new(table, options), &grants, None)];
    statements.extend(forwarding_view_triggers(table, schema, options, None, emit)?);
    Ok(statements)
}

/// `RAISE(ABORT, 'permission denied for table <t>')` where `violation` holds,
/// everywhere when it is `None`, unless the write is exempt.
fn permission_gate(
    table_name: &str,
    violation: Option<Expr>,
    options: &Pg2SqliteOptions,
) -> Statement {
    ast_builder::raise_statement(
        "ABORT",
        Some(&permission_denied(table_name)),
        write_guard_condition_expr(violation, options),
    )
}

/// Refuses an insert supplying a column a role may not insert into, which is
/// every insert when it may insert into none. A view hands the trigger an
/// omitted column as `NULL`, so only a value tells a supplied column apart.
fn insert_permission_gate(
    columns: &[TriggerColumn],
    table_name: &str,
    grants: &RoleTable,
    options: &Pg2SqliteOptions,
) -> Vec<Statement> {
    let refused = grants.insert_refused();
    let supplied = by_roles(columns.iter().filter(|column| column.is_forwarded()).map(|column| {
        (
            grants.insert_refused_on(&column.name).without(&refused),
            is_not_null(prefixed_column_expr("NEW", &column.name)),
        )
    }));
    (!refused.is_none())
        .then(|| permission_gate(table_name, for_roles(&refused, None, options), options))
        .into_iter()
        .chain(supplied.into_iter().map(|(roles, supplied)| {
            let supplied = joined(supplied, &BinaryOperator::Or)
                .map(|supplied| Expr::Nested(Box::new(supplied)));
            permission_gate(table_name, for_roles(&roles, supplied, options), options)
        }))
        .collect()
}

/// Refuses an insert drawing a default from a sequence a role may not
/// advance. A view hands the trigger an omitted column as `NULL`, so a key
/// left `NULL` draws.
fn sequence_draw_gates<'a>(
    grants: &'a RoleTable,
    options: &'a Pg2SqliteOptions,
) -> impl Iterator<Item = Statement> + 'a {
    grants.undrawn_defaults().map(move |(column, sequence, refused)| {
        let drawn = Some(is_null(prefixed_column_expr("NEW", column)));
        ast_builder::raise_statement(
            "ABORT",
            Some(&sequence_permission_denied(sequence)),
            write_guard_condition_expr(for_roles(refused, drawn, options), options),
        )
    })
}

/// The value a trigger computed before its row is stored
/// ([`insert_stamp`](super::insert_stamp)) assigns `column`, one of `columns`,
/// those of `table`. `None` where none assigns it.
///
/// # Errors
///
/// Propagates a default that cannot be translated.
fn stamped_value<DB: sql_traits::traits::DatabaseLike>(
    column: &TriggerColumn,
    (table, columns): (&DB::Table, &[TriggerColumn]),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, Error> {
    let mut held = |read: &str| {
        match columns.iter().find(|held| held.name.eq_ignore_ascii_case(read)) {
            Some(held) if held.is_forwarded() => held.forwarded_value(schema, options, &mut *emit),
            Some(held) => held.omitted_value(schema, options, &mut *emit),
            None => Ok(Expr::Value(Value::Null.with_empty_span())),
        }
    };
    for stamp in options.insert_stamps_on(table) {
        if let Some(value) = stamp.stored_value(&column.name, &mut held, options)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// The insert an `INSTEAD OF INSERT` trigger hands `backing`, leaving the
/// generated columns to it.
///
/// # Errors
///
/// Propagates a default that cannot be translated.
fn forwarding_insert<DB: sql_traits::traits::DatabaseLike>(
    (table, backing): (&DB::Table, &str),
    columns: &[TriggerColumn],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Statement, Error> {
    let written: Vec<&TriggerColumn> =
        columns.iter().filter(|column| column.is_forwarded()).collect();
    let values = written
        .iter()
        .map(|column| {
            match stamped_value(column, (table, columns), schema, options, &mut *emit)? {
                Some(value) => Ok(value),
                None => column.forwarded_value(schema, options, &mut *emit),
            }
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(ast_builder::insert(
        generated_object_name(backing),
        written.iter().map(|column| generated_object_name(&column.name)).collect(),
        ast_builder::values(vec![values]),
    ))
}

/// What a table's name takes on to name the view taking its inserts written
/// `ON CONFLICT DO NOTHING` without a conflict target, under strict
/// validation.
const CONFLICT_SKIPPING_SUFFIX: &str = "_pg2sqlite_conflict_skips";

/// The view taking `table`'s inserts written `ON CONFLICT DO NOTHING` without
/// a conflict target, where [`marks_forwarding`] holds.
pub(crate) fn conflict_skipping_view(table: &str) -> String {
    format!("{table}{CONFLICT_SKIPPING_SUFFIX}")
}

/// Whether the view over `table` marks the rows it forwards to the backing
/// table, so that the backing table's guard holds only the inserts strict
/// validation sends past the view to the `SELECT` policies.
///
/// # Errors
///
/// Propagates a failed lookup of the table's row-level security.
pub(crate) fn marks_forwarding<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<bool, Error> {
    Ok(options.is_strict_rls_validation() && table.has_row_level_security(schema)?)
}

/// The view's `INSTEAD OF INSERT` trigger and, where [`marks_forwarding`]
/// holds, the [`conflict_skipping_view`] with its own, forwarding the row
/// `ON CONFLICT DO NOTHING`. PostgreSQL holds neither insert to the `SELECT`
/// policies, so both triggers mark the row they forward.
fn generate_insert_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    grants: &RoleTable,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let ctx = RlsTriggerContext::new(table, options);
    let table_name = ctx.table_name;
    let (columns, guard) = if view_checks_new_row(table, options) {
        let rows = row_security(table, schema, RowStatement::Insert { returning: false }, options)?;
        let WriteGuard { columns, check, .. } = build_write_guard(
            &rows,
            (GuardKind::Insert, Judged::Written),
            table,
            schema,
            options,
            false,
            emit,
        )?;
        let violation = if rows.has_no_policy(GatedCommand::Insert, RowVersion::Inserted) {
            Some((no_policy(WriteCommand::Insert, table_name), None))
        } else {
            match check {
                PolicyPredicate::DenyAll => Some((RLS_VIOLATION.to_owned(), None)),
                PolicyPredicate::AllowAll => None,
                PolicyPredicate::Expr(predicate) => {
                    Some((RLS_VIOLATION.to_owned(), Some(policy_violation(*predicate))))
                }
            }
        };
        let guard = violation.map(|(message, violation)| {
            ast_builder::raise_statement(
                "ABORT",
                Some(&message),
                write_guard_condition_expr(violation, options),
            )
        });
        (columns, guard)
    } else {
        (trigger_columns(table, schema, options)?, None)
    };

    // PostgreSQL checks privileges before policies, and draws the defaults
    // before it checks the row against them.
    let mut body = insert_permission_gate(&columns, table_name, grants, options)
        .into_iter()
        .chain(sequence_draw_gates(grants, options))
        .chain(guard)
        .collect::<Vec<_>>();
    body.extend(refuse_computed_write_statements(&columns, table_name, GuardKind::Insert));
    let forwarded =
        forwarding_insert((table, &ctx.inner_table_name), &columns, schema, options, emit)?;
    let trigger_name = format!("{table_name}_insert_trigger");
    if !marks_forwarding(table, schema, options)? {
        body.push(forwarded);
        return Ok(vec![view_trigger(&trigger_name, table_name, TriggerEvent::Insert, body)]);
    }

    let forwards = super::reentry::forward_marker_table(&stored_table_name(table));
    // A guard judging the filled row leaves the mark to the view.
    let clear = if filled_on(table, MaintainedEvent::Insert, schema, options)?.is_empty() {
        super::reentry::clear_forward(&forwards)
    } else {
        super::reentry::clear_latest_forward(&forwards)
    };
    let marked = |insert: Statement| -> Vec<Statement> {
        body.iter()
            .cloned()
            .chain([super::reentry::mark_forward(&forwards), insert, clear.clone()])
            .collect()
    };
    let mut skipping = forwarded.clone();
    if let Statement::Insert(insert) = &mut skipping {
        insert.on = Some(OnInsert::OnConflict(OnConflict {
            conflict_target: None,
            action: OnConflictAction::DoNothing,
        }));
    }
    let skipping_view = conflict_skipping_view(table_name);
    Ok(vec![
        view_trigger(&trigger_name, table_name, TriggerEvent::Insert, marked(forwarded)),
        ast_builder::create_view(
            generated_object_name(&skipping_view),
            Vec::new(),
            backing_rows(&ctx, grants, Some(Expr::Value(Value::Boolean(false).into()))),
        ),
        view_trigger(
            &format!("{skipping_view}_insert_trigger"),
            &skipping_view,
            TriggerEvent::Insert,
            marked(skipping),
        ),
    ])
}

/// Whether the view holds a written row to `WITH CHECK` before the table's
/// `BEFORE` triggers, which only an overlay, whose `TEMP` triggers fire oldest
/// first, needs.
fn view_checks_new_row<T: TableLike>(table: &T, options: &Pg2SqliteOptions) -> bool {
    super::overlay::is_overlaid(table, options)
}

/// A call of the caller-registered boolean function `name`, quoted as given.
fn registered_call(name: &str) -> Expr {
    let mut expression = simple_function_expr(name, Vec::new(), None);
    let Expr::Function(function) = &mut expression else {
        unreachable!("a function constructor must return a function")
    };
    function.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::with_quote('"', name))]);
    expression
}

fn rls_exemption_expr(options: &Pg2SqliteOptions) -> Option<Expr> {
    options.get_rls_exemption_function().map(registered_call)
}

/// `violation`, everywhere when it is `None`, unless the RLS exemption
/// function answers true.
pub(crate) fn write_guard_condition_expr(
    violation: Option<Expr>,
    options: &Pg2SqliteOptions,
) -> Option<Expr> {
    unless_answering(rls_exemption_expr(options), violation)
}

/// `violation`, everywhere when it is `None`, unless the delivery function
/// answers true.
pub(crate) fn delivery_condition_expr(
    violation: Option<Expr>,
    options: &Pg2SqliteOptions,
) -> Option<Expr> {
    unless_answering(options.get_delivery_function().map(registered_call), violation)
}

/// `violation`, everywhere when it is `None`, unless `call` answers true.
fn unless_answering(call: Option<Expr>, violation: Option<Expr>) -> Option<Expr> {
    let enforcement = call.map(|call| Expr::IsNotTrue(Box::new(Expr::Nested(Box::new(call)))));
    match (enforcement, violation) {
        (None, None) => None,
        (Some(enforcement), None) => Some(enforcement),
        (None, Some(violation)) => Some(violation),
        (Some(enforcement), Some(violation)) => {
            Some(Expr::BinaryOp {
                left: Box::new(enforcement),
                op: BinaryOperator::And,
                right: Box::new(Expr::Nested(Box::new(violation))),
            })
        }
    }
}

/// The condition an exempt statement passes on the exemption call.
fn exemption_guard(call: Expr) -> Expr {
    Expr::IsTrue(Box::new(Expr::Nested(Box::new(call))))
}

fn policy_or_exemption_expr(predicate: Expr, options: &Pg2SqliteOptions) -> Expr {
    match rls_exemption_expr(options) {
        Some(call) => {
            Expr::BinaryOp {
                left: Box::new(exemption_guard(call)),
                op: BinaryOperator::Or,
                right: Box::new(Expr::Nested(Box::new(predicate))),
            }
        }
        None => predicate,
    }
}

/// The `WHERE` clause of a read through the rows `predicate` admits, which an
/// exempt statement reads in full as PostgreSQL's table owner does.
fn read_filter(predicate: PolicyPredicate, options: &Pg2SqliteOptions) -> Option<Expr> {
    match predicate {
        PolicyPredicate::AllowAll => None,
        PolicyPredicate::DenyAll => {
            Some(rls_exemption_expr(options).map_or_else(
                || {
                    Expr::Value(ValueWithSpan {
                        value: Value::Boolean(false),
                        span: sqlparser::tokenizer::Span::empty(),
                    })
                },
                exemption_guard,
            ))
        }
        PolicyPredicate::Expr(predicate) => Some(policy_or_exemption_expr(*predicate, options)),
    }
}

fn policy_violation(predicate: Expr) -> Expr {
    Expr::IsNotTrue(Box::new(Expr::Nested(Box::new(predicate))))
}

/// What a row fails when it has to pass every one of a set of predicates.
enum Violation {
    /// A predicate admits no row.
    Every,
    /// The rows failing any predicate, `None` when each admits every row.
    Rows(Option<Box<Expr>>),
}

impl Violation {
    /// The rows violating `self` or `other`.
    fn or(self, other: Self, options: &Pg2SqliteOptions) -> Self {
        match (self, other) {
            (Self::Every, _) | (_, Self::Every) => Self::Every,
            (Self::Rows(None), rows) | (rows, Self::Rows(None)) => rows,
            (Self::Rows(Some(left)), Self::Rows(Some(right))) => {
                let mut either = Expr::BinaryOp { left, op: BinaryOperator::Or, right };
                keep_operand_order(&mut either, options);
                Self::Rows(Some(Box::new(either)))
            }
        }
    }

    /// The rows violating `self` that `guard` holds for, every one of them
    /// when `guard` is `None`.
    fn restricted_to(self, guard: Option<Expr>) -> Self {
        let Some(guard) = guard else { return self };
        match self {
            Self::Every => Self::Rows(Some(Box::new(guard))),
            Self::Rows(None) => Self::Rows(None),
            Self::Rows(Some(rows)) => {
                Self::Rows(Some(Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Nested(rows)),
                    op: BinaryOperator::And,
                    right: Box::new(guard),
                })))
            }
        }
    }
}

/// A predicate appearing twice, as a `FOR ALL USING (p)` policy's check and
/// read-back do, is tested once.
fn violation(
    predicates: impl IntoIterator<Item = PolicyPredicate>,
    options: &Pg2SqliteOptions,
) -> Violation {
    let mut failing = Vec::new();
    for predicate in predicates {
        match predicate {
            PolicyPredicate::DenyAll => return Violation::Every,
            PolicyPredicate::AllowAll => {}
            PolicyPredicate::Expr(predicate) => {
                let violation = policy_violation(*predicate);
                if !failing.contains(&violation) {
                    failing.push(violation);
                }
            }
        }
    }
    Violation::Rows(joined(failing, &BinaryOperator::Or).map(|mut failing| {
        keep_operand_order(&mut failing, options);
        Box::new(failing)
    }))
}

/// The `INSTEAD OF UPDATE` statement refusing an updated row that fails
/// `WITH CHECK` or, read back, the `SELECT` policies, raised only for a row
/// `using` lets the caller update.
fn new_row_guard(
    check: PolicyPredicate,
    read_back: Option<PolicyPredicate>,
    using: Option<Expr>,
    options: &Pg2SqliteOptions,
) -> Option<Statement> {
    let violation = match violation([Some(check), read_back].into_iter().flatten(), options) {
        Violation::Every => None,
        Violation::Rows(None) => return None,
        Violation::Rows(Some(violation)) => {
            Some(match using {
                Some(using) => {
                    // A disjunction stays one operand of the conjunct.
                    let violation =
                        if matches!(*violation, Expr::BinaryOp { op: BinaryOperator::Or, .. }) {
                            Expr::Nested(violation)
                        } else {
                            *violation
                        };
                    Expr::BinaryOp {
                        left: Box::new(Expr::Nested(Box::new(using))),
                        op: BinaryOperator::And,
                        right: Box::new(violation),
                    }
                }
                None => *violation,
            })
        }
    };
    Some(ast_builder::raise_statement(
        "ABORT",
        Some(RLS_VIOLATION),
        write_guard_condition_expr(violation, options),
    ))
}

/// Whether `trigger` is a guard judging the stored row, as
/// [`build_backing_guard`] chooses.
pub(crate) fn judges_stored_row(trigger: &CreateTrigger) -> bool {
    let named = |guard: &str| {
        emitted_namespace::key(&trigger.name)
            .strip_prefix(&emitted_namespace::key(&trigger.table_name))
            .is_some_and(|rest| rest.strip_prefix('_') == Some(guard))
    };
    trigger.period == Some(TriggerPeriod::After)
        && (named(INSERT_CHECK) || named(UPDATE_STORED_CHECK))
}

/// A trigger on a backing table firing at `period` and raising `message` where
/// `condition` holds, unless a definer body whose owner is among
/// `definer_owners` is running.
fn backing_abort_trigger(
    name: &str,
    table_name: &str,
    period: TriggerPeriod,
    event: sqlparser::ast::TriggerEvent,
    condition: Option<Expr>,
    definer_owners: &[alloc::borrow::Cow<'_, str>],
    message: &str,
) -> Statement {
    let condition = super::definer::unless_running(condition, definer_owners);
    ast_builder::trigger(
        generated_object_name(name),
        generated_object_name(table_name),
        period,
        event,
        true,
        condition,
        vec![ast_builder::raise_statement("ABORT", Some(message), None)],
    )
}

/// The backing-table `INSERT` guard, holding the row to `WITH CHECK` and,
/// where [`marks_forwarding`] holds, a row the view did not forward to the
/// `SELECT` policies too, as PostgreSQL does for the inserts strict validation
/// sends past the view. It fires before the write and clears the view's mark,
/// or, where [`build_backing_guard`] judges the stored row, after the write
/// and the triggers filling it. It is created with the table, so SQLite, which
/// fires the newest trigger first, fires it after those triggers, which
/// [`fire_fills_first`](super::replica_filled::fire_fills_first) creates again
/// where the guard waits for a relation it reads.
fn generate_insert_check_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Statement>, Error> {
    let marks = marks_forwarding(table, schema, options)?;
    let (ctx, rows) =
        write_trigger_prologue(table, schema, RowStatement::Insert { returning: marks }, options)?;
    let marker = super::reentry::forward_marker_table(&stored_table_name(table));
    let no_policies = rows.has_no_policy(GatedCommand::Insert, RowVersion::Inserted);
    let (failing, items, judged, message) = if no_policies {
        let message = no_policy(WriteCommand::Insert, ctx.table_name);
        (Violation::Every, Vec::new(), Judged::Written, message)
    } else {
        let (WriteGuard { check, read_back, items, .. }, judged) =
            build_backing_guard(&rows, GuardKind::Insert, table, schema, options, emit)?;
        let unforwarded = violation(read_back, options)
            .restricted_to(marks.then(|| super::reentry::not_forwarding(&marker)));
        (
            violation([check], options).or(unforwarded, options),
            items,
            judged,
            RLS_VIOLATION.to_string(),
        )
    };
    let condition = match failing {
        Violation::Every => Some(write_guard_condition_expr(None, options)),
        Violation::Rows(None) => None,
        Violation::Rows(Some(rows)) => {
            let rows = match judged {
                Judged::Written => *rows,
                Judged::Stored => {
                    breaks_stored(
                        &generated_object_name(&ctx.inner_table_name),
                        *rows,
                        items,
                        super::reentry::row_identity(&stored_table_name(table), schema)?,
                    )
                }
            };
            Some(write_guard_condition_expr(Some(rows), options))
        }
    };
    let name = format!("{}_{INSERT_CHECK}", ctx.inner_table_name);
    let exempt = super::definer::exempt_owners(table, schema, options)?;
    if !marks || judged == Judged::Stored {
        let period = match judged {
            Judged::Written => TriggerPeriod::Before,
            Judged::Stored => TriggerPeriod::After,
        };
        return Ok(condition.map(|condition| {
            backing_abort_trigger(
                &name,
                &ctx.inner_table_name,
                period,
                TriggerEvent::Insert,
                condition,
                &exempt,
                &message,
            )
        }));
    }
    let body = condition
        .map(|condition| ast_builder::raise_statement("ABORT", Some(&message), condition))
        .into_iter()
        .chain([super::reentry::clear_forward(&marker)])
        .collect();
    Ok(Some(ast_builder::trigger(
        generated_object_name(&name),
        generated_object_name(&ctx.inner_table_name),
        TriggerPeriod::Before,
        TriggerEvent::Insert,
        true,
        super::definer::outside_owners(&exempt),
        body,
    )))
}

/// Whether `table` carries a `BEFORE` maintenance trigger firing on `event`,
/// whose body writes the assigned values over the row with an `UPDATE` once
/// `event` is done.
///
/// The prewalk stores the table, function and event of each `BEFORE` row
/// trigger so this function can reach the maintenance assignments through
/// the batch's schema, which has functions and tables but not triggers. A
/// synthetic `CreateTrigger` supplies the written trigger facts.
pub(super) fn maintains<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    event: MaintainedEvent,
) -> bool {
    let table_name = super::trigger_slots::TableKey::from(table);
    options
        .before_row_trigger_fns()
        .iter()
        .filter(|(trig_table, _, fired)| *trig_table == table_name && *fired == event)
        .any(|(_, fn_name, _)| {
            let synthetic = CreateTrigger {
                or_alter: false,
                temporary: false,
                or_replace: false,
                is_constraint: false,
                name: ObjectName(Vec::new()),
                period: Some(TriggerPeriod::Before),
                period_before_table: true,
                events: Vec::new(),
                table_name: crate::impls::object_name::stored_table_name(table),
                referenced_table_name: None,
                referencing: Vec::new(),
                trigger_object: Some(TriggerObjectKind::ForEach(TriggerObject::Row)),
                condition: None,
                exec_body: Some(TriggerExecBody {
                    exec_type: TriggerExecBodyType::Function,
                    func_desc: FunctionDesc { name: fn_name.clone(), args: None },
                }),
                statements_as: false,
                statements: None,
                characteristics: None,
            };
            let Ok(function) =
                crate::impls::derived_writes::written_trigger_function(&synthetic, schema)
            else {
                return false;
            };
            crate::impls::written_trigger::written_facts(&synthetic, function, schema)
                .is_maintenance_trigger(schema)
                .unwrap_or(false)
        })
}

/// The backing-table `UPDATE` guards, the first a `BEFORE UPDATE` one, which
/// also sees the `UPDATE` a maintenance body writes once the event its
/// `BEFORE` trigger fires on is done.
///
/// PostgreSQL holds the row a `BEFORE INSERT` trigger returns to the `INSERT`
/// policies alone, so the guard skips the write of the `INSERT` body. It
/// holds the row a `BEFORE UPDATE` trigger returns to the checks of the new
/// row, while the existing row is the one the caller's `UPDATE` already
/// answered `USING` for, so the guard holds the write of the `UPDATE` body
/// to every predicate but `USING`.
///
/// Where [`build_backing_guard`] judges the stored row, the first guard reads
/// the existing row alone, and an `AFTER UPDATE` one holds the row to the
/// checks of the new row once every body has written it.
fn generate_update_check_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    // Triggers cannot tell a blind write from one reading a column.
    let (ctx, rows) =
        write_trigger_prologue(table, schema, RowStatement::Update { reads: true }, options)?;
    let (using, visible, check, read_back, items, judged) = if rows
        .has_no_policy(GatedCommand::Update, RowVersion::Existing)
        && rows.has_no_policy(GatedCommand::Update, RowVersion::Updated)
    {
        (
            PolicyPredicate::DenyAll,
            None,
            PolicyPredicate::DenyAll,
            None,
            Vec::new(),
            Judged::Written,
        )
    } else {
        let (WriteGuard { using, visible, check, read_back, items, .. }, judged) =
            build_backing_guard(&rows, GuardKind::Update, table, schema, options, emit)?;
        (using.unwrap_or(PolicyPredicate::AllowAll), visible, check, read_back, items, judged)
    };
    let marker = super::reentry::marker_table(&stored_table_name(table));
    let identity = super::reentry::row_identity(&stored_table_name(table), schema)?;
    let unmarked_after = |event| {
        maintains(table, schema, options, event)
            .then(|| super::reentry::unmarked_after(&marker, "OLD", event, identity))
    };
    let checks = [Some(check), read_back].into_iter().flatten();
    let (written, stored) = match judged {
        Judged::Written => (Some(checks), None),
        Judged::Stored => (None, Some(violation(checks, options))),
    };
    let written = written.into_iter().flatten();
    // The existing row answers to the policies of the caller's statement.
    let existing = [Some(using), visible].into_iter().flatten();
    let violation = match unmarked_after(MaintainedEvent::Update) {
        None => violation(existing.chain(written), options),
        Some(unmarked) => {
            violation(existing, options)
                .restricted_to(Some(unmarked))
                .or(violation(written, options), options)
        }
    };
    let before = match violation.restricted_to(unmarked_after(MaintainedEvent::Insert)) {
        Violation::Every => Some(None),
        Violation::Rows(None) => None,
        Violation::Rows(Some(violation)) => Some(Some(*violation)),
    };
    let after = match stored {
        Some(Violation::Rows(Some(failing))) => {
            let backing = generated_object_name(&ctx.inner_table_name);
            Some(Some(and(
                super::reentry::unmarked(&marker, "NEW", identity),
                breaks_stored(&backing, *failing, items, identity),
            )))
        }
        _ => None,
    };
    let owners = super::definer::and_system_frames(
        super::definer::exempt_owners(table, schema, options)?,
        table,
        schema,
        options,
    )?;
    Ok([
        ("update_check", TriggerPeriod::Before, before),
        (UPDATE_STORED_CHECK, TriggerPeriod::After, after),
    ]
    .into_iter()
    .filter_map(|(name, period, violation)| {
        Some(backing_abort_trigger(
            &format!("{}_{name}", ctx.inner_table_name),
            &ctx.inner_table_name,
            period,
            TriggerEvent::Update(Vec::new()),
            write_guard_condition_expr(violation?, options),
            &owners,
            RLS_VIOLATION,
        ))
    })
    .collect())
}

fn generate_delete_check_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Statement>, Error> {
    if options.get_rls_exemption_function().is_none() {
        return Ok(None);
    }
    let (ctx, rows) =
        write_trigger_prologue(table, schema, RowStatement::Delete { reads: true }, options)?;
    let using = combine_policy_predicates(
        rows.gate(GatedCommand::Delete, RowVersion::Existing),
        PolicyBindings { prefix: Some("OLD"), substitutions: &[], filled: &[] },
        options,
        table,
        schema,
        emit,
    )?;
    let violation = match known_role_alone(using, table, schema, options)? {
        PolicyPredicate::DenyAll => None,
        PolicyPredicate::AllowAll => return Ok(None),
        PolicyPredicate::Expr(predicate) => Some(policy_violation(*predicate)),
    };
    Ok(Some(backing_abort_trigger(
        &format!("{}_delete_check", ctx.inner_table_name),
        &ctx.inner_table_name,
        TriggerPeriod::Before,
        sqlparser::ast::TriggerEvent::Delete,
        write_guard_condition_expr(violation, options),
        &super::definer::and_system_frames(
            super::definer::exempt_owners(table, schema, options)?,
            table,
            schema,
            options,
        )?,
        RLS_VIOLATION,
    )))
}

fn generated_row_filter(identity: Expr, authorization: Option<Expr>) -> Expr {
    authorization.map_or(identity.clone(), |authorization| {
        Expr::BinaryOp {
            left: Box::new(Expr::Nested(Box::new(identity))),
            op: BinaryOperator::And,
            right: Box::new(Expr::Nested(Box::new(authorization))),
        }
    })
}

/// The statements ignoring a write no role may make, failing it on a
/// connection for which the runtime role function answers no acting role.
fn ignored_write_body(exemption: Option<&Expr>, options: &Pg2SqliteOptions) -> Vec<Statement> {
    let enforced =
        exemption.map(|call| Expr::IsNotTrue(Box::new(Expr::Nested(Box::new(call.clone())))));
    let mut body: Vec<Statement> = no_role(options)
        .map(|none| ast_builder::select_expression_statement(none, enforced.clone()))
        .into_iter()
        .collect();
    if exemption.is_none() && !body.is_empty() {
        return body;
    }
    body.push(match enforced {
        Some(enforced) => ast_builder::raise_statement("IGNORE", None, Some(enforced)),
        None => {
            ast_builder::select_expression_statement(
                Expr::Value(ValueWithSpan {
                    value: Value::Null,
                    span: sqlparser::tokenizer::Span::empty(),
                }),
                None,
            )
        }
    });
    body
}

/// Refuses `command` for the roles in `denied`, whom no policy admits to a
/// row, where strict write denial refuses such a write.
fn strict_denial(
    denied: Option<&RoleSet>,
    command: WriteCommand,
    table_name: &str,
    options: &Pg2SqliteOptions,
) -> Option<Statement> {
    let denied = denied.filter(|_| options.is_strict_rls_write_deny())?;
    Some(ast_builder::raise_statement(
        "ABORT",
        Some(&no_policy(command, table_name)),
        write_guard_condition_expr(for_roles(denied, None, options), options),
    ))
}

fn view_trigger(
    name: &str,
    table_name: &str,
    event: TriggerEvent,
    body: Vec<Statement>,
) -> Statement {
    ast_builder::trigger(
        generated_object_name(name),
        generated_object_name(table_name),
        TriggerPeriod::InsteadOf,
        event,
        true,
        None,
        body,
    )
}

/// `name` for the first of the triggers refusing one write to different roles,
/// at `index`, and `name` numbered for each later one.
pub(super) fn numbered(name: String, index: usize) -> String {
    if index == 0 { name } else { format!("{name}_{}", index + 1) }
}

/// The forwarding `INSTEAD OF UPDATE` trigger, then the ones refusing an
/// assignment to a column a role may not update, which SQLite fires first
/// since it fires the newest trigger first, as PostgreSQL checks privileges
/// before policies.
fn generate_update_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    grants: &RoleTable,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let ctx = RlsTriggerContext::new(table, options);
    let table_name = ctx.table_name;
    let mut triggers = vec![view_trigger(
        &format!("{table_name}_update_trigger"),
        table_name,
        TriggerEvent::Update(Vec::new()),
        update_body(table, schema, options, emit)?,
    )];
    for (index, (roles, unwritable)) in grants.not_updatable().into_iter().enumerate() {
        triggers.push(view_trigger(
            &numbered(format!("{table_name}_update_grant_trigger"), index),
            table_name,
            TriggerEvent::Update(unwritable.into_iter().map(quoted_ident).collect()),
            vec![permission_gate(table_name, for_roles(&roles, None, options), options)],
        ));
    }
    Ok(triggers)
}

fn update_body<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    // Triggers cannot tell a blind write from one reading a column.
    let (ctx, rows) =
        write_trigger_prologue(table, schema, RowStatement::Update { reads: true }, options)?;
    let table_name = ctx.table_name;
    let columns = collect_column_names(table, schema)?;
    let primary_key = collect_pk_column_names(table, schema)?;
    let WriteGuard { columns: assigned, using, denied, check, read_back, .. } = build_write_guard(
        &rows,
        (GuardKind::Update, Judged::Written),
        table,
        schema,
        options,
        false,
        emit,
    )?;
    let assignments = assigned
        .iter()
        .filter(|column| column.is_forwarded())
        .map(|column| {
            Assignment {
                target: AssignmentTarget::ColumnName(generated_object_name(&column.name)),
                value: prefixed_column_expr("NEW", &column.name),
            }
        })
        .collect();
    let using = using.expect("update guard always has a USING predicate");
    let using_denies = rows.has_no_policy(GatedCommand::Update, RowVersion::Existing)
        || matches!(using, PolicyPredicate::DenyAll);
    let using_predicate = match using {
        PolicyPredicate::Expr(predicate) => Some(*predicate),
        PolicyPredicate::AllowAll | PolicyPredicate::DenyAll => None,
    };
    let authorization = if using_denies {
        rls_exemption_expr(options).map(exemption_guard)
    } else {
        using_predicate.clone().map(|predicate| policy_or_exemption_expr(predicate, options))
    };
    let forward = ast_builder::update(
        generated_object_name(&ctx.inner_table_name),
        assignments,
        Some(generated_row_filter(
            build_row_identity_clause(&columns, &primary_key),
            authorization,
        )),
    );
    let mut forwarded = refuse_computed_write_statements(&assigned, table_name, GuardKind::Update);
    forwarded.push(forward);

    Ok(if using_denies {
        if options.is_strict_rls_write_deny() {
            let mut body = vec![ast_builder::raise_statement(
                "ABORT",
                Some(&no_policy(WriteCommand::Update, table_name)),
                write_guard_condition_expr(None, options),
            )];
            body.extend(forwarded);
            body
        } else {
            let exemption = rls_exemption_expr(options);
            let mut body = ignored_write_body(exemption.as_ref(), options);
            if exemption.is_some() {
                body.extend(forwarded);
            }
            body
        }
    } else {
        let mut body: Vec<Statement> =
            strict_denial(denied.as_ref(), WriteCommand::Update, table_name, options)
                .into_iter()
                .collect();
        if view_checks_new_row(table, options) {
            body.extend(new_row_guard(check, read_back, using_predicate, options));
        }
        body.extend(forwarded);
        body
    })
}

fn generate_delete_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    grants: &RoleTable,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Statement, Error> {
    let ctx = RlsTriggerContext::new(table, options);
    let table_name = ctx.table_name;
    // PostgreSQL checks privileges before policies.
    let refused = grants.delete_refused();
    let mut body: Vec<Statement> = (!refused.is_none())
        .then(|| permission_gate(table_name, for_roles(&refused, None, options), options))
        .into_iter()
        .collect();
    body.extend(delete_body(table, schema, options, emit)?);
    Ok(view_trigger(
        &format!("{table_name}_delete_trigger"),
        table_name,
        TriggerEvent::Delete,
        body,
    ))
}

fn delete_body<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let (ctx, rows) =
        write_trigger_prologue(table, schema, RowStatement::Delete { reads: true }, options)?;
    let table_name = ctx.table_name;
    let columns = collect_column_names(table, schema)?;
    let primary_key = collect_pk_column_names(table, schema)?;
    let (using, denied) = combine_with_denied(
        rows.gate(GatedCommand::Delete, RowVersion::Existing),
        PolicyBindings { prefix: Some("OLD"), substitutions: &[], filled: &[] },
        options,
        table,
        schema,
        emit,
    )?;
    let using = known_role_alone(using, table, schema, options)?;
    let using_denies = rows.has_no_policy(GatedCommand::Delete, RowVersion::Existing)
        || matches!(using, PolicyPredicate::DenyAll);
    let authorization = if using_denies {
        rls_exemption_expr(options).map(exemption_guard)
    } else {
        match &using {
            PolicyPredicate::Expr(predicate) => {
                Some(policy_or_exemption_expr(predicate.as_ref().clone(), options))
            }
            PolicyPredicate::AllowAll | PolicyPredicate::DenyAll => None,
        }
    };
    let forward = ast_builder::delete(
        generated_object_name(&ctx.inner_table_name),
        Some(generated_row_filter(
            build_row_identity_clause(&columns, &primary_key),
            authorization,
        )),
    );
    Ok(if using_denies {
        if options.is_strict_rls_write_deny() {
            vec![
                ast_builder::raise_statement(
                    "ABORT",
                    Some(&no_policy(WriteCommand::Delete, table_name)),
                    write_guard_condition_expr(None, options),
                ),
                forward,
            ]
        } else {
            let exemption = rls_exemption_expr(options);
            let mut body = ignored_write_body(exemption.as_ref(), options);
            if exemption.is_some() {
                body.push(forward);
            }
            body
        }
    } else {
        strict_denial(denied.as_ref(), WriteCommand::Delete, table_name, options)
            .into_iter()
            .chain([forward])
            .collect()
    })
}

/// The `INSTEAD OF` triggers of a view the acting role only reads, refusing a
/// write unless it is exempt and forwarding an exempt one to the backing table.
///
/// # Errors
///
/// Propagates a lookup failure and a default that cannot be translated.
fn generate_readonly_view_trigger_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    if options.get_rls_exemption_function().is_none() {
        return Ok(Vec::new());
    }
    let refusal = ast_builder::raise_statement(
        "ABORT",
        Some(&read_only(table.table_name())),
        write_guard_condition_expr(None, options),
    );
    forwarding_view_triggers(table, schema, options, Some(&refusal), emit)
}

/// The `INSTEAD OF` triggers forwarding a write on the view to the backing
/// table, each running `refusal` first when one is given.
///
/// # Errors
///
/// Propagates a lookup failure and a default that cannot be translated.
fn forwarding_view_triggers<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    refusal: Option<&Statement>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let ctx = RlsTriggerContext::new(table, options);
    let table_name = ctx.table_name;
    let backing = || generated_object_name(&ctx.inner_table_name);
    let columns = trigger_columns(table, schema, options)?;
    let mut insert: Vec<Statement> = refusal.into_iter().cloned().collect();
    insert.extend(refuse_computed_write_statements(&columns, table_name, GuardKind::Insert));
    insert.push(forwarding_insert(
        (table, &ctx.inner_table_name),
        &columns,
        schema,
        options,
        emit,
    )?);

    let mut update: Vec<Statement> = refusal.into_iter().cloned().collect();
    let mut delete: Vec<Statement> = refusal.into_iter().cloned().collect();
    let identity = build_row_identity_clause(
        &collect_column_names(table, schema)?,
        &collect_pk_column_names(table, schema)?,
    );
    update.extend(refuse_computed_write_statements(&columns, table_name, GuardKind::Update));
    update.push(ast_builder::update(
        backing(),
        columns
            .iter()
            .filter(|column| column.is_forwarded())
            .map(|column| {
                Assignment {
                    target: AssignmentTarget::ColumnName(generated_object_name(&column.name)),
                    value: prefixed_column_expr("NEW", &column.name),
                }
            })
            .collect(),
        Some(identity.clone()),
    ));
    delete.push(ast_builder::delete(backing(), Some(identity)));

    Ok(vec![
        view_trigger(
            &format!("{table_name}_insert_trigger"),
            table_name,
            TriggerEvent::Insert,
            insert,
        ),
        view_trigger(
            &format!("{table_name}_update_trigger"),
            table_name,
            TriggerEvent::Update(Vec::new()),
            update,
        ),
        view_trigger(
            &format!("{table_name}_delete_trigger"),
            table_name,
            TriggerEvent::Delete,
            delete,
        ),
    ])
}

/// The guards refusing each write reaching the backing table to the roles
/// `grants` gives no privilege for it, unless the write is exempt, a definer
/// body runs it, whose writes are held to its owner's privileges, a foreign
/// key action or a `TRUNCATE` runs it, or it is the `UPDATE` standing for what
/// a `BEFORE` trigger assigns to `NEW`.
///
/// # Errors
///
/// Fails as [`super::definer::and_system_frames`] does.
fn generate_privilege_guard_sql<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    grants: &RoleTable,
) -> Result<Vec<Statement>, Error> {
    let refused = [
        ("insert", TriggerEvent::Insert, grants.insert_refused()),
        ("update", TriggerEvent::Update(Vec::new()), grants.update_refused()),
        ("delete", TriggerEvent::Delete, grants.delete_refused()),
    ];
    if options.get_rls_exemption_function().is_none()
        || refused.iter().all(|(_, _, roles)| roles.is_none())
    {
        return Ok(Vec::new());
    }
    let ctx = RlsTriggerContext::new(table, options);
    let readers = grants.read_only_roles();
    let owners = super::definer::and_system_frames(
        super::definer::definer_owners(schema, options)?,
        table,
        schema,
        options,
    )?;
    let assigned = outside_maintenance(table, schema, options)?;
    let mut guards = Vec::new();
    for (verb, event, refused) in refused {
        let partial = refused.without(&readers);
        for (roles, guard, message) in [
            (&readers, READ_ONLY_CHECK, read_only(ctx.table_name)),
            (&partial, PRIVILEGE_CHECK, permission_denied(ctx.table_name)),
        ] {
            if roles.is_none() {
                continue;
            }
            let caller = assigned.clone().filter(|_| matches!(event, TriggerEvent::Update(_)));
            guards.push(backing_abort_trigger(
                &format!("{}_{verb}_{guard}", ctx.inner_table_name),
                &ctx.inner_table_name,
                TriggerPeriod::Before,
                event.clone(),
                write_guard_condition_expr(for_roles(roles, caller, options), options),
                &owners,
                &message,
            ));
        }
    }
    Ok(guards)
}

/// The condition holding unless an `UPDATE` of `table` stands for what a
/// `BEFORE` trigger assigns to `NEW`, which PostgreSQL asks no privilege for,
/// `None` where no trigger assigns it.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(super) fn outside_maintenance<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    let maintained = [MaintainedEvent::Insert, MaintainedEvent::Update]
        .into_iter()
        .any(|event| maintains(table, schema, options, event));
    if !maintained {
        return Ok(None);
    }
    let stored = stored_table_name(table);
    let identity = super::reentry::row_identity(&stored, schema)?;
    Ok(Some(super::reentry::unmarked(&super::reentry::marker_table(&stored), "OLD", identity)))
}

/// Has every `BEFORE` trigger of `statements` on a backing table raise what
/// its privilege guards refuse ahead of its own body, as PostgreSQL checks
/// privileges before policies and constraints.
///
/// SQLite fires the `TEMP` triggers of a table outside `temp` in the order of
/// a hash table of their names, which depends on every other `TEMP` trigger of
/// the connection, so no order of creation puts the guards first.
pub(super) fn refuse_privileges_first(statements: &mut [Statement]) {
    let refusals: Vec<(String, TriggerEvent, Statement)> = statements
        .iter()
        .filter_map(|statement| {
            let Statement::CreateTrigger(guard) = statement else { return None };
            if !refuses_privilege(guard) {
                return None;
            }
            let Some(ConditionalStatements::BeginEnd(body)) = &guard.statements else {
                return None;
            };
            let mut raise = body.statements.first()?.clone();
            if let Statement::Query(query) = &mut raise
                && let SetExpr::Select(select) = &mut *query.body
            {
                select.selection.clone_from(&guard.condition);
            }
            let event = guard.events.first()?.clone();
            Some((emitted_namespace::key(&guard.table_name), event, raise))
        })
        .collect();
    if refusals.is_empty() {
        return;
    }
    for statement in statements {
        let Statement::CreateTrigger(trigger) = statement else { continue };
        if trigger.period != Some(TriggerPeriod::Before) || refuses_privilege(trigger) {
            continue;
        }
        let table = emitted_namespace::key(&trigger.table_name);
        let refused = refusals.iter().filter(|(guarded, event, _)| {
            *guarded == table
                && trigger
                    .events
                    .iter()
                    .any(|fired| core::mem::discriminant(fired) == core::mem::discriminant(event))
        });
        if let Some(ConditionalStatements::BeginEnd(body)) = &mut trigger.statements {
            body.statements.splice(0..0, refused.map(|(_, _, raise)| raise.clone()));
        }
    }
}

/// Whether `trigger` is a guard [`generate_privilege_guard_sql`] builds.
fn refuses_privilege(trigger: &CreateTrigger) -> bool {
    emitted_namespace::key(&trigger.name)
        .strip_prefix(&emitted_namespace::key(&trigger.table_name))
        .is_some_and(|rest| {
            ["insert", "update", "delete"].into_iter().any(|verb| {
                rest.strip_prefix('_')
                    .and_then(|rest| rest.strip_prefix(verb))
                    .and_then(|rest| rest.strip_prefix('_'))
                    .is_some_and(|guard| guard == READ_ONLY_CHECK || guard == PRIVILEGE_CHECK)
            })
        })
}

/// Generates the view standing for a table with a backing table, its write
/// triggers as `grants` allow, and, under row-level security, its policy
/// guards and, where the options name an audit table, validation monitors.
///
/// # Errors
///
/// Returns an error if table metadata or policy expressions cannot be
/// resolved.
pub(crate) fn generate_view_statements<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    grants: &RoleTable,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    // Each guard of a write reads the policies it judges, so a policy left to
    // the server in part is reported by the first.
    let mut reported: Vec<String> = Vec::new();
    let emit = &mut |warning: crate::warnings::TranslationWarning| {
        if let crate::warnings::TranslationWarning::LeftToServer { construct, name, .. } = &warning
            && construct == "POLICY"
        {
            if reported.contains(name) {
                return;
            }
            reported.push(name.clone());
        }
        emit(warning);
    };
    let mut statements =
        vec![generate_rls_view_statement_with_context(table, schema, options, grants, emit)?];
    // Created before every other guard on the backing table, so SQLite, which
    // fires the newest trigger first, checks these after the policies, as
    // PostgreSQL checks constraints after them.
    let ctx = RlsTriggerContext::new(table, options);
    statements.extend(super::withheld::Withheld::of(table, schema, grants)?.guards(
        table,
        &ctx.inner_table_name,
        schema,
        options,
        emit,
    )?);

    if grants.is_read_only() {
        statements.extend(generate_readonly_view_trigger_sql(table, schema, options, emit)?);
        statements.extend(generate_privilege_guard_sql(table, schema, options, grants)?);
    } else {
        statements.extend(generate_insert_trigger_sql(table, schema, options, grants, emit)?);

        // Backing-table guards cover the writes that reach the backing table
        // directly, the RETURNING and ON CONFLICT redirects among them.
        if let Some(check) = generate_insert_check_trigger_sql(table, schema, options, emit)? {
            statements.push(check);
        }
        statements.extend(generate_update_check_trigger_sql(table, schema, options, emit)?);
        if let Some(check) = generate_delete_check_trigger_sql(table, schema, options, emit)? {
            statements.push(check);
        }
        statements.extend(generate_privilege_guard_sql(table, schema, options, grants)?);

        statements.extend(generate_update_trigger_sql(table, schema, options, grants, emit)?);
        statements.push(generate_delete_trigger_sql(table, schema, options, grants, emit)?);
    }

    if !table.has_row_level_security(schema)? {
        return Ok(statements);
    }
    // A deny-all view makes the monitor useless rather than strict: its check
    // asks whether a backing row is visible through the view, which is
    // always no here, so it would flag every write and distinguish nothing.
    // Report the configuration once now instead of once per row at runtime.
    if matches!(rls_read_predicate(table, schema, options, emit)?, PolicyPredicate::DenyAll) {
        emit(crate::warnings::TranslationWarning::RlsDeniesEveryRow {
            table: table.table_name().to_owned(),
        });
    } else if let Some(audit_table_name) = options.get_rls_audit_table_name() {
        statements.extend(generate_rls_validation_statements(
            table,
            schema,
            options,
            audit_table_name,
        )?);
    }

    Ok(statements)
}

/// Generates all RLS-related SQL statements for a table, for a caller holding
/// every privilege.
///
/// # Errors
///
/// Returns an error if table metadata or policy expressions cannot be resolved.
pub(crate) fn generate_rls_statements_with_context<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let grants = RoleTable::of(table, None, schema)?;
    generate_view_statements(table, schema, options, &grants, emit)
}

/// Renames a CREATE TABLE statement to use the inner table name for RLS.
/// Also updates any foreign key references to other RLS tables.
#[must_use]
pub(crate) fn rename_table_for_rls<DB: sql_traits::traits::DatabaseLike>(
    create_table: &CreateTable,
    options: &Pg2SqliteOptions,
    _schema: &DB,
) -> CreateTable {
    let suffix = options.get_rls_table_suffix();
    let mut renamed = create_table.clone();
    renamed.name = append_suffix(&renamed.name, suffix);

    renamed
}

fn generated_column(table: &str, column: &str) -> Expr {
    Expr::CompoundIdentifier(vec![quoted_ident(table), quoted_ident(column)])
}

fn row_identifier_expr(pk_columns: &[String], prefix: &str) -> Expr {
    let mut expressions = pk_columns.iter().map(|column| {
        concat(
            string_literal(&format!("{column}=")),
            simple_function_expr("quote", vec![prefixed_column_expr(prefix, column)], None),
        )
    });
    let Some(first) = expressions.next() else {
        return string_literal("<no PK>");
    };
    expressions
        .fold(first, |joined, expression| concat(concat(joined, string_literal(", ")), expression))
}

fn row_visibility_expr(table_name: &str, pk_columns: &[String], prefix: &str) -> Expr {
    let selection = pk_columns
        .iter()
        .map(|column| {
            Expr::BinaryOp {
                left: Box::new(generated_column(table_name, column)),
                op: BinaryOperator::Eq,
                right: Box::new(prefixed_column_expr(prefix, column)),
            }
        })
        .reduce(|left, right| {
            Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
        })
        .unwrap_or_else(|| {
            Expr::BinaryOp {
                left: Box::new(integer_literal(1)),
                op: BinaryOperator::Eq,
                right: Box::new(integer_literal(1)),
            }
        });
    Expr::Exists {
        subquery: Box::new(single_expr_query(
            integer_literal(1),
            from_relation(plain_table_factor(generated_object_name(table_name))),
            Some(selection),
        )),
        negated: false,
    }
}

/// The `violation_type` the monitor records for a written row the view does
/// not show.
const SELECT_NOT_VISIBLE: &str = "select_not_visible";

/// The `policy_name` the monitor records, the policy that hides the row.
const SELECT_POLICY: &str = "SELECT policy";

/// The operations the monitor watches, each named as in its trigger's name.
const MONITORED_OPERATIONS: [&str; 2] = ["insert", "update"];

/// The `severity` the monitor records, under strict validation and without.
const SEVERITIES: [&str; 2] = ["error", "warning"];

/// The longest `row_identifier` the monitor records, the rest of a longer one
/// cut off.
const ROW_IDENTIFIER_LENGTH: i64 = 4096;

/// The length of the `datetime('now')` text the monitor records as
/// `detected_at`.
const DATETIME_LENGTH: i64 = 19;

/// The longest name PostgreSQL gives a table or a role, `NAMEDATALEN - 1`
/// bytes, so at most as many characters.
pub(crate) const NAME_LENGTH: i64 = 63;

fn severity(strict_mode: bool) -> &'static str {
    if strict_mode { SEVERITIES[0] } else { SEVERITIES[1] }
}

/// The `detail` the monitor records for a row written by `operation`.
fn monitor_detail(operation: &str) -> String {
    let past_participle = if operation == "insert" { "inserted into" } else { "updated in" };
    format!(
        "Row {past_participle} backing table but not readable through the RLS view\x3b \
         PostgreSQL allows this for writes without RETURNING"
    )
}

fn generate_monitoring_trigger_statement(
    table_name: &str,
    inner_table_name: &str,
    pk_columns: &[String],
    audit_table_name: &str,
    strict_mode: bool,
    operation: &str,
) -> Statement {
    let event =
        if operation == "insert" { TriggerEvent::Insert } else { TriggerEvent::Update(Vec::new()) };
    let source = make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            ast_builder::select_items(vec![
                string_literal(table_name),
                string_literal(SELECT_NOT_VISIBLE),
                simple_function_expr(
                    "substr",
                    vec![
                        row_identifier_expr(pk_columns, "NEW"),
                        integer_literal(1),
                        integer_literal(ROW_IDENTIFIER_LENGTH),
                    ],
                    None,
                ),
                string_literal(SELECT_POLICY),
                simple_function_expr("datetime", vec![string_literal("now")], None),
                string_literal(severity(strict_mode)),
                string_literal(&monitor_detail(operation)),
            ]),
            Vec::new(),
            None,
        ))),
    );
    let audit_columns = [
        "table_name",
        "violation_type",
        "row_identifier",
        "policy_name",
        "detected_at",
        "severity",
        "detail",
    ]
    .into_iter()
    .map(generated_object_name)
    .collect();
    ast_builder::trigger(
        generated_object_name(&format!("{inner_table_name}_rls_monitor_{operation}")),
        generated_object_name(inner_table_name),
        TriggerPeriod::After,
        event,
        true,
        Some(Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr: Box::new(Expr::Nested(Box::new(row_visibility_expr(
                table_name, pk_columns, "NEW",
            )))),
        }),
        vec![ast_builder::insert(generated_object_name(audit_table_name), audit_columns, source)],
    )
}

fn generate_validation_view_statement(
    table_name: &str,
    inner_table_name: &str,
    columns: &[String],
    pk_columns: &[String],
) -> Statement {
    let match_columns = if pk_columns.is_empty() { columns } else { pk_columns };
    let selection = match_columns
        .iter()
        .map(|column| {
            Expr::BinaryOp {
                left: Box::new(generated_column(inner_table_name, column)),
                op: BinaryOperator::Eq,
                right: Box::new(generated_column(table_name, column)),
            }
        })
        .reduce(|left, right| {
            Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
        })
        .expect("a table has at least one column");
    let visible_row = Expr::Exists {
        subquery: Box::new(single_expr_query(
            integer_literal(1),
            from_relation(plain_table_factor(generated_object_name(table_name))),
            Some(selection),
        )),
        negated: true,
    };
    let query = make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            columns
                .iter()
                .map(|column| SelectItem::UnnamedExpr(Expr::Identifier(quoted_ident(column))))
                .collect(),
            from_relation(plain_table_factor(generated_object_name(inner_table_name))),
            Some(visible_row),
        ))),
    );
    ast_builder::create_view(
        generated_object_name(&format!("{inner_table_name}_violations")),
        Vec::new(),
        query,
    )
}

/// A column of a table the translation adds.
pub(crate) fn generated_table_column(name: &str, data_type: DataType, not_null: bool) -> ColumnDef {
    let options = if not_null {
        vec![ColumnOptionDef { name: None, option: ColumnOption::NotNull }]
    } else {
        Vec::new()
    };
    ColumnDef { name: quoted_ident(name), data_type, options }
}

/// A `NOT NULL` text column of a table the translation adds, holding only
/// what `check` admits.
pub(crate) fn generated_text_column(name: &str, check: Expr) -> ColumnDef {
    let mut column = generated_table_column(name, DataType::Text, true);
    column.options.push(ColumnOptionDef {
        name: None,
        option: ColumnOption::Check(sqlparser::ast::CheckConstraint {
            name: None,
            expr: Box::new(check),
            enforced: None,
            no_inherit: false,
            on_conflict: None,
        }),
    });
    column
}

/// `<column> <> '' AND length(<column>) <= <bound>`.
pub(crate) fn non_empty_at_most(column: &str, bound: i64) -> Expr {
    let column = || Expr::Identifier(quoted_ident(column));
    Expr::BinaryOp {
        left: Box::new(Expr::BinaryOp {
            left: Box::new(column()),
            op: BinaryOperator::NotEq,
            right: Box::new(string_literal("")),
        }),
        op: BinaryOperator::And,
        right: Box::new(Expr::BinaryOp {
            left: Box::new(simple_function_expr("length", vec![column()], None)),
            op: BinaryOperator::LtEq,
            right: Box::new(integer_literal(bound)),
        }),
    }
}

/// `<column> IN (<values>)`.
pub(crate) fn one_of<S: AsRef<str>>(column: &str, values: &[S]) -> Expr {
    Expr::In {
        expr: Box::new(Expr::Identifier(quoted_ident(column))),
        target: InTarget::List(values.iter().map(|value| string_literal(value.as_ref())).collect()),
        negated: false,
        global: false,
    }
}

/// `"id" INTEGER PRIMARY KEY`, the key of a table the translation adds, which
/// names the table's `rowid`.
pub(crate) fn generated_key_column() -> ColumnDef {
    ColumnDef {
        name: quoted_ident("id"),
        data_type: DataType::Integer(None),
        options: vec![ColumnOptionDef {
            name: None,
            option: ColumnOption::PrimaryKey(sqlparser::ast::PrimaryKeyConstraint {
                name: None,
                index_name: None,
                index_type: None,
                columns: Vec::new(),
                include: Vec::new(),
                index_options: Vec::new(),
                characteristics: None,
                on_conflict: None,
            }),
        }],
    }
}

fn audit_id_column() -> ColumnDef {
    let words = ["PRIMARY", "KEY", "AUTOINCREMENT"]
        .into_iter()
        .map(|value| {
            Token::Word(Word {
                value: value.to_string(),
                quote_style: None,
                keyword: sqlparser::keywords::Keyword::NoKeyword,
            })
        })
        .collect();
    ColumnDef {
        name: quoted_ident("id"),
        data_type: DataType::Integer(None),
        options: vec![ColumnOptionDef { name: None, option: ColumnOption::DialectSpecific(words) }],
    }
}

/// Generates the complete set of RLS validation statements for a table.
///
/// # Errors
///
/// Returns an error if the table metadata cannot be resolved.
pub fn generate_rls_validation_statements<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &Pg2SqliteOptions,
    audit_table_name: &str,
) -> Result<Vec<Statement>, Error> {
    let table_name = table.table_name();
    let inner_table_name = format!("{}{}", table_name, options.get_rls_table_suffix());
    let pk_columns = collect_pk_column_names(table, schema)?;
    let all_columns = collect_column_names(table, schema)?;
    let strict_mode = options.is_strict_rls_validation();

    let mut statements: Vec<Statement> = MONITORED_OPERATIONS
        .into_iter()
        .map(|operation| {
            generate_monitoring_trigger_statement(
                table_name,
                &inner_table_name,
                &pk_columns,
                audit_table_name,
                strict_mode,
                operation,
            )
        })
        .collect();
    statements.push(generate_validation_view_statement(
        table_name,
        &inner_table_name,
        &all_columns,
        &pk_columns,
    ));
    Ok(statements)
}

/// Builds the RLS audit table statement, each text column admitting only
/// what the monitor records.
pub fn generate_rls_audit_table(audit_table_name: &str) -> Statement {
    let details: Vec<String> = MONITORED_OPERATIONS.into_iter().map(monitor_detail).collect();
    ast_builder::create_table(
        generated_object_name(audit_table_name),
        vec![
            audit_id_column(),
            generated_text_column("table_name", non_empty_at_most("table_name", NAME_LENGTH)),
            generated_text_column(
                "violation_type",
                one_of("violation_type", &[SELECT_NOT_VISIBLE]),
            ),
            generated_text_column(
                "row_identifier",
                non_empty_at_most("row_identifier", ROW_IDENTIFIER_LENGTH),
            ),
            generated_text_column("policy_name", one_of("policy_name", &[SELECT_POLICY])),
            generated_text_column("detected_at", non_empty_at_most("detected_at", DATETIME_LENGTH)),
            generated_text_column("severity", one_of("severity", &SEVERITIES)),
            generated_text_column("detail", one_of("detail", &details)),
        ],
    )
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use alloc::rc::Rc;

    use sql_traits::{
        structs::{Deployment, ParserDB},
        traits::{DatabaseLike, TableLike},
    };
    use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

    use super::{hiding_policies, roles_missing_rows};
    use crate::{
        impls::{batch_cache::address, role_set::RoleSet},
        options::{Pg2SqliteOptions, TranslationContext, acting_as},
    };

    /// An answer is kept by the address of its schema, which a schema freed
    /// before the batch ends would hand to another.
    #[test]
    fn hiding_policies_are_kept_for_the_schemas_the_batch_holds_alone() {
        let schema = ParserDB::from_statements(
            Parser::parse_sql(
                &PostgreSqlDialect {},
                "CREATE ROLE app_user;
                 CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT);
                 GRANT SELECT ON docs TO app_user;
                 ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY shown ON docs FOR SELECT USING (title = 'shown');",
            )
            .expect("schema SQL should parse"),
            "test".to_string(),
        )
        .expect("schema should build");
        let options = TranslationContext::from_owned(acting_as("app_user"));
        let table = schema.tables().next().expect("the schema declares docs");
        let hiding = || hiding_policies(table, &schema, &options).expect("the policy translates");
        let kept = || {
            let (at, table) = (address(&schema), address(table));
            let cache = options.batch_cache().borrow();
            cache.hiding_policies.of((at, table), Some("app_user")).cloned()
        };
        let named = Some(Rc::from(["shown".to_string()]));

        assert_eq!(hiding(), named);
        assert_eq!(kept(), None);

        options.batch_cache().borrow_mut().keep_for([&schema]);
        assert_eq!(hiding(), named);
        assert_eq!(kept(), Some(named.clone()));
        assert_eq!(hiding(), named);
    }

    /// The answer belongs to the table and the schema holding it, so one
    /// asked by a statement written against another schema is kept for all.
    #[test]
    fn hiding_policies_are_kept_whatever_schema_the_statement_was_written_against() {
        let parsed = |sql: &str| {
            ParserDB::from_statements(
                Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("schema SQL should parse"),
                "test".to_string(),
            )
            .expect("schema should build")
        };
        let docs = "CREATE ROLE app_user;
             CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT);
             GRANT SELECT ON docs TO app_user;
             ALTER TABLE docs ENABLE ROW LEVEL SECURITY;";
        let earlier = parsed(&format!("{docs} CREATE TABLE shared(id INTEGER PRIMARY KEY);"));
        let schema = parsed(&format!(
            "{docs}
             CREATE TABLE shared(doc_id INTEGER PRIMARY KEY);
             GRANT SELECT ON shared TO app_user;
             CREATE POLICY shown ON docs FOR SELECT
                 USING (id IN (SELECT doc_id FROM shared));"
        ));
        let options = TranslationContext::from_owned(acting_as("app_user"));
        let table = schema.tables().find(|table| table.table_name() == "docs").expect("docs");
        options.batch_cache().borrow_mut().keep_for([&schema]);

        let hiding = hiding_policies(table, &schema, &options.with_written_schema(&earlier))
            .expect("the policy translates");

        assert_eq!(hiding, Some(Rc::from(["shown".to_string()])));
        let cache = options.batch_cache().borrow();
        let kept = cache.hiding_policies.of((address(&schema), address(table)), Some("app_user"));
        assert_eq!(kept, Some(&hiding));
    }

    /// The roles missing rows belong to the table and the schema holding it,
    /// so they are kept for the schemas the batch holds alone, whatever
    /// schema the statement asking was written against.
    #[test]
    fn roles_missing_rows_are_kept_for_the_schemas_the_batch_holds_alone() {
        let parsed = |sql: &str| {
            ParserDB::from_statements(
                Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("schema SQL should parse"),
                "test".to_string(),
            )
            .expect("schema should build")
        };
        let docs = "CREATE ROLE gateway;
             CREATE ROLE alice;
             CREATE ROLE bob;
             CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT);
             GRANT SELECT ON docs TO alice, bob;
             ALTER TABLE docs ENABLE ROW LEVEL SECURITY;";
        let earlier = parsed(&format!("{docs} CREATE TABLE shared(id INTEGER PRIMARY KEY);"));
        let schema = parsed(&format!(
            "{docs}
             CREATE TABLE shared(doc_id INTEGER PRIMARY KEY);
             GRANT SELECT ON shared TO alice, bob;
             CREATE POLICY every ON docs FOR SELECT TO alice USING (true);
             CREATE POLICY listed ON docs FOR SELECT TO bob
                 USING (id IN (SELECT doc_id FROM shared));"
        ));
        let deployment =
            Deployment::new("gateway", ["alice", "bob"], []).expect("two acting roles");
        let options = TranslationContext::from_owned(
            Pg2SqliteOptions::default()
                .with_deployment(deployment)
                .with_runtime_role_function("request_role"),
        );
        let table = schema.tables().find(|table| table.table_name() == "docs").expect("docs");
        let missing = || {
            roles_missing_rows(table, &schema, &options.with_written_schema(&earlier))
                .expect("the policies translate")
        };
        let kept = || {
            let cache = options.batch_cache().borrow();
            cache.missing_rows.of((address(&schema), address(table)), None).cloned()
        };
        let bob = Some(RoleSet::of([false, true]));

        assert_eq!(missing(), bob);
        assert_eq!(kept(), None);

        options.batch_cache().borrow_mut().keep_for([&schema]);
        assert_eq!(missing(), bob);
        assert_eq!(kept(), Some(bob.clone()));
        assert_eq!(missing(), bob);
    }

    /// A policy calling a function one role may not execute hides the table's
    /// rows from that role too, failing its reads.
    #[test]
    fn hiding_policies_name_a_policy_one_role_may_not_run() {
        let schema = ParserDB::from_statements(
            Parser::parse_sql(
                &PostgreSqlDialect {},
                "CREATE ROLE gateway;
                 CREATE ROLE alice;
                 CREATE ROLE bob;
                 CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT);
                 GRANT SELECT ON docs TO alice, bob;
                 CREATE FUNCTION is_shown(title TEXT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE
                     AS $$ SELECT title = 'shown' $$;
                 REVOKE EXECUTE ON FUNCTION is_shown(TEXT) FROM PUBLIC;
                 GRANT EXECUTE ON FUNCTION is_shown(TEXT) TO alice;
                 ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY shown ON docs FOR SELECT USING (is_shown(title));",
            )
            .expect("schema SQL should parse"),
            "test".to_string(),
        )
        .expect("schema should build");
        let deployment =
            Deployment::new("gateway", ["alice", "bob"], []).expect("two acting roles");
        let options = TranslationContext::from_owned(
            Pg2SqliteOptions::default()
                .with_deployment(deployment)
                .with_runtime_role_function("request_role"),
        );
        let table = schema.tables().next().expect("the schema declares docs");
        options.batch_cache().borrow_mut().keep_for([&schema]);
        let hiding = |role| hiding_policies(table, &schema, &options.settled_for(Some(role)));

        let named = Some(Rc::from(["shown".to_string()]));
        assert_eq!(hiding("alice").expect("alice may execute the function"), named);
        assert_eq!(hiding("bob").expect("the replica fails bob's reads"), named);
    }
}
