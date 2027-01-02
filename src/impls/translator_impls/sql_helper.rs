//! A call to a `LANGUAGE sql` function the schema declares, written as its
//! body or as a call to a helper function holding its body.
//!
//! SQLite has no functions of the schema's own to call. A call to one whose
//! body reads no relation is replaced by the expression its body selects,
//! with the call's arguments bound to the parameters and the result cast to
//! the declared return type. The caller then translates that expression where
//! the call stood, so the setting reads in an accessor such as
//! `authz.caller_id()` go through the deployment's session variable mappings
//! as if written in place. A body selecting from the one row a `plpgsql`
//! function with output parameters returns, as `SELECT id FROM
//! authz.acting_installation()`, is replaced the same way, each output
//! standing for what `FunctionLike::returned_values` finds it holding when
//! the function returns under the deployment. A call to one whose body reads
//! relations reads the rows of a helper function the replica registers, whose
//! body runs as a statement of its own, as PostgreSQL calls such a function,
//! and a call in `FROM` that PostgreSQL inlines reads the body in place.
//!
//! The body is read as PostgreSQL runs it. Its unqualified calls resolve
//! under the function's own `search_path`, its own calls to other helpers
//! expand under the role it runs as, the owner for `SECURITY DEFINER`, and
//! every call checks that role's `EXECUTE` on the function, and `USAGE` on its
//! schema where PostgreSQL looks the name up as the call runs. A `SECURITY
//! DEFINER` body reading no relation whose calls reach a body reading relations
//! is read as a body reading relations, so those calls translate as its owner.
//! A condition the arguments and the session reads the replica answers decide
//! is written as its value, and the branch it rules out is dropped, before the
//! body's calls expand and before a `SECURITY DEFINER` body is read as a body
//! reading relations. A call whose equivalence the inliner cannot establish is
//! refused with the function's name and the reason.

use alloc::{borrow::Cow, rc::Rc};
use core::{borrow::Borrow, convert::Infallible, ops::ControlFlow};

use sql_traits::{
    structs::{
        Assumption, CallResolution, ColumnDefinition, Deployment, ExpressionContext,
        ExpressionScope, FunctionKind, IdentifierCase, Raising, ReturnedOutput, ReturnedValue,
        TargetName, UnqualifiedName,
    },
    traits::{
        ColumnLike, DataTypeLike, DatabaseLike, FunctionLike, RoleLike, SchemaLike, TableLike,
    },
    utils::{
        identifier_resolution::identifiers_match,
        walk::{
            Walk, WalkMut, walk, walk_expressions, walk_expressions_mut, walk_mut, walk_relations,
            walk_relations_mut,
        },
    },
};
use sqlparser::{
    ast::{
        ArgMode, BinaryOperator, CaseWhen, CastKind, Cte, DataType, Expr, Function, FunctionArg,
        FunctionArgExpr, FunctionArguments, FunctionBehavior, FunctionCalledOnNull,
        FunctionSecurity, GroupByExpr, Ident, InTarget, JoinConstraint, JoinOperator, ObjectName,
        ObjectNamePart, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr,
        Statement, TableAlias, TableAliasColumnDef, TableFactor, TableFunctionArgs, TableWithJoins,
        UnaryOperator, Value, ValueWithSpan, Visitor, VisitorMut, With,
        helpers::attached_token::AttachedToken,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use super::definer::ActionOwner;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::{ExpansionKey, KeptExpansion, Returned, address},
        bind_once::is_atomic,
        call_scope::rewrite_calls_in_scope,
        expr_helpers::is_null,
        object_name::{
            diagnostic_function_name, last_ident, resolve_translation_table, same_identifier,
        },
        privileges::{RoleTable, names_table_with_backing},
        query_builder::{
            from_relation, make_query, make_simple_select, plain_table_factor,
            plain_table_with_joins, single_expr_query, table_function_factor,
        },
        replay::is_replayable,
        role_arms::{self, Arm},
        session_variable::{self, SessionRead},
        translator_impls::{
            decided::Decider,
            definer::{backing_name, invoked_backing_name},
            definer_helper::SharedSets,
        },
    },
    options::{InlinedBody, TranslationContext},
    traits::TranslatorWithContext,
    warnings::WarningSink,
};

type Role<DB> = <DB as DatabaseLike>::Role;

/// Whether `call` runs a function the destination registers under
/// `with_user_defined_functions`: an unqualified call of a declared name, or
/// a call qualified by a schema holding a function of that name. A name
/// PostgreSQL cannot look up runs none.
pub(crate) fn calls_destination<DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> bool {
    last_ident(&call.name).is_some_and(|name| options.declares_user_defined_function(&name.value))
        && (call.name.0.len() == 1
            || schema
                .functions_reached_by(call, IdentifierCase::AsWritten)
                .is_ok_and(|mut reached| reached.any(|function| !in_pg_catalog(function))))
}

/// The declared overload selected by `call`, excluding destination functions.
pub(crate) fn declared_helper<'s, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<&'s DB::Function>, Error> {
    if calls_destination(call, schema, options) {
        return Ok(None);
    }
    schema_helper(call, schema, options)
}

/// The declared overload selected by `call`, outside `pg_catalog`.
pub(crate) fn schema_helper<'s, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &'s DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<&'s DB::Function>, Error> {
    let mut reached = false;
    let mut declared = false;
    for function in schema.functions_reached_by(call, IdentifierCase::AsWritten)? {
        reached = true;
        if !in_pg_catalog(function) {
            declared = true;
            break;
        }
    }
    if !declared
        && (reached
            || !last_ident(&call.name).is_some_and(|name| {
                schema.functions_named(&name.value).any(|function| !in_pg_catalog(function))
            }))
    {
        return Ok(None);
    }
    Ok(resolved_function(call, schema, options)?.filter(|function| !in_pg_catalog(*function)))
}

/// The function selected by the call's argument types.
fn resolved_function<'schema, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &'schema DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<&'schema DB::Function>, Error> {
    let argument_types = crate::impls::expression_type::argument_type_names(call, |argument| {
        crate::impls::expression_type::type_name(argument, schema, options)
    })?;
    let argument_types = argument_types.iter().map(Option::as_deref).collect::<Vec<_>>();
    match resolved_call(call, schema, &argument_types)? {
        Some(CallResolution::Selected(selected)) => Ok(Some(selected.function())),
        Some(CallResolution::Undetermined(functions)) => {
            match functions.as_slice() {
                [function] => Ok(Some(*function)),
                functions if functions.iter().any(|function| !in_pg_catalog(*function)) => {
                    Err(refusal(&call.name, "argument types do not select a single overload"))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Resolves argument types, preserving PostgreSQL's call refusals.
pub(crate) fn resolved_call<'schema, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &'schema DB,
    argument_types: &[Option<&str>],
) -> Result<Option<CallResolution<'schema, DB>>, Error> {
    use sql_traits::errors::Unresolved;

    let reason = match schema.resolve_call(call, argument_types, IdentifierCase::AsWritten)? {
        Some(CallResolution::NotFound) => Unresolved::DoesNotExist,
        Some(CallResolution::Ambiguous(_)) => Unresolved::NotUnique,
        Some(CallResolution::UnboundPolymorphic(_)) => Unresolved::PolymorphicUnknown,
        resolution => return Ok(resolution),
    };
    let case = IdentifierCase::AsWritten;
    let function_name = call
        .name
        .0
        .iter()
        .filter_map(ObjectNamePart::as_ident)
        .map(|name| case.compared_form(&name.value, name.quote_style.is_some()).into_owned())
        .collect::<Vec<_>>()
        .join(".");
    let argument_types = argument_types
        .iter()
        .map(|argument| {
            let argument = argument.unwrap_or("unknown");
            crate::impls::expression_type::parse_type_name(argument)
                .as_ref()
                .and_then(sqlparser_expr_eval::builtin_type)
                .map_or(argument, |data_type| data_type.diagnostic_name())
                .into()
        })
        .collect();
    Err(sql_traits::errors::Error::UnresolvedCall { function_name, argument_types, reason }.into())
}

/// Whether `function` is one of PostgreSQL's own.
pub(crate) fn in_pg_catalog<T: sql_traits::traits::FunctionLike>(function: &T) -> bool {
    function.target_name().schema().is_some_and(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
}

/// What a call to a `LANGUAGE sql` function the schema declares is written
/// as.
#[derive(PartialEq)]
pub(crate) enum Inlined {
    /// The PostgreSQL expression the call stands for, which the caller
    /// translates where the call stood.
    Postgres(Expr),
    /// The SQLite expression the call translates to, a body reading relations
    /// already translated as the role it runs as.
    Sqlite(Expr),
}

/// What `call` is written as, when it calls a `LANGUAGE sql` function the
/// schema declares: the function's body with the call's arguments bound, its
/// calls to other declared functions expanded the same way.
///
/// A body reading no relation answers [`Inlined::Postgres`]. A body reading
/// relations answers [`Inlined::Sqlite`], a call to the helper function
/// holding the body, translated here because its relations translate to the
/// backing tables its owner reads, which the schema does not declare.
///
/// `None` leaves the call to the ordinary translation: a name
/// [`declared_helper`] answers no function for, and a function written in
/// another language, which has no expression to write in place of the call
/// and translates as the call it is.
///
/// Where the roles one translation serves need different SQL, the answer is
/// the [`Inlined::Sqlite`] choosing among them, which fails the statement for
/// a role PostgreSQL denies.
///
/// # Errors
///
/// Refuses a call to a declared function whose body the inliner cannot
/// replace it with, naming the function and the reason.
pub(crate) fn inlined_call<DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Inlined>, Error> {
    let helper = declared_helper(call, schema, options)?;
    let Some(helper) = helper.filter(|helper| written_in_sql(*helper)) else { return Ok(None) };
    let arms = role_arms::per_role(None, options, emit, |options, emit| {
        inlined_for_one(call, helper, schema, options, emit)
    })?;
    let arms = match role_arms::alike(arms) {
        Ok(inlined) => return Ok(Some(inlined)),
        Err(arms) => arms,
    };
    let arms = arms
        .into_iter()
        .map(|(roles, arm)| {
            let arm = match arm {
                Arm::Denied(sqlstate, message) => Arm::Denied(sqlstate, message),
                Arm::Answer(Inlined::Sqlite(expression)) => Arm::Answer(expression),
                Arm::Answer(Inlined::Postgres(expression)) => {
                    let settled = options.settled_for(role_arms::first_role(&roles, options));
                    Arm::Answer(expression.translate_with_warnings(schema, &settled, emit)?)
                }
            };
            Ok((roles, arm))
        })
        .collect::<Result<_, Error>>()?;
    Ok(Some(Inlined::Sqlite(role_arms::chosen(arms, options))))
}

/// [`inlined_call`] to `helper` for the role in force.
fn inlined_for_one<'s, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    helper: &'s DB::Function,
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
    emit: WarningSink<'_>,
) -> Result<Inlined, Error> {
    let caller = calling_role(schema, options)?;
    let mut inliner =
        Inliner { schema, options, expanding: Vec::new(), keep_sets: false, left_reading: false };
    match inliner.call(call, helper, caller)? {
        Expansion::Expression(expression) => Ok(Inlined::Postgres(expression)),
        Expansion::Rows(rows) => {
            rows.translate(true, schema, options, emit)
                .map(|query| Inlined::Sqlite(Expr::Subquery(Box::new(query))))
        }
    }
}

/// The rows `FROM name(arguments)` reads, when `helper` is a set-returning
/// `LANGUAGE sql` function running as its caller: the query its body runs,
/// with the arguments bound to the parameters, each column under its name in
/// `columns` and cast to its declared type. A function PostgreSQL calls
/// without inlining it, see [`is_called_in_from`], is read through the helper
/// function holding that query, and any other has the query written in place
/// of the call.
///
/// The arguments may read the queries around the call, as a column of an
/// enclosing query or a trigger's `NEW` and `OLD` do. `None` leaves a
/// `SECURITY DEFINER` helper and one written in another language to the set
/// `FunctionLike::helper_set` reads out of the helper.
///
/// # Errors
///
/// Refuses a call whose body the inliner cannot replace it with, naming the
/// function and the reason.
pub(crate) fn inlined_rows<'s, DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    arguments: &[FunctionArg],
    helper: &'s DB::Function,
    columns: &[Ident],
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
    emit: WarningSink<'_>,
) -> Result<Option<Query>, Error> {
    if !written_in_sql(helper)
        || !helper.returns_set()
        || helper.security_mode() == FunctionSecurity::Definer
    {
        return Ok(None);
    }
    let columns = columns.iter().cloned().zip(returned_row_types(name, helper, schema)?).collect();
    let caller = calling_role(schema, options)?;
    let mut inliner =
        Inliner { schema, options, expanding: Vec::new(), keep_sets: false, left_reading: false };
    let rows = inliner.set(name, arguments, helper, caller, columns)?;
    rows.translate(is_called_in_from(helper), schema, options, emit).map(Some)
}

/// Whether `function`'s body is SQL, the one language whose body has an
/// expression to write in place of a call.
pub(crate) fn written_in_sql<F: FunctionLike>(function: &F) -> bool {
    function.stored_language().as_deref() == Some("sql")
}

/// Whether `function` answers NULL, or no row, for a NULL argument without
/// running its body.
fn is_strict<F: FunctionLike>(function: &F) -> bool {
    matches!(
        function.null_input_behavior(),
        FunctionCalledOnNull::Strict | FunctionCalledOnNull::ReturnsNullOnNullInput
    )
}

/// Whether PostgreSQL calls `function` in `FROM` without inlining it, as it
/// does a `STRICT` function and one setting a configuration parameter.
fn is_called_in_from<F: FunctionLike>(function: &F) -> bool {
    is_strict(function) || !function.configuration_parameters().is_empty()
}

/// Whether `expr` reads a column outside any subquery it holds, which makes a
/// subquery passing it correlated with the row reading it.
fn reads_a_column_in_place(expr: &Expr) -> bool {
    struct Columns {
        depth: usize,
    }
    impl Visitor for Columns {
        type Break = ();

        fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) if self.depth == 0 => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    walk(expr, &mut Columns { depth: 0 }).is_break()
}

/// `expr` with every call it makes to a scalar `LANGUAGE sql` function the
/// schema declares written as that function's body, what [`inlined_call`]
/// gives each call, for a check that reads the expression before it is
/// translated. A call to a function returning a set stays as written, for
/// the membership test around it to translate.
///
/// # Errors
///
/// Refuses as [`inlined_call`] does, and where the roles served get different
/// bodies.
pub(crate) fn inlined_calls<'s, DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
) -> Result<Expr, Error> {
    role_arms::same_for_all(options, |options| {
        let caller = calling_role(schema, options)?;
        let mut inliner = Inliner {
            schema,
            options,
            expanding: Vec::new(),
            keep_sets: true,
            left_reading: false,
        };
        let mut expr = expr.clone();
        inliner.expand(&mut expr, caller)?;
        Ok(expr)
    })
}

/// The PostgreSQL query answering the rows of `call` to `helper`, a `LANGUAGE
/// sql` function returning a set, for a check that reads it before the call is
/// translated. The calls its body makes stay as written, and whether a role
/// may make the call is left to its translation.
///
/// # Errors
///
/// Refuses a call whose body the inliner cannot replace it with, and where the
/// roles served get different bodies.
pub(crate) fn inlined_set<'s, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    helper: &'s DB::Function,
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
) -> Result<Query, Error> {
    let arguments = match &call.args {
        FunctionArguments::List(list) => list.args.as_slice(),
        _ => &[],
    };
    let types = returned_row_types(&call.name, helper, schema)?;
    role_arms::same_for_all(options, |options| {
        let columns = types
            .iter()
            .enumerate()
            .map(|(position, &data_type)| {
                (Ident::new(format!("column{}", position + 1)), data_type)
            })
            .collect();
        let mut inliner = Inliner {
            schema,
            options,
            expanding: Vec::new(),
            keep_sets: true,
            left_reading: false,
        };
        let rows = inliner.set(&call.name, arguments, helper, None, columns)?;
        Ok(rows.into_query(false, schema))
    })
}

/// `condition`, which a statement evaluates as the role [`calling_role`]
/// answers, with each condition in it the acting role decides written as its
/// value and the branch it rules out dropped, as the body of a helper is. A
/// call to a `LANGUAGE sql` function whose body reads no relation decides as
/// the expression it expands to. A condition naming a relation is answered
/// whole, since PostgreSQL checks `SELECT` on every relation a statement names
/// before running any branch of it.
///
/// # Errors
///
/// Refuses a call a dropped branch makes that the calling role may not make,
/// and propagates a failure to type a `CASE` or a kept operand.
pub(crate) fn decided_condition<'c, 's, DB: sql_traits::traits::DatabaseLike>(
    condition: &'c Expr,
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
) -> Result<Cow<'c, Expr>, Error> {
    if names_relation(condition) {
        return Ok(Cow::Borrowed(condition));
    }
    let caller = calling_role(schema, options)?;
    let mut condition = condition.clone();
    let _: ControlFlow<()> = walk_expressions_mut(&mut condition, |expr| {
        crate::impls::function_helpers::drop_call_output_name(expr);
        ControlFlow::Continue(())
    });
    let mut calls = StandingIn { caller, schema, options, values: Vec::new(), written: Vec::new() };
    let _: ControlFlow<()> = walk_mut(&mut condition, &mut calls);
    let StandingIn { values, mut written, .. } = calls;
    let caller = (caller, Lookup::of_context(options));
    fold_stood_in(&mut condition, &values, &mut written, caller, schema, options)?;
    Ok(Cow::Owned(condition))
}

/// Writes a stand-in for each call that expands to an expression, before the
/// walk reaches the calls among its arguments. Folding the body of a call
/// numbers stand-ins of its own, so no argument it is expanded with may hold
/// one.
struct StandingIn<'s, 'o, DB: sql_traits::traits::DatabaseLike> {
    caller: Option<ActionOwner<'s, DB>>,
    schema: &'s DB,
    options: &'o TranslationContext<'s, DB>,
    /// What each call stood in for expands to.
    values: Vec<Expr>,
    /// Each call stood in for, as written.
    written: Vec<Expr>,
}

impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for StandingIn<'_, '_, DB> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if let Expr::Function(call) = expr
            && let Some((value, returned)) =
                expanded_expression(call, self.caller, self.schema, self.options)
        {
            let stand_in = stand_in(self.written.len(), returned, self.schema);
            self.values.push(value);
            self.written.push(core::mem::replace(expr, stand_in));
        }
        ControlFlow::Continue(())
    }
}

/// The expression `call` made as `caller` expands to, with the type it
/// answers, when it calls a `LANGUAGE sql` function whose body reads no
/// relation.
///
/// A call that does not expand decides nothing, and the translation writing
/// it refuses it where it is left.
fn expanded_expression<'s, DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    caller: Option<ActionOwner<'s, DB>>,
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
) -> Option<(Expr, &'s DB::DataType)> {
    let helper = declared_helper(call, schema, options).ok()??;
    if !written_in_sql(helper) {
        return None;
    }
    let returned = returned_type(&call.name, helper, schema).ok()?;
    let mut inliner =
        Inliner { schema, options, expanding: Vec::new(), keep_sets: false, left_reading: false };
    Some((inliner.expression(call, helper, caller).ok()??, returned))
}

/// Writes each condition `body` decides as its value and drops the branches
/// it rules out, checking that `role` may make every call those branches
/// make, each name in it found as `lookup` says, where the stand-in at index
/// `n` reads `values[n]`, then writes each stand-in left back as `written[n]`.
/// A condition is decided before its operands, so an operand written as its
/// value never hides from its condition that PostgreSQL computes it at run
/// time.
fn fold_stood_in<V: Borrow<Expr>, DB: sql_traits::traits::DatabaseLike>(
    body: &mut Expr,
    values: &[V],
    written: &mut [Expr],
    (role, lookup): (Option<ActionOwner<'_, DB>>, Lookup),
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let bound = |expr: &Expr| stood_in(expr).map(|index| values[index].borrow());
    let decider = Decider { schema, options, bound: &bound };
    let mut check = |call: &Function| {
        match (declared_helper(call, schema, options)?, role) {
            (Some(helper), Some(role)) => {
                check_privileges(&call.name, helper, role, lookup, schema)
            }
            _ => Ok(()),
        }
    };
    if let ControlFlow::Break(error) =
        walk_mut(&mut *body, &mut Folding { decider: &decider, check: &mut check })
    {
        return Err(error);
    }
    let _: ControlFlow<()> = walk_expressions_mut(body, |expr| {
        if let Some(index) = stood_in(expr) {
            *expr = core::mem::replace(&mut written[index], Expr::Value(Value::Null.into()));
        }
        ControlFlow::Continue(())
    });
    Ok(())
}

/// Folds each expression the walk meets before its subexpressions.
struct Folding<'f, 'd, 'o, DB: sql_traits::traits::DatabaseLike> {
    decider: &'f Decider<'d, 'o, DB>,
    check: &'f mut dyn FnMut(&Function) -> Result<(), Error>,
}

impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for Folding<'_, '_, '_, DB> {
    type Break = Error;

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Error> {
        self.decider.fold(expr, self.check).map_or_else(ControlFlow::Break, ControlFlow::Continue)
    }
}

/// The role a call in the statement being translated runs as: the owner of
/// the definer body it sits in, else the acting role. `None` when no acting
/// role is named, which is how a translation without a deployment runs, with
/// every privilege.
fn calling_role<'s, DB: sql_traits::traits::DatabaseLike>(
    schema: &'s DB,
    options: &TranslationContext<'s, DB>,
) -> Result<Option<ActionOwner<'s, DB>>, Error> {
    if let Some(running) = options.running_as() {
        return Ok(session_variable::first_served(schema, options)?.map(|_| running));
    }
    Ok(session_variable::acting_role(schema, options)?.map(ActionOwner::Declared))
}

/// Whether `call` names no column and holds no query and no placeholder.
fn reads_no_row(call: &Function) -> bool {
    if matches!(call.args, FunctionArguments::Subquery(_)) {
        return false;
    }
    walk_expressions(call, |expr| {
        match expr {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::CompoundFieldAccess { .. }
            | Expr::Subquery(_)
            | Expr::Exists { .. }
            | Expr::In { target: InTarget::Subquery(_), .. }
            | Expr::Function(Function { args: FunctionArguments::Subquery(_), .. })
            | Expr::Value(ValueWithSpan { value: Value::Placeholder(_), .. }) => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    })
    .is_continue()
}

/// Expands calls to declared functions, the functions being expanded kept to
/// refuse a cycle.
struct Inliner<'s, 'o, DB: sql_traits::traits::DatabaseLike> {
    schema: &'s DB,
    options: &'o TranslationContext<'s, DB>,
    expanding: Vec<&'s DB::Function>,
    /// Leaves a call to a function returning a set as written, and writes a
    /// body reading relations as the PostgreSQL query it runs.
    keep_sets: bool,
    /// Whether the expansion left a call to a function whose body reads
    /// relations as written, for the translation to reach.
    left_reading: bool,
}

/// What a call expands to.
#[expect(
    clippy::large_enum_variant,
    reason = "an expansion is matched as soon as the call is expanded"
)]
enum Expansion<'s, DB: sql_traits::traits::DatabaseLike> {
    /// The expression a body reading no relation computes.
    Expression(Expr),
    /// A body reading relations, translated by [`RowsCall::translate`].
    Rows(RowsCall<'s, DB>),
}

impl<'s, DB: sql_traits::traits::DatabaseLike> Inliner<'s, '_, DB> {
    /// `call` to `helper`, made as `caller`, as what it expands to, the
    /// expression a call reading no row expands to being kept for the batch.
    /// The rows of a body reading relations are expanded anew.
    fn call(
        &mut self,
        call: &Function,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Result<Expansion<'s, DB>, Error> {
        let key = self.expansion_key(call, caller);
        match key.as_ref().and_then(|key| self.kept(helper, key)) {
            Some(KeptExpansion { expression: Some(expression), .. }) => {
                Ok(Expansion::Expression(expression))
            }
            Some(_) => self.expanded_call(call, helper, caller),
            None => self.expanded_and_kept(call, helper, caller, key),
        }
    }

    /// The expression [`Self::call`] answers, `None` for a body reading
    /// relations.
    fn expression(
        &mut self,
        call: &Function,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Result<Option<Expr>, Error> {
        let key = self.expansion_key(call, caller);
        if let Some(kept) = key.as_ref().and_then(|key| self.kept(helper, key)) {
            return Ok(kept.expression);
        }
        Ok(match self.expanded_and_kept(call, helper, caller, key)? {
            Expansion::Expression(expression) => Some(expression),
            Expansion::Rows(_) => None,
        })
    }

    /// What is kept for the call `key` to `helper`.
    fn kept(&mut self, helper: &DB::Function, key: &ExpansionKey) -> Option<KeptExpansion> {
        let cache = self.options.batch_cache().borrow();
        let kept = cache.expansions.of(address(self.schema), address(helper), key)?;
        self.left_reading |= kept.left_reading;
        Some(kept.clone())
    }

    /// [`Self::expanded_call`], kept under `key` where there is one.
    fn expanded_and_kept(
        &mut self,
        call: &Function,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
        key: Option<ExpansionKey>,
    ) -> Result<Expansion<'s, DB>, Error> {
        let Some(key) = key else { return self.expanded_call(call, helper, caller) };
        let left_before = core::mem::take(&mut self.left_reading);
        let expansion = self.expanded_call(call, helper, caller)?;
        let expression = match &expansion {
            Expansion::Expression(expression) => Some(expression.clone()),
            Expansion::Rows(_) => None,
        };
        let kept = KeptExpansion { expression, left_reading: self.left_reading };
        self.options.batch_cache().borrow_mut().expansions.keep(
            address(self.schema),
            address(helper),
            key,
            kept,
        );
        self.left_reading |= left_before;
        Ok(expansion)
    }

    /// What the expansion of `call`, made as `caller`, is kept by, `None` for
    /// a call reading a row and where the batch keeps nothing.
    fn expansion_key(
        &self,
        call: &Function,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Option<ExpansionKey> {
        if !self.options.batch_cache().borrow().holds(address(self.schema)) || !reads_no_row(call) {
            return None;
        }
        Some(ExpansionKey {
            call: call.clone(),
            caller: caller.map(ActionOwner::kept),
            expanding: self.expanding.iter().map(|function| address(*function)).collect(),
            keep_sets: self.keep_sets,
            context: self.options.expansion_context()?,
        })
    }

    /// [`Self::call`], expanded anew.
    fn expanded_call(
        &mut self,
        call: &Function,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Result<Expansion<'s, DB>, Error> {
        let name = &call.name;
        self.check_cycle(name, helper)?;
        if call.over.is_some()
            || call.filter.is_some()
            || call.null_treatment.is_some()
            || call.keep.is_some()
            || !call.within_group.is_empty()
            || !matches!(call.parameters, FunctionArguments::None)
        {
            return Err(refusal(
                name,
                "carries a clause only an aggregate or a window function takes",
            ));
        }
        if let Some(role) = caller {
            check_privileges(name, helper, role, self.lookup(), self.schema)?;
        }
        let returned = returned_type(name, helper, self.schema)?;
        check_volatility(name, helper)?;
        let mut arguments = Arguments::of(call, helper, self.schema)?;
        self.expand_arguments(&mut arguments, caller)?;
        let mut body = match body_shape(name, helper, self.schema)? {
            BodyShape::Expression(body) => body.into_owned(),
            BodyShape::Rows(query) => {
                match self.selected_outputs(name, helper, caller, &query)? {
                    Some(body) => body,
                    None => {
                        return self
                            .rows(name, helper, caller, &arguments, query, Answer::Value(returned))
                            .map(Expansion::Rows);
                    }
                }
            }
        };
        check_session_reads(self.enclosing(helper), &body, self.schema)?;
        check_groups_no_rows(name, helper, &body, self.schema)?;
        self.check_immutable(helper, &body)?;
        let runs_as = self.runs_as(name, helper, caller)?;
        self.qualify_calls(name, helper, runs_as, &mut body)?;
        let parameters = Parameters::of_expression(&body, helper, self.schema, arguments.len())?;
        parameters.check_references(name, &body)?;
        // PostgreSQL checks `SELECT` on every relation a statement names
        // before running any branch of it.
        (!names_relation(&body))
            .then(|| {
                let role = (runs_as, Lookup::of_body(helper));
                self.fold_decided(&mut body, &parameters, &arguments, role)
            })
            .transpose()?;
        // The query a `SECURITY DEFINER` body runs, read as a body reading
        // relations where its expansion leaves such a call as written.
        let query = (helper.security_mode() == FunctionSecurity::Definer)
            .then(|| Box::new(select_of(body.clone())));
        body = arguments.null_on_null(helper, body, Bound::reference);
        body = cast_to(body, returned, self.schema);
        let parameters = Parameters::of_expression(&body, helper, self.schema, arguments.len())?;
        arguments.bind(name, &mut body, &parameters, self.options)?;

        let left_before = core::mem::take(&mut self.left_reading);
        self.expanding.push(helper);
        let expanded = self.expand(&mut body, runs_as);
        self.expanding.pop();
        expanded?;
        if let Some(query) = query.filter(|_| self.left_reading) {
            self.left_reading = left_before;
            return self
                .rows(name, helper, caller, &arguments, query, Answer::Value(returned))
                .map(Expansion::Rows);
        }
        self.left_reading |= left_before;
        // `cast_to` left the body a `CAST(... AS ...)`, one operand of
        // whatever surrounds the call.
        Ok(Expansion::Expression(body))
    }

    /// How PostgreSQL finds a name the expression being expanded writes.
    fn lookup(&self) -> Lookup {
        self.expanding
            .last()
            .map_or_else(|| Lookup::of_context(self.options), |body| Lookup::of_body(*body))
    }

    /// The role a call to `helper`, named `name` and made as `caller`, runs
    /// its body as, the owner of a `SECURITY DEFINER` function and the caller
    /// of any other.
    fn runs_as(
        &self,
        name: &ObjectName,
        helper: &DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Result<Option<ActionOwner<'s, DB>>, Error> {
        match caller {
            Some(_) if helper.security_mode() == FunctionSecurity::Definer => {
                owner(name, helper, self.schema).map(|owner| Some(ActionOwner::Declared(owner)))
            }
            _ => Ok(caller),
        }
    }

    /// Writes each condition `body`, a body naming no relation whose
    /// references to its parameters `parameters` holds, called with
    /// `arguments` and running as `role`, decides as its value and drops the
    /// branches it rules out, checking that `role` may make every call those
    /// branches make.
    fn fold_decided(
        &self,
        body: &mut Expr,
        parameters: &Parameters,
        arguments: &Arguments<'s, DB>,
        role: (Option<ActionOwner<'s, DB>>, Lookup),
    ) -> Result<(), Error> {
        let (positions, mut written) = arguments.stand_in(body, parameters, self.schema);
        let values: Vec<&Expr> =
            positions.into_iter().map(|position| &arguments.bound[position].value).collect();
        fold_stood_in(body, &values, &mut written, role, self.schema, self.options)
    }

    /// What `query`, the body of `helper` called as `name` by `caller`,
    /// computes where it selects one expression from the row a `plpgsql`
    /// function returning no set hands its `FROM` when passed no argument,
    /// as `SELECT id FROM authz.acting_installation()`. Each column of the
    /// row is replaced by what the output parameter of that name holds when
    /// the function returns, on every request the deployment admits, as
    /// `FunctionLike::returned_values` reads it, cast to the parameter's type
    /// as PL/pgSQL converts what it assigns.
    ///
    /// `None` leaves the body to [`Self::rows`] where it has another shape,
    /// where the call reaches a function in another language or returning a
    /// set, where the projection names anything but the row's columns or
    /// holds a subquery, where the function resolves names on a `search_path`
    /// other than `helper`'s, which reads the outputs, and where no deployment
    /// is configured.
    ///
    /// # Errors
    ///
    /// Refuses a function the role `helper` runs as may not call, a
    /// `VOLATILE` one, one whose outputs `returned_values` does not read, a
    /// selected output holding no one expression, and an output reading the
    /// session where its value in place of the call differs, as
    /// [`check_session_reads`] and [`Self::check_immutable`] refuse it.
    fn selected_outputs(
        &self,
        name: &ObjectName,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
        query: &Query,
    ) -> Result<Option<Expr>, Error> {
        let Some((selected, written, alias)) = output_selection(query) else { return Ok(None) };
        let runs_as = self.runs_as(name, helper, caller)?;
        let resolved = match written.0.as_slice() {
            [ObjectNamePart::Identifier(unqualified)] => {
                let reached = helper.unqualified_names(self.schema)?;
                qualified(name, &reached, unqualified, looked_up_as(helper, runs_as), self.schema)?
            }
            _ => None,
        };
        let validator_name = resolved.as_ref().unwrap_or(written);
        let validator = declared_helper(
            &crate::impls::function_helpers::relation_function(validator_name, &[]),
            self.schema,
            self.options,
        )?
        .filter(|function| {
            function.stored_language().as_deref() == Some("plpgsql") && !function.returns_set()
        });
        let (Some(validator), Some(deployment)) = (validator, self.options.get_deployment()) else {
            return Ok(None);
        };
        if let Some(path) = validator.search_path(self.schema)?
            && helper.search_path(self.schema)?.as_ref() != Some(&path)
        {
            return Ok(None);
        }
        let Some(row_name) = alias.map(|alias| &alias.name).or_else(|| last_ident(written)) else {
            return Ok(None);
        };
        if let Some(role) = runs_as {
            check_privileges(
                validator_name,
                validator,
                role,
                Lookup::of_body(helper),
                self.schema,
            )?;
        }
        check_volatility(validator_name, validator)?;
        let returned = returned_values(validator, self.schema, deployment, self.options);
        let returned = returned.as_ref().as_ref().map_err(|error| {
            refusal(
                name,
                &format!(
                    "selects what {validator_name} returns, whose outputs are not read: {error}"
                ),
            )
        })?;
        let Some(outputs) = returned
            .iter()
            .map(|value| {
                output_type(validator, self.schema, value.name()).map(|declared| (value, declared))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let mut body = selected.clone();
        let mut substitution = OutputSubstitution {
            row_name,
            outputs: &outputs,
            selected: vec![false; outputs.len()],
            schema: self.schema,
        };
        match walk_mut(&mut body, &mut substitution) {
            ControlFlow::Continue(()) => {}
            ControlFlow::Break(None) => return Ok(None),
            ControlFlow::Break(Some(output)) => {
                return Err(refusal(
                    name,
                    &format!(
                        "selects the output {output} of {validator_name}, which holds what several \
                         assignments or a write other than an assignment give it"
                    ),
                ));
            }
        }
        let held = outputs
            .iter()
            .zip(substitution.selected)
            .filter_map(|((value, _), selected)| value.expression().filter(|_| selected));
        for held in held {
            check_session_reads(self.enclosing(validator), held, self.schema)?;
            self.check_immutable(validator, held)?;
        }
        Ok(Some(body))
    }

    /// `FROM name(arguments)`, a call to the set-returning `helper` made as
    /// `caller`, as the query answering its rows under `columns`.
    fn set(
        &mut self,
        name: &ObjectName,
        arguments: &[FunctionArg],
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
        columns: Vec<(Ident, &'s DB::DataType)>,
    ) -> Result<RowsCall<'s, DB>, Error> {
        self.check_cycle(name, helper)?;
        if let Some(role) = caller {
            check_privileges(name, helper, role, self.lookup(), self.schema)?;
        }
        check_volatility(name, helper)?;
        let mut arguments = Arguments::of_list(name, arguments, helper, self.schema)?;
        self.expand_arguments(&mut arguments, caller)?;
        let query = body_query(name, helper, self.schema)?;
        self.rows(name, helper, caller, &arguments, query, Answer::Rows(columns))
    }

    /// Refuses a call to `helper` made in its own body, directly or through
    /// the bodies it is expanded into.
    fn check_cycle(&self, name: &ObjectName, helper: &DB::Function) -> Result<(), Error> {
        let translating = self.options.inlined_body().map(InlinedBody::chain);
        if self
            .expanding
            .iter()
            .copied()
            .chain(translating.into_iter().flatten())
            .any(|seen| core::ptr::eq(seen, helper))
        {
            return Err(refusal(name, "calls itself, directly or through other functions"));
        }
        Ok(())
    }

    /// Expands the calls `arguments` make. The arguments are the caller's
    /// expressions, so their own calls run as the caller, before binding
    /// carries them into a body that may run as its owner.
    fn expand_arguments(
        &mut self,
        arguments: &mut Arguments<'s, DB>,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Result<(), Error> {
        for argument in &mut arguments.bound {
            self.expand(&mut argument.written, caller)?;
            argument.value = parameter_value(&argument.written, argument.data_type, self.schema);
        }
        Ok(())
    }

    /// The functions whose bodies a call to `helper` is expanded into, and
    /// `helper` itself.
    fn enclosing<'e>(&'e self, helper: &'e DB::Function) -> impl Iterator<Item = &'e DB::Function> {
        let translating = self.options.inlined_body().map(InlinedBody::chain);
        translating.into_iter().flatten().chain(self.expanding.iter().copied()).chain([helper])
    }

    /// Refuses a body reading the session where it is, or is expanded into,
    /// the body of an `IMMUTABLE` function: PostgreSQL may fold such a call
    /// to the value it has when a statement is planned and keep it while the
    /// session changes. The arguments bound later are the caller's and stay
    /// out of the test.
    fn check_immutable<N: Walk>(&self, helper: &DB::Function, body: &N) -> Result<(), Error> {
        if session_reads(body).is_empty() {
            return Ok(());
        }
        let immutable = self
            .enclosing(helper)
            .find(|function| function.volatility() == FunctionBehavior::Immutable);
        match immutable {
            Some(immutable) => {
                Err(catalog_refusal(
                    self.schema,
                    immutable,
                    "is IMMUTABLE yet reads the session, so PostgreSQL may fold the call to the \
                     value it has when a statement is planned and keep it while the session \
                     changes",
                ))
            }
            None => Ok(()),
        }
    }

    /// `call` to `helper`, whose body `query` reads relations, made as
    /// `caller` with `arguments`, as the query that answers it, one value or
    /// the rows of a set as `answer` says.
    ///
    /// The arguments are evaluated once, in the caller's scope, as the one
    /// row of a `WITH` query the body reads its parameters from, so a name in
    /// an argument never resolves to a relation of the body.
    fn rows(
        &self,
        name: &ObjectName,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
        arguments: &Arguments<'s, DB>,
        query: Box<Query>,
        answer: Answer<'s, DB>,
    ) -> Result<RowsCall<'s, DB>, Error> {
        if !self.options.allows_subqueries() {
            return Err(refusal(
                name,
                "reads relations and is called where SQLite takes no subquery to read them",
            ));
        }
        let mut statement = Statement::Query(query);
        check_session_reads(self.enclosing(helper), &statement, self.schema)?;
        self.check_immutable(helper, &statement)?;
        self.qualify_calls(name, helper, self.runs_as(name, helper, caller)?, &mut statement)?;
        // A helper function evaluates each argument once per call, as
        // PostgreSQL does, and a body written in place reads it where it reads
        // the parameter. SQLite evaluates a call reading no column of the
        // calling row once for the whole statement.
        let hosted = matches!(answer, Answer::Value(_)) || is_called_in_from(helper);
        let correlated =
            arguments.bound.iter().any(|bound| reads_a_column_in_place(&bound.written));
        if let Some(bound) = arguments.bound.iter().find(|bound| {
            !is_atomic(&bound.written) && !is_replayable(&bound.written, self.options)
        }) {
            if !hosted {
                return Err(refusal(
                    name,
                    &format!(
                        "reads relations and is passed {}, which may answer differently on each \
                         evaluation where PostgreSQL evaluates it once. Pass a column or a literal",
                        bound.written
                    ),
                ));
            }
            if !correlated {
                return Err(refusal(
                    name,
                    &format!(
                        "reads relations and is passed {}, which SQLite evaluates once for the \
                         whole statement where PostgreSQL evaluates it on each row. Pass an \
                         argument reading a column of the row",
                        bound.written
                    ),
                ));
            }
        }
        // An invoker body runs as its caller, which reads past the acting
        // role's grants where the call is translated in a body running as its
        // owner.
        let owner = match helper.security_mode() {
            FunctionSecurity::Definer => {
                Some(ActionOwner::Declared(owner(name, helper, self.schema)?))
            }
            FunctionSecurity::Invoker => self.options.running_as(),
        };
        let reader = owner.or(caller);
        if let Some(reader) = reader {
            check_reads_relations(name, &statement, reader, self.schema, self.options)?;
        }
        let depth = self.expanding.len()
            + self.options.inlined_body().map_or(0, |body| body.chain().count());
        let relation = Ident::new(format!("{ARGUMENTS}_{depth}"));
        let parameters = self.body_parameters(name, helper, reader, &statement, arguments.len())?;
        let _: ControlFlow<()> = walk_expressions_mut(&mut statement, |expr| {
            if let Some(position) = parameters.position(expr) {
                *expr = argument_column(&relation, position);
            }
            ControlFlow::Continue(())
        });
        let Statement::Query(mut query) = statement else {
            unreachable!("the body stays one query")
        };
        let reference = |position, _: &Bound<'_, DB>| argument_column(&relation, position);
        let answered = match answer {
            Answer::Value(returned) => {
                let projection = arguments.null_on_null(helper, Expr::Subquery(query), reference);
                Answered::Value(cast_to(projection, returned, self.schema))
            }
            Answer::Rows(columns) => {
                if !arguments.bound.is_empty() {
                    join_arguments(name, &mut query, &relation)?;
                }
                Answered::Rows {
                    rows: Ident::new(format!("{ROWS}_{depth}")),
                    body: query,
                    columns,
                    any_null: arguments.any_null(helper, reference),
                }
            }
        };
        Ok(RowsCall {
            helper,
            owner,
            relation,
            arguments: arguments
                .bound
                .iter()
                .map(|bound| (bound.value.clone(), bound.data_type.clone()))
                .collect(),
            answered,
        })
    }

    /// The references `statement`, the body of `helper`, makes to its
    /// `count` parameters, refusing a column `reader` lacks `SELECT` on.
    fn body_parameters(
        &self,
        name: &ObjectName,
        helper: &'s DB::Function,
        reader: Option<ActionOwner<'s, DB>>,
        statement: &Statement,
        count: usize,
    ) -> Result<Parameters, Error> {
        let scope = ExpressionScope::FunctionBody(helper);
        let context = ExpressionContext::for_statement(
            statement,
            &scope,
            self.schema,
            IdentifierCase::AsWritten,
        )?;
        Parameters::resolve(statement, count, |expr| {
            // A relation's column copying a parameter, recursively too,
            // reaches a FROM item.
            Ok(match (context.reference(expr)?, reader) {
                (Some((ColumnDefinition::Parameter { function, ordinal }, binding)), _)
                    if core::ptr::eq(function, helper) && binding.entry().is_none() =>
                {
                    Some(ordinal)
                }
                (
                    Some((ColumnDefinition::Base { table, column, .. }, _)),
                    Some(ActionOwner::Declared(reader)),
                ) if !table.privileges(reader, self.schema)?.select.on_column(column) => {
                    return Err(denial(
                        name,
                        &format!(
                            "reads {}.{} as {}, which lacks SELECT on it, so PostgreSQL raises \
                             where its translation would answer",
                            table.table_name(),
                            column.column_name(),
                            reader.name()
                        ),
                        format!("permission denied for table {}", table.stored_table_name()),
                    ));
                }
                _ => None,
            })
        })
    }

    /// What `call` to `helper`, nested in the expression being expanded and
    /// made as `caller`, is written as, `None` leaving it as written.
    ///
    /// A body reading relations is the PostgreSQL query it runs where the
    /// expression is only checked. Where the expression is translated, the
    /// call stays as written for the translation to reach, which translates
    /// it as the role translating the expression, and is recorded in
    /// `left_reading` for [`Self::call`] to read the `SECURITY DEFINER` body
    /// holding it as a body reading relations, translated as its owner.
    fn place(
        &mut self,
        call: &Function,
        helper: &'s DB::Function,
        caller: Option<ActionOwner<'s, DB>>,
    ) -> Result<Option<Expr>, Error> {
        if self.keep_sets {
            return Ok(Some(match self.call(call, helper, caller)? {
                Expansion::Expression(expanded) => expanded,
                Expansion::Rows(rows) => {
                    Expr::Subquery(Box::new(rows.into_query(false, self.schema)))
                }
            }));
        }
        let expanded = self.expression(call, helper, caller)?;
        self.left_reading |= expanded.is_none();
        Ok(expanded)
    }

    /// Expands every call `body` makes to a declared function, running as
    /// `role`.
    fn expand(&mut self, body: &mut Expr, role: Option<ActionOwner<'s, DB>>) -> Result<(), Error> {
        let (schema, keep_sets) = (self.schema, self.keep_sets);
        rewrite_calls_in_scope(body, schema, self.options, |call, options| {
            let Some(helper) = declared_helper(call, schema, options)?
                .filter(|helper| written_in_sql(*helper) && !(keep_sets && helper.returns_set()))
            else {
                return Ok(None);
            };
            let mut inliner = Inliner {
                schema,
                options,
                expanding: self.expanding.clone(),
                keep_sets,
                left_reading: false,
            };
            let placed = inliner.place(call, helper, role)?;
            self.left_reading |= inliner.left_reading;
            Ok(placed)
        })
    }

    /// Qualifies each unqualified call `body` makes that the function's own
    /// `search_path` resolves to a declared function, so that expanding it
    /// reaches what PostgreSQL reaches. A call resolving to a builtin, or to
    /// nothing the schema holds, stays as written. PostgreSQL looks a name of
    /// a body read as it runs up past the schemas `role`, which runs it, lacks
    /// `USAGE` on.
    fn qualify_calls<N: WalkMut>(
        &self,
        name: &ObjectName,
        helper: &DB::Function,
        role: Option<ActionOwner<'s, DB>>,
        body: &mut N,
    ) -> Result<(), Error> {
        let reached = helper.unqualified_names(self.schema)?;
        let role = looked_up_as(helper, role);
        let flow = walk_expressions_mut(body, |expr| {
            let Expr::Function(call) = expr else { return ControlFlow::Continue(()) };
            let [ObjectNamePart::Identifier(written)] = call.name.0.as_slice() else {
                return ControlFlow::Continue(());
            };
            match qualified(name, &reached, written, role, self.schema) {
                Ok(Some(qualified)) => call.name = qualified,
                Ok(None) => {}
                Err(error) => return ControlFlow::Break(error),
            }
            ControlFlow::Continue(())
        });
        match flow {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(error) => Err(error),
        }
    }
}

/// The role whose `USAGE` decides what an unqualified name in the body of
/// `helper`, run as `role`, reaches, `None` for a body bound when it was
/// created.
fn looked_up_as<'s, DB: sql_traits::traits::DatabaseLike>(
    helper: &DB::Function,
    role: Option<ActionOwner<'s, DB>>,
) -> Option<&'s Role<DB>> {
    role.and_then(ActionOwner::declared).filter(|_| Lookup::of_body(helper) == Lookup::AsRun)
}

/// The name `written`, an unqualified call in the body of the function
/// called as `name`, qualified by the schema of the declared function the
/// function's own `search_path` resolves it to, `reached` holding what that
/// path resolves each unqualified name of the body to. Where `role` is given,
/// the path skips the schemas it lacks `USAGE` on. `None` for a call resolving
/// to a builtin, or to nothing the schema holds.
///
/// # Errors
///
/// Refuses a name the path resolves to functions of several schemas, or to
/// ones of schemas `role` lacks `USAGE` on alone.
fn qualified<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    reached: &[UnqualifiedName<'_, DB>],
    written: &Ident,
    role: Option<&Role<DB>>,
    schema: &DB,
) -> Result<Option<ObjectName>, Error> {
    let case = IdentifierCase::AsWritten;
    let written_form = case.compared_form(&written.value, written.quote_style.is_some());
    let functions = reached.iter().find_map(|unqualified| {
        match unqualified {
            UnqualifiedName::Function { name: target, functions }
                if case.compared_form(target.name(), target.name_is_quoted()) == written_form =>
            {
                Some(functions)
            }
            _ => None,
        }
    });
    let Some(functions) = functions else { return Ok(None) };
    if functions.iter().any(|function| in_pg_catalog(*function)) {
        return Ok(None);
    }
    if functions.is_empty() {
        return Ok(None);
    }
    let mut schemas = functions.iter().map(|function| function.target_name()).filter(|target| {
        role.zip(target.schema().and_then(|namespace| schema.schema(namespace)))
            .is_none_or(|(role, namespace)| namespace.has_usage(role, schema))
    });
    let Some(first) = schemas.next() else {
        return Err(refusal(
            name,
            &format!(
                "calls {written}, which PostgreSQL finds in no schema {} holds USAGE on",
                role.map_or("the caller", sql_traits::traits::RoleLike::name)
            ),
        ));
    };
    let Some(namespace) = first.schema() else { return Ok(None) };
    if schemas.any(|other| other.schema() != Some(namespace)) {
        return Err(refusal(
            name,
            &format!("calls {written}, which its search_path resolves to several schemas"),
        ));
    }
    let mut namespace = Ident::new(namespace);
    if first.schema_is_quoted() {
        namespace.quote_style = Some('"');
    }
    Ok(Some(ObjectName(vec![
        ObjectNamePart::Identifier(namespace),
        ObjectNamePart::Identifier(written.clone()),
    ])))
}

/// The expression `query` selects from the one row a call passing no
/// argument hands its `FROM`, as `SELECT <expression> FROM <function>()
/// [<alias>]`, beside the call's name and alias, which names no column.
fn output_selection(query: &Query) -> Option<(&Expr, &ObjectName, Option<&TableAlias>)> {
    let Query { with: None, body, order_by: None, limit_clause: None, fetch: None, .. } = query
    else {
        return None;
    };
    let SetExpr::Select(select) = body.as_ref() else { return None };
    let (
        [
            SelectItem::UnnamedExpr(expression)
            | SelectItem::ExprWithAlias { expr: expression, .. },
        ],
        [from],
    ) = (select.projection.as_slice(), select.from.as_slice())
    else {
        return None;
    };
    let TableFactor::Table {
        name,
        alias,
        args: Some(TableFunctionArgs { args, settings: None }),
        with_hints,
        version: None,
        with_ordinality: false,
        partitions,
        json_path: None,
        sample: None,
        index_directives,
        inheritance: None,
    } = &from.relation
    else {
        return None;
    };
    (args.is_empty()
        && with_hints.is_empty()
        && partitions.is_empty()
        && index_directives.is_empty()
        && from.joins.is_empty()
        && alias.as_ref().is_none_or(|alias| alias.columns.is_empty())
        && selects_one_row(select))
    .then_some((expression, name, alias.as_ref()))
}

/// Whether `select` keeps every row of its `FROM` once, without filtering,
/// grouping or windowing them.
fn selects_one_row(select: &Select) -> bool {
    select.distinct.is_none()
        && select.top.is_none()
        && select.into.is_none()
        && select.selection.is_none()
        && select.prewhere.is_none()
        && matches!(&select.group_by, GroupByExpr::Expressions(grouped, modifiers)
            if grouped.is_empty() && modifiers.is_empty())
        && select.having.is_none()
        && select.qualify.is_none()
        && select.named_window.is_empty()
}

/// The declared type of the output parameter of `function` PostgreSQL
/// stores as `stored`.
fn output_type<'f, DB: sql_traits::traits::DatabaseLike>(
    function: &'f DB::Function,
    schema: &'f DB,
    stored: &str,
) -> Option<&'f DB::DataType> {
    function
        .argument_modes()
        .zip(function.argument_names(schema).zip(function.argument_types(schema)))
        .find_map(|(mode, (written, data_type))| {
            let written = written?;
            (matches!(mode, ArgMode::Out | ArgMode::InOut)
                && identifiers_match(stored, true, written.name(), written.name_is_quoted()))
            .then_some(data_type)
        })
}

/// Replaces each column of the row a call hands its `FROM`, bare or
/// qualified by `row_name`, with what the output parameter of that name
/// holds, cast to the parameter's type, marking in `selected` the outputs
/// replaced. Breaks with `None` on a subquery, which resolves names in a
/// scope of its own, and on a name no output answers, and with the output's
/// name where it holds no one expression.
struct OutputSubstitution<'o, DB: sql_traits::traits::DatabaseLike> {
    row_name: &'o Ident,
    outputs: &'o [(&'o ReturnedValue, &'o DB::DataType)],
    selected: Vec<bool>,
    schema: &'o DB,
}

impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for OutputSubstitution<'_, DB> {
    type Break = Option<String>;

    fn pre_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Self::Break> {
        ControlFlow::Break(None)
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        let column = match expr {
            Expr::Identifier(column) => column,
            Expr::CompoundIdentifier(parts) => {
                match parts.as_slice() {
                    [relation, column] if same_identifier(relation, self.row_name) => column,
                    _ => return ControlFlow::Break(None),
                }
            }
            _ => return ControlFlow::Continue(()),
        };
        let quoted = column.quote_style.is_some();
        let Some(position) = self
            .outputs
            .iter()
            .position(|(value, _)| identifiers_match(value.name(), true, &column.value, quoted))
        else {
            return ControlFlow::Break(None);
        };
        let (value, declared) = self.outputs[position];
        let held = match value.output() {
            ReturnedOutput::Expression(held) => held.as_ref().clone(),
            ReturnedOutput::Null => Expr::value(Value::Null),
            ReturnedOutput::Several | ReturnedOutput::Unread => {
                return ControlFlow::Break(Some(value.name().to_owned()));
            }
        };
        self.selected[position] = true;
        *expr = cast_to(held, declared, self.schema);
        ControlFlow::Continue(())
    }
}

/// When PostgreSQL finds what a call names, which is when it checks `USAGE`
/// on the schema holding it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// As the call runs, in a statement and in a body written as a string.
    AsRun,
    /// As the expression holding the call is declared, in a policy, a
    /// default, a check, a view and a body bound when it is created. Its role
    /// checks `EXECUTE` alone.
    AsDeclared,
}

impl Lookup {
    /// For a call the body of `function` writes.
    fn of_body<F: FunctionLike>(function: &F) -> Self {
        if function.body_is_bound() { Self::AsDeclared } else { Self::AsRun }
    }

    /// For a call the expression `options` translates writes.
    pub(crate) fn of_context<DB: sql_traits::traits::DatabaseLike>(
        options: &TranslationContext<'_, DB>,
    ) -> Self {
        match options.inlined_body() {
            Some(body) => Self::of_body(body.function),
            None if options.is_stored_expression() => Self::AsDeclared,
            None => Self::AsRun,
        }
    }
}

/// Refuses a call the role the statement runs as may not make, since
/// PostgreSQL checks `EXECUTE` on the function before running it, and `USAGE`
/// on its schema where it looks the name up as `lookup` says. A translation
/// naming no acting role runs with every privilege.
///
/// # Errors
///
/// Refuses the call `name` to `helper` naming the privilege the role lacks,
/// and a call some of the roles served alone may make.
pub(crate) fn check_call_privileges<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    lookup: Lookup,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    role_arms::same_for_all(options, |options| {
        match calling_role(schema, options)? {
            Some(role) => check_privileges(name, helper, role, lookup, schema),
            None => Ok(()),
        }
    })
}

/// Refuses a call `role` may not make: PostgreSQL checks `EXECUTE` on the
/// function before running it, and `USAGE` on its schema where it looks the
/// name up as the call runs.
fn check_privileges<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    role: ActionOwner<'_, DB>,
    lookup: Lookup,
    schema: &DB,
) -> Result<(), Error> {
    let Some(role) = role.declared() else { return Ok(()) };
    let role_name = sql_traits::traits::RoleLike::name(role);
    let case = IdentifierCase::AsWritten;
    let target = helper.target_name();
    if lookup == Lookup::AsRun
        && let Some(namespace) = target.schema()
        && let Some(stored) = schema.schema(namespace)
        && !stored.has_usage(role, schema)
    {
        let reason = format!(
            "is called by {role_name}, which lacks USAGE on its schema, so PostgreSQL raises \
             where its translation in place of the call would not"
        );
        // An unqualified name is looked up past the schema.
        return Err(if name.0.len() == 1 {
            refusal(name, &reason)
        } else {
            let namespace = case.compared_form(namespace, target.schema_is_quoted());
            denial(name, &reason, format!("permission denied for schema {namespace}"))
        });
    }
    if !helper.can_execute(role, schema)? {
        let function = case.compared_form(target.name(), target.name_is_quoted());
        return Err(denial(
            name,
            &format!(
                "is called by {role_name}, which lacks EXECUTE on it, so PostgreSQL raises where \
                 its translation in place of the call would not"
            ),
            format!("permission denied for function {function}"),
        ));
    }
    Ok(())
}

/// The role the `SECURITY DEFINER` function `helper`, called as `name`, runs
/// as.
///
/// # Errors
///
/// Refuses a function whose owner the schema never declares.
pub(crate) fn owner<'s, DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    schema: &'s DB,
) -> Result<&'s Role<DB>, Error> {
    helper.owner(schema)?.and_then(|owner| schema.role(owner)).ok_or_else(|| {
        refusal(
            name,
            "is SECURITY DEFINER, so its body runs as its owner, and the schema never declares \
             that owner. Name it with ALTER FUNCTION ... OWNER TO a role the schema creates, or \
             call with_schema_owner_role with the role that runs the schema",
        )
    })
}

/// Whether a call to `helper`, named `name`, never raises whatever its
/// arguments, as sql-traits reads the call with each parameter bound to its
/// own `$n`. The body runs as the owner of a `SECURITY DEFINER` helper and
/// as any acting role of the deployment otherwise, each table it reads
/// needing that role's `SELECT` and policies that never raise. A failed
/// lookup answers `false`. The answer is kept in the batch cache against
/// `schema`, since every call to `helper` written as `name` reads the same.
pub(crate) fn never_raises<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> bool {
    let (schema_address, helper_address) = (address(schema), address(helper));
    if let Some(kept) =
        options.batch_cache().borrow().never_raises.of(schema_address, helper_address, name)
    {
        return kept;
    }
    let answer = reads_never_raising(name, helper, schema, options);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(schema_address) {
        cache.never_raises.keep(schema_address, helper_address, name, answer);
    }
    answer
}

/// Whether a call to `helper` written as `name` never raises, as
/// [`never_raises`] answers it without the batch cache.
fn reads_never_raising<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> bool {
    let inputs = helper.argument_modes().filter(|mode| !matches!(mode, ArgMode::Out)).count();
    let parameters = (1..=inputs).map(|position| format!("${position}")).collect::<Vec<_>>();
    let Ok(call) = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(&format!("{name}({})", parameters.join(", ")))
        .and_then(|mut parser| parser.parse_expr())
    else {
        return false;
    };
    let scope = ExpressionScope::FunctionBody(helper);
    let deployment = options.get_deployment().map(Assumption::Deployment);
    ExpressionContext::for_expression(&call, &scope, schema, IdentifierCase::AsWritten)
        .and_then(|context| context.truth_under(&call, deployment.as_slice()))
        .is_ok_and(|truth| truth.raising == Raising::Never)
}

/// The prefix of the `WITH` query holding the arguments of a call to a body
/// reading relations, suffixed by how deeply the call is nested in others.
const ARGUMENTS: &str = "pg2sqlite_arguments";

/// The prefix of the `WITH` query holding the rows of a call to a function
/// returning a set, suffixed as [`ARGUMENTS`] is.
const ROWS: &str = "pg2sqlite_rows";

/// The column of `relation` holding the argument at `position`.
fn argument_column(relation: &Ident, position: usize) -> Expr {
    Expr::CompoundIdentifier(vec![
        relation.clone(),
        Ident::new(format!("argument_{}", position + 1)),
    ])
}

/// The query reading the `columns` of the rows a call to `helper` with
/// `arguments` answers, each under the name at its position in `names` or
/// its own past the end of `names`, from the helper function whose body is
/// `body`, recorded in `options` under a name derived from `helper`'s.
///
/// The body reads the argument at position `k`, from one, as `?k`. A function
/// taking arguments declares its columns and parameters under reserved names
/// and is read through a derived table naming its columns, since SQLite
/// resolves a call's arguments with the function's own columns and the
/// aliases of the select holding the call in scope.
pub(crate) fn helper_call<DB: sql_traits::traits::DatabaseLike>(
    helper: &DB::Function,
    columns: &[Ident],
    names: &[Ident],
    arguments: Vec<Expr>,
    body: Query,
    options: &TranslationContext<'_, DB>,
) -> Query {
    let mut stem: String =
        helper
            .target_name()
            .name()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() { character.to_ascii_lowercase() } else { '_' }
            })
            .collect();
    if stem.starts_with(|character: char| character.is_ascii_digit()) {
        stem.insert(0, '_');
    }
    let passes_arguments = !arguments.is_empty();
    let parameters =
        (1..=arguments.len()).map(|position| format!("pg2sqlite_argument_{position}")).collect();
    let declared: Vec<Ident> = if passes_arguments {
        (1..=columns.len())
            .map(|position| Ident::new(format!("pg2sqlite_column_{position}")))
            .collect()
    } else {
        columns.to_vec()
    };
    let function = options.record_helper_function(
        &stem,
        parameters,
        declared.iter().map(|column| column.value.clone()).collect(),
        body,
    );
    let mut relation = table_function_factor(&function, arguments, None, false);
    if passes_arguments {
        let projection = declared
            .iter()
            .map(|column| SelectItem::UnnamedExpr(Expr::Identifier(column.clone())))
            .collect();
        relation = TableFactor::Derived {
            lateral: false,
            subquery: Box::new(make_query(
                None,
                SetExpr::Select(Box::new(make_simple_select(
                    projection,
                    from_relation(relation),
                    None,
                ))),
            )),
            alias: None,
            sample: None,
        };
    }
    under_names(relation, &declared, columns, names)
}

/// The query reading `columns`, each under the name at its position in
/// `names` or its own past the end of `names`, of the rows `body` answers,
/// which the `WITH` item `shared` keeps for it holds.
pub(crate) fn shared_call(
    shared: &SharedSets,
    columns: &[Ident],
    names: &[Ident],
    body: Query,
) -> Query {
    let relation = plain_table_factor(ObjectName::from(vec![shared.item(columns, body)]));
    under_names(relation, columns, columns, names)
}

/// The query reading the `declared` columns of `relation`, each under the name
/// at its position in `names`, or in `columns` past the end of `names`.
fn under_names(
    relation: TableFactor,
    declared: &[Ident],
    columns: &[Ident],
    names: &[Ident],
) -> Query {
    let projection =
        declared.iter().zip(columns).enumerate().map(|(position, (declared, column))| {
            let expr = Expr::Identifier(declared.clone());
            match names.get(position).unwrap_or(column) {
                alias if alias == declared => SelectItem::UnnamedExpr(expr),
                alias => SelectItem::ExprWithAlias { expr, alias: alias.clone() },
            }
        });
    make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            projection.collect(),
            from_relation(relation),
            None,
        ))),
    )
}

/// What a call to a function whose body reads relations answers.
enum Answer<'s, DB: DatabaseLike> {
    /// One value of the declared return type.
    Value(&'s DB::DataType),
    /// The rows of a set, each column under the name the caller reads it
    /// by, with its declared type.
    Rows(Vec<(Ident, &'s DB::DataType)>),
}

/// The body of a call to a function reading relations, reading each
/// parameter from the `WITH` query holding the arguments.
enum Answered<'s, DB: DatabaseLike> {
    /// The body as the declared return type.
    Value(Expr),
    /// The body as the `WITH` query `rows` over `columns`, each select of it
    /// reading a parameter joining the arguments.
    Rows {
        rows: Ident,
        body: Box<Query>,
        columns: Vec<(Ident, &'s DB::DataType)>,
        /// Whether an argument is `NULL`, for a `STRICT` function, which
        /// then returns no row without running its body.
        any_null: Option<Expr>,
    },
}

/// A call to a function whose body reads relations, bound to its
/// arguments.
struct RowsCall<'s, DB: sql_traits::traits::DatabaseLike> {
    helper: &'s DB::Function,
    /// The role the body runs as where that is not the acting role, a
    /// `SECURITY DEFINER` function's owner, or for an invoker one the owner
    /// the code calling it runs as.
    owner: Option<ActionOwner<'s, DB>>,
    /// The `WITH` query holding the arguments.
    relation: Ident,
    /// Each argument as its parameter's type, with that type.
    arguments: Vec<(Expr, DB::DataType)>,
    answered: Answered<'s, DB>,
}

/// `name [(columns)] AS (query)`.
fn cte(name: Ident, columns: Vec<TableAliasColumnDef>, query: Query) -> Cte {
    Cte {
        alias: TableAlias { explicit: false, name, columns, at: None },
        query: Box::new(query),
        from: None,
        materialized: None,
        closing_paren_token: AttachedToken::empty(),
    }
}

impl<DB: sql_traits::traits::DatabaseLike> RowsCall<'_, DB> {
    /// The query answering the call, each argument `NULL` of its type when
    /// `placeholder`: `WITH <relation> AS (SELECT <arguments>) SELECT <value>
    /// FROM <relation>` for one value, and for a set `WITH <relation> AS
    /// (SELECT <arguments>), <rows> (<columns>) AS (<body>) SELECT <columns>
    /// FROM <rows>`, each column cast to its declared type.
    fn into_query(self, placeholder: bool, schema: &DB) -> Query {
        let mut ctes = Vec::new();
        let mut from = Vec::new();
        if !self.arguments.is_empty() {
            ctes.push(cte(
                self.relation.clone(),
                Vec::new(),
                arguments_row(self.arguments(placeholder, schema)),
            ));
            from = from_relation(plain_table_factor(ObjectName::from(vec![self.relation])));
        }
        let mut query = match self.answered {
            Answered::Value(projection) => single_expr_query(projection, from, None),
            Answered::Rows { rows, body, columns, any_null } => {
                let projection = columns
                    .iter()
                    .map(|(column, data_type)| {
                        SelectItem::ExprWithAlias {
                            expr: Expr::Cast {
                                kind: CastKind::Cast,
                                expr: Box::new(Expr::CompoundIdentifier(vec![
                                    rows.clone(),
                                    column.clone(),
                                ])),
                                data_type: data_type.spelled(schema).into_owned(),
                                format: None,
                            },
                            alias: column.clone(),
                        }
                    })
                    .collect();
                let names = columns
                    .into_iter()
                    .map(|(name, _)| TableAliasColumnDef { name, data_type: None })
                    .collect();
                ctes.push(cte(rows.clone(), names, *body));
                // The arguments stay in the FROM list only to be tested.
                let selection = any_null.map(|any_null| {
                    Expr::UnaryOp {
                        op: UnaryOperator::Not,
                        expr: Box::new(Expr::Nested(Box::new(any_null))),
                    }
                });
                if selection.is_none() {
                    from.clear();
                }
                from.extend(from_relation(plain_table_factor(ObjectName::from(vec![rows]))));
                make_query(
                    None,
                    SetExpr::Select(Box::new(make_simple_select(projection, from, selection))),
                )
            }
        };
        if !ctes.is_empty() {
            query.with = Some(With {
                with_token: AttachedToken::empty(),
                recursive: false,
                cte_tables: ctes,
            });
        }
        query
    }

    /// The arguments, each `NULL` of its type when `placeholder`.
    fn arguments<'a>(
        &'a self,
        placeholder: bool,
        schema: &'a DB,
    ) -> impl Iterator<Item = Expr> + 'a {
        self.arguments.iter().map(move |(value, data_type)| {
            if placeholder {
                Expr::Cast {
                    kind: CastKind::Cast,
                    expr: Box::new(Expr::Value(Value::Null.into())),
                    data_type: data_type.spelled(schema).into_owned(),
                    format: None,
                }
            } else {
                value.clone()
            }
        })
    }

    /// The SQLite query answering the call where `options` reaches it, through
    /// the helper function whose body answers it when `called`, as PostgreSQL
    /// calls a function it does not inline, and with the body written in
    /// place of the call otherwise.
    ///
    /// The body translates as the role it runs as, one other than the acting
    /// role reading the backing table of each table it names, and the arguments
    /// translate where the call stands. A called body reads the arguments as
    /// the parameters `?1..?n` and runs as a statement of its own, so a body
    /// reading the table the enclosing `INSERT` writes is written in place,
    /// which has SQLite copy the source before writing a row of it, as
    /// PostgreSQL reads the statement's snapshot. A guard judging the stored
    /// row holds a body taking no argument in its `WITH`.
    ///
    /// # Errors
    ///
    /// Refuses a body or arguments that do not translate, a body running as
    /// a role other than the acting one naming a table whose policies bind
    /// that role, and an argument that may answer differently on each
    /// evaluation passed to a body written in place.
    fn translate(
        self,
        called: bool,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Query, Error> {
        let helper = self.helper;
        let count = self.arguments.len();
        let changing = self
            .arguments
            .iter()
            .map(|(argument, _)| argument)
            .find(|argument| !is_atomic(argument) && !is_replayable(argument, options))
            .cloned();
        let arguments = (count > 0).then(|| self.arguments(false, schema).collect::<Vec<_>>());
        let columns = match &self.answered {
            Answered::Value(_) => vec![Ident::new(VALUE)],
            Answered::Rows { columns, .. } => {
                columns.iter().map(|(column, _)| column.clone()).collect()
            }
        };
        let (mut body, slot) = self.translate_body(schema, options, emit)?;
        let reads_the_written_table = options.reads_written(&body);
        // A `VOLATILE` body may answer differently at each call.
        if called
            && reads_the_written_table
            && count == 0
            && helper.volatility() != FunctionBehavior::Volatile
            && let Some(shared) = options.shared_sets()
        {
            return Ok(shared_call(shared, &columns, &[], body));
        }
        if !called || reads_the_written_table {
            if let Some(argument) = changing.filter(|_| called) {
                return Err(catalog_refusal(
                    schema,
                    helper,
                    &format!(
                        "reads the table the INSERT writes, so its body is written in place, and \
                         is passed {argument}, which may answer differently on each evaluation \
                         where PostgreSQL evaluates it once. Pass a column or a literal"
                    ),
                ));
            }
            if let (Some((index, mut cte)), Some(arguments)) = (slot, arguments) {
                *cte.query =
                    arguments_row(arguments).translate_with_warnings(schema, options, emit)?;
                body.with.get_or_insert_with(empty_with).cte_tables.insert(index, cte);
            }
            return Ok(body);
        }
        let mut passed = Vec::new();
        if let (Some((index, mut cte)), Some(arguments)) = (slot, arguments) {
            *cte.query = parameters_row(count);
            body.with.get_or_insert_with(empty_with).cte_tables.insert(index, cte);
            passed = arguments
                .iter()
                .map(|argument| argument.translate_with_warnings(schema, options, emit))
                .collect::<Result<_, _>>()?;
        }
        Ok(helper_call(helper, &columns, &[], passed, body, options))
    }

    /// The body translated as the role it runs as, with the `WITH` query
    /// holding the arguments taken out at its position, when the call passes
    /// any.
    fn translate_body(
        self,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<(Query, Option<(usize, Cte)>), Error> {
        let RowsCall { helper, owner, .. } = self;
        let relation = self.relation.clone();
        let passes = !self.arguments.is_empty();
        let frame = InlinedBody { function: helper, outer: options.inlined_body() };
        let body_options = options.with_inlined_body(&frame, owner);
        let mut translated =
            self.into_query(true, schema).translate_with_warnings(schema, &body_options, emit)?;
        let lost =
            || catalog_refusal(schema, helper, "has arguments its translation lost track of");
        // The arguments are the caller's, so they stay out of the body's
        // reads.
        let slot = if passes {
            let with = translated.with.as_mut().ok_or_else(lost)?;
            let index = with
                .cte_tables
                .iter()
                .position(|cte| cte.alias.name == relation)
                .ok_or_else(lost)?;
            Some((index, with.cte_tables.remove(index)))
        } else {
            None
        };
        if let Some(owner) = owner {
            read_backing_tables(helper, &mut translated, owner, schema, &body_options)?;
            super::create_view::read_refused_views(&mut translated, schema, &body_options)?;
        }
        Ok((translated, slot))
    }
}

/// The column a call answering one value reads it under.
const VALUE: &str = "value";

/// The one row of a helper function's parameters, `?k` under the name the
/// body reads the argument at position `k` by.
fn parameters_row(count: usize) -> Query {
    arguments_row(
        (1..=count).map(|position| Expr::Value(Value::Placeholder(format!("?{position}")).into())),
    )
}

/// The argument expressions under the names their helper body reads.
fn arguments_row(arguments: impl IntoIterator<Item = Expr>) -> Query {
    let projection = arguments
        .into_iter()
        .enumerate()
        .map(|(position, expr)| {
            SelectItem::ExprWithAlias {
                expr,
                alias: Ident::new(format!("argument_{}", position + 1)),
            }
        })
        .collect();
    make_query(None, SetExpr::Select(Box::new(make_simple_select(projection, Vec::new(), None))))
}

/// A `WITH` list holding no query yet.
fn empty_with() -> With {
    With { with_token: AttachedToken::empty(), recursive: false, cte_tables: Vec::new() }
}

/// Joins `relation`, the one row of a call's arguments, into each select of
/// `query`'s body and of its `WITH` queries that reads a parameter, which
/// then reads it from there.
///
/// SQLite resolves the names in the arguments, the caller's, where the
/// `WITH` query holding them is read, so it is read only as an item of a
/// select's FROM list, which no other item of that list reaches. PostgreSQL
/// reads the parameters as constants, so the one row joined in changes no
/// row the select keeps.
///
/// # Errors
///
/// Refuses a body reading a parameter outside every select, in a FROM item,
/// beside a `RIGHT` or `FULL` join, which would read the arguments as NULL in
/// a row it keeps of its right side alone, and through a `*` over a `USING`
/// or `NATURAL` join or a FROM item it cannot name, and one reading a `WITH`
/// query reading a parameter where SQLite would resolve the names in the
/// arguments against the body's.
fn join_arguments(name: &ObjectName, query: &mut Query, relation: &Ident) -> Result<(), Error> {
    let Query { with, body, order_by, limit_clause, fetch, .. } = &mut *query;
    if reads_arguments(order_by, relation)
        || reads_arguments(limit_clause, relation)
        || reads_arguments(fetch, relation)
    {
        return Err(refusal(name, OUTSIDE_SELECTS));
    }
    let mut reading = Vec::new();
    for cte in with.iter_mut().flat_map(|with| &mut with.cte_tables) {
        if reads_arguments(&*cte.query, relation) {
            join_arguments(name, &mut cte.query, relation)?;
            reading.push(cte.alias.name.clone());
        }
    }
    join_set_arguments(name, body, relation)?;
    if !reading.is_empty() && reads_exposed(query, reading) {
        return Err(refusal(
            name,
            "reads a WITH query reading a parameter inside a subquery of a select with FROM \
             items or column aliases, against which SQLite would resolve the names in the \
             call's arguments",
        ));
    }
    Ok(())
}

/// Why a body reading a parameter outside its selects is refused.
const OUTSIDE_SELECTS: &str = "reads a parameter outside the SELECT lists, FROM lists and \
                               conditions of its body and its WITH queries, as in a VALUES \
                               list, an ORDER BY or a LIMIT, where its translation reads none \
                               of the call's arguments";

/// Whether `query` reads one of the `WITH` queries `reading`, or a `WITH`
/// query reading one of them, other than as an item of a FROM list reached
/// through FROM lists, `WITH` queries, set operations, and subqueries of
/// VALUES lists and of selects listing no FROM item and naming no column.
///
/// Names match without regard to case or scope, which only refuses more.
fn reads_exposed(query: &Query, mut reading: Vec<Ident>) -> bool {
    /// Adds to `reading` each `WITH` query reading one of `reading`, noting
    /// whether it added any.
    struct Grow<'r> {
        reading: &'r mut Vec<Ident>,
        grew: bool,
    }
    impl Visitor for Grow<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
                let name = &cte.alias.name;
                if !self.reading.iter().any(|read| read.value.eq_ignore_ascii_case(&name.value))
                    && walk_relations(&*cte.query, |relation| {
                        if names_one_of(relation, self.reading) {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    })
                    .is_break()
                {
                    self.reading.push(name.clone());
                    self.grew = true;
                }
            }
            ControlFlow::Continue(())
        }
    }
    loop {
        let mut grow = Grow { reading: &mut reading, grew: false };
        let _: ControlFlow<()> = walk(query, &mut grow);
        if !grow.grew {
            break;
        }
    }
    let mut reads = 0_usize;
    let _: ControlFlow<()> = walk_relations(query, |relation| {
        reads += usize::from(names_one_of(relation, &reading));
        ControlFlow::Continue(())
    });
    reads != unexposed_reads(query, &reading)
}

/// Whether `relation` is one of `names`, unqualified.
fn names_one_of(relation: &ObjectName, names: &[Ident]) -> bool {
    matches!(
        relation.0.as_slice(),
        [ObjectNamePart::Identifier(ident)]
            if names.iter().any(|name| name.value.eq_ignore_ascii_case(&ident.value))
    )
}

/// How many reads of `names` in `query` [`reads_exposed`] lets through.
fn unexposed_reads(query: &Query, names: &[Ident]) -> usize {
    query
        .with
        .iter()
        .flat_map(|with| &with.cte_tables)
        .map(|cte| unexposed_reads(&cte.query, names))
        .sum::<usize>()
        + unexposed_set_reads(&query.body, names)
}

/// [`unexposed_reads`] over each select `body` combines.
fn unexposed_set_reads(body: &SetExpr, names: &[Ident]) -> usize {
    match body {
        SetExpr::Select(select) => unexposed_select_reads(select, names),
        SetExpr::Query(query) => unexposed_reads(query, names),
        SetExpr::SetOperation { left, right, .. } => {
            unexposed_set_reads(left, names) + unexposed_set_reads(right, names)
        }
        SetExpr::Values(values) => outermost_reads(values, names),
        _ => 0,
    }
}

/// [`unexposed_reads`] for one select, through its FROM list, or through the
/// outermost subqueries of a select listing no FROM item and naming no
/// column.
fn unexposed_select_reads(select: &Select, names: &[Ident]) -> usize {
    if select.from.is_empty()
        && !select.projection.iter().any(|item| matches!(item, SelectItem::ExprWithAlias { .. }))
    {
        return outermost_reads(select, names);
    }
    select.from.iter().map(|table| unexposed_table_reads(table, names)).sum()
}

/// [`unexposed_reads`] over the outermost queries of `node`, which lists no
/// FROM item and names no column.
fn outermost_reads<N: Walk>(node: &N, names: &[Ident]) -> usize {
    /// The reads the outermost queries a walk meets let through.
    struct Outermost<'n> {
        names: &'n [Ident],
        depth: usize,
        reads: usize,
    }
    impl Visitor for Outermost<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            if self.depth == 0 {
                self.reads += unexposed_reads(query, self.names);
            }
            self.depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<Self::Break> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
    }
    let mut outermost = Outermost { names, depth: 0, reads: 0 };
    let _: ControlFlow<()> = walk(node, &mut outermost);
    outermost.reads
}

/// [`unexposed_reads`] for the items of `table`.
fn unexposed_table_reads(table: &TableWithJoins, names: &[Ident]) -> usize {
    core::iter::once(&table.relation)
        .chain(table.joins.iter().map(|join| &join.relation))
        .map(|factor| {
            match factor {
                TableFactor::Table { name, .. } => usize::from(names_one_of(name, names)),
                TableFactor::Derived { subquery, .. } => unexposed_reads(subquery, names),
                TableFactor::NestedJoin { table_with_joins, .. } => {
                    unexposed_table_reads(table_with_joins, names)
                }
                _ => 0,
            }
        })
        .sum()
}

/// [`join_arguments`] over each select `body` combines.
fn join_set_arguments(
    name: &ObjectName,
    body: &mut SetExpr,
    relation: &Ident,
) -> Result<(), Error> {
    match body {
        SetExpr::Select(select) if reads_arguments(select, relation) => {
            join_select_arguments(name, select, relation)
        }
        SetExpr::SetOperation { left, right, .. } => {
            join_set_arguments(name, left, relation)?;
            join_set_arguments(name, right, relation)
        }
        SetExpr::Query(query) => join_arguments(name, query, relation),
        other if reads_arguments(other, relation) => Err(refusal(name, OUTSIDE_SELECTS)),
        _ => Ok(()),
    }
}

/// [`join_arguments`] for one select reading a parameter.
fn join_select_arguments(
    name: &ObjectName,
    select: &mut Select,
    relation: &Ident,
) -> Result<(), Error> {
    for table in &select.from {
        let mut factors =
            core::iter::once(&table.relation).chain(table.joins.iter().map(|join| &join.relation));
        if factors.any(|factor| reads_arguments(factor, relation)) {
            return Err(refusal(
                name,
                "reads a parameter in an item of a FROM list, which SQLite lets read no other \
                 item of that list, so its translation has nowhere to read the call's \
                 arguments from",
            ));
        }
        if table.joins.iter().any(|join| {
            matches!(
                join.join_operator,
                JoinOperator::Right(_) | JoinOperator::RightOuter(_) | JoinOperator::FullOuter(_)
            )
        }) {
            return Err(refusal(
                name,
                "reads a parameter in a select joining RIGHT or FULL, whose rows of the right \
                 side alone would read the call's arguments as NULL in its translation",
            ));
        }
    }
    if select.projection.iter().any(|item| matches!(item, SelectItem::Wildcard(_))) {
        let mut qualifiers = Vec::new();
        for table in &select.from {
            wildcard_qualifiers(name, table, &mut qualifiers)?;
        }
        let mut projection = Vec::with_capacity(select.projection.len() + qualifiers.len());
        for item in core::mem::take(&mut select.projection) {
            match item {
                SelectItem::Wildcard(options) => {
                    projection.extend(qualifiers.iter().map(|qualifier| {
                        SelectItem::QualifiedWildcard(
                            SelectItemQualifiedWildcardKind::ObjectName(qualifier.clone()),
                            options.clone(),
                        )
                    }));
                }
                other => projection.push(other),
            }
        }
        select.projection = projection;
    }
    select.from.insert(0, plain_table_with_joins(ObjectName::from(vec![relation.clone()])));
    Ok(())
}

/// Pushes the name `<name>.*` reads each item of `table` by, in the order a
/// `*` reads them, so that a `*` over `table` keeps its columns once the
/// arguments join it.
///
/// # Errors
///
/// Refuses a `USING` or `NATURAL` join, of whose two columns a `*` reads
/// one, and an item without a name.
fn wildcard_qualifiers(
    name: &ObjectName,
    table: &TableWithJoins,
    qualifiers: &mut Vec<ObjectName>,
) -> Result<(), Error> {
    let unnamed = || {
        refusal(
            name,
            "reads a parameter in a select reading * over a USING or NATURAL join or over a FROM \
             item without a name, which its translation cannot read once the call's arguments \
             join it. Name the columns",
        )
    };
    if table.joins.iter().any(|join| {
        let (JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)) = &join.join_operator
        else {
            return false;
        };
        matches!(
            constraint,
            JoinConstraint::Using(_) | JoinConstraint::UsingAlias(..) | JoinConstraint::Natural
        )
    }) {
        return Err(unnamed());
    }
    for factor in
        core::iter::once(&table.relation).chain(table.joins.iter().map(|join| &join.relation))
    {
        match factor {
            TableFactor::Table { alias: Some(alias), .. }
            | TableFactor::Derived { alias: Some(alias), .. }
            | TableFactor::Function { alias: Some(alias), .. }
            | TableFactor::NestedJoin { alias: Some(alias), .. } => {
                qualifiers.push(ObjectName::from(vec![alias.name.clone()]));
            }
            TableFactor::Table { name: table_name, alias: None, .. }
            | TableFactor::Function { name: table_name, alias: None, .. } => {
                let last = last_ident(table_name).ok_or_else(unnamed)?;
                qualifiers.push(ObjectName::from(vec![last.clone()]));
            }
            TableFactor::NestedJoin { table_with_joins, alias: None } => {
                wildcard_qualifiers(name, table_with_joins, qualifiers)?;
            }
            _ => return Err(unnamed()),
        }
    }
    Ok(())
}

/// Whether `node` reads a column of `relation`, the arguments of a call.
fn reads_arguments<N: Walk>(node: &N, relation: &Ident) -> bool {
    walk_expressions(node, |expr| {
        match expr {
            Expr::CompoundIdentifier(parts) if parts.first() == Some(relation) => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// Points each table `translated` names at the backing table `owner` reads
/// in place of it, as the body of `helper`.
///
/// # Errors
///
/// Refuses a table whose policies bind `owner`, and a `WITH` query sharing
/// its name with a table that has a backing table, since the two could not
/// be told apart.
fn read_backing_tables<DB: sql_traits::traits::DatabaseLike>(
    helper: &DB::Function,
    translated: &mut Query,
    owner: ActionOwner<'_, DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    /// Collects the name of every `WITH` query.
    struct WithNames(Vec<Ident>);
    impl sqlparser::ast::Visitor for WithNames {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            if let Some(with) = &query.with {
                self.0.extend(with.cte_tables.iter().map(|cte| cte.alias.name.clone()));
            }
            ControlFlow::Continue(())
        }
    }
    let mut named = WithNames(Vec::new());
    let _: ControlFlow<()> = walk(&*translated, &mut named);
    let WithNames(named) = named;
    for name in named {
        if names_table_with_backing(schema, &ObjectName::from(vec![name.clone()]), options)? {
            return Err(catalog_refusal(
                schema,
                helper,
                &format!(
                    "names a WITH query {name} after a table with row-level security, which its \
                     translation could not tell apart from the table"
                ),
            ));
        }
    }
    super::unbound_rows::name_declared_columns(translated, schema, options)?;
    let backing = |relation: &ObjectName| {
        match helper.security_mode() {
            FunctionSecurity::Definer => backing_name(helper, owner, relation, schema, options),
            FunctionSecurity::Invoker => {
                invoked_backing_name(helper, owner, relation, schema, options)
            }
        }
    };
    super::target_alias::hold_names(translated, |relation| Ok(backing(relation)?.is_some()))?;
    let flow = walk_relations_mut(translated, |relation| {
        match backing(relation) {
            Ok(Some(backing)) => {
                *relation = backing;
                ControlFlow::Continue(())
            }
            Ok(None) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    });
    match flow {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

/// Refuses a body reading a table on which `reader` holds no `SELECT` on any
/// column, which PostgreSQL requires of every table a query reads, or not on
/// every column where a `*` reads them all, and one the translation leaves
/// out of the replica, on which the acting role `options` names holds no
/// privilege.
fn check_reads_relations<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    statement: &Statement,
    reader: ActionOwner<'_, DB>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let acting = session_variable::acting_role(schema, options)?;
    let starred = wildcard_relations(statement);
    let check = |relation: &ObjectName| -> Result<(), Error> {
        let Some(table) = resolve_translation_table(schema, relation)? else { return Ok(()) };
        let lacking = if let Some(reader) = reader.declared() {
            let held = table.privileges(reader, schema)?;
            if starred.contains(relation) {
                !table.columns(schema)?.all(|column| held.select.on_column(column))
            } else {
                !held.select.on_any_column()
            }
        } else {
            false
        };
        if lacking {
            return Err(denial(
                name,
                &format!(
                    "reads {relation} as {}, which lacks SELECT on it, so PostgreSQL raises \
                     where its translation would answer",
                    reader.name()
                ),
                format!("permission denied for table {}", table.stored_table_name()),
            ));
        }
        if let Some(acting) = acting
            && !RoleTable::in_batch(table, Some(acting), schema, options)?.reads_any()
        {
            let relation = crate::impls::object_name::diagnostic_relation_target(
                schema,
                &crate::impls::object_name::stored_table_target(table),
            )?;
            return Err(refusal(name, &hidden_read(&relation, acting)));
        }
        Ok(())
    };
    let flow = walk_relations(statement, |relation| {
        match check(relation) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    });
    match flow {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

/// Why a helper reading `relation`, a table on which the `acting` role holds
/// no privilege, cannot be inlined, and how the schema lets it be.
pub(crate) fn hidden_read<R: RoleLike>(relation: &dyn core::fmt::Display, acting: &R) -> String {
    format!(
        "reads {relation}, on which {acting} holds no privilege, so the translation leaves it out \
         of the replica. Grant {acting} SELECT on it, under a policy hiding its rows if they are \
         not the role's to read",
        acting = acting.name()
    )
}

/// The relations a select in `statement` reads every column of through a
/// `*` or a `<relation>.*`, as written there.
fn wildcard_relations(statement: &Statement) -> Vec<ObjectName> {
    struct Wildcards(Vec<ObjectName>);
    impl Visitor for Wildcards {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            let mut bodies = vec![query.body.as_ref()];
            while let Some(body) = bodies.pop() {
                match body {
                    SetExpr::Select(select)
                        if select.projection.iter().any(|item| {
                            matches!(
                                item,
                                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
                            )
                        }) =>
                    {
                        let mut tables: Vec<&TableWithJoins> = select.from.iter().collect();
                        while let Some(table) = tables.pop() {
                            for factor in core::iter::once(&table.relation)
                                .chain(table.joins.iter().map(|join| &join.relation))
                            {
                                match factor {
                                    TableFactor::Table { name, .. } => self.0.push(name.clone()),
                                    TableFactor::NestedJoin { table_with_joins, .. } => {
                                        tables.push(table_with_joins);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    SetExpr::SetOperation { left, right, .. } => {
                        bodies.push(left);
                        bodies.push(right);
                    }
                    _ => {}
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut wildcards = Wildcards(Vec::new());
    let _: ControlFlow<()> = walk(statement, &mut wildcards);
    wildcards.0
}

/// What a function's body is, as far as writing it in place of a call goes.
#[expect(
    clippy::large_enum_variant,
    reason = "returned once per call and taken apart at once, so boxing the expression would \
              only add an allocation"
)]
pub(crate) enum BodyShape<'f> {
    /// One expression that names no relation, what `SELECT <expression>` or
    /// `RETURN <expression>` computes.
    Expression(Cow<'f, Expr>),
    /// A body naming a relation anywhere, subqueries included, as the query
    /// it runs.
    Rows(Box<Query>),
}

/// The shape of `helper`'s body.
///
/// # Errors
///
/// Refuses a body that is neither one query nor `RETURN <expression>`, a
/// query that names no relation yet selects more than one expression from
/// one row, and a body that does not parse.
pub(crate) fn body_shape<'f, DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &'f DB::Function,
    schema: &DB,
) -> Result<BodyShape<'f>, Error> {
    match helper.body_expression(schema)? {
        Some(expression) if !names_relation(expression.as_ref()) => {
            Ok(BodyShape::Expression(expression))
        }
        Some(expression) => Ok(BodyShape::Rows(Box::new(select_of(expression.into_owned())))),
        None => {
            let query = statement_query(name, helper, schema)?;
            if names_relation(query.as_ref()) {
                return Ok(BodyShape::Rows(query));
            }
            single_expression(*query)
                .map(|expression| BodyShape::Expression(Cow::Owned(expression)))
                .ok_or_else(|| refusal(name, "has a body that is not one SELECT of one expression"))
        }
    }
}

/// The one query `helper`'s body runs, a `RETURN <expression>` body as
/// `SELECT <expression>`.
///
/// # Errors
///
/// Refuses a body that is neither one query nor `RETURN <expression>`, and a
/// body that does not parse.
fn body_query<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    schema: &DB,
) -> Result<Box<Query>, Error> {
    let query = match helper.body_expression(schema)? {
        Some(expression) => select_of(expression.into_owned()),
        None => *statement_query(name, helper, schema)?,
    };
    Ok(Box::new(crate::impls::scope_context::stored_spelling(query)))
}

/// `SELECT <expression>`.
fn select_of(expression: Expr) -> Query {
    let select = make_simple_select(vec![SelectItem::UnnamedExpr(expression)], Vec::new(), None);
    make_query(None, SetExpr::Select(Box::new(select)))
}

/// The one query statement `helper`'s body holds, written as a string or
/// as `BEGIN ATOMIC ... END`.
///
/// # Errors
///
/// Refuses a body of other than one query, and a body that does not parse.
fn statement_query<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    schema: &DB,
) -> Result<Box<Query>, Error> {
    let statements = if let Some(statements) = helper.atomic_statements(schema)? {
        statements.into_owned()
    } else {
        let Some(text) = helper.body() else {
            return Err(refusal(name, "has no SQL body"));
        };
        Parser::parse_sql(&PostgreSqlDialect {}, text)
            .map_err(|error| refusal(name, &format!("has a body that does not parse: {error}")))?
    };
    let mut statements = statements.into_iter();
    match (statements.next(), statements.next()) {
        (Some(Statement::Query(query)), None) => Ok(query),
        _ => Err(refusal(name, "has a body of other than one query")),
    }
}

/// Whether `node` names a table, a view or any other relation.
fn names_relation<N: Walk>(node: &N) -> bool {
    walk_relations(node, |_| ControlFlow::Break(())).is_break()
}

/// The expression `query` selects, when it is `SELECT <expression>` over no
/// source, answering exactly one row.
fn single_expression(query: Query) -> Option<Expr> {
    let Query { with: None, body, order_by: None, limit_clause: None, fetch: None, .. } = query
    else {
        return None;
    };
    let SetExpr::Select(select) = *body else { return None };
    if !select.from.is_empty() || !selects_one_row(&select) {
        return None;
    }
    let mut projection = select.projection.into_iter();
    match (projection.next(), projection.next()) {
        (
            Some(
                SelectItem::UnnamedExpr(expression)
                | SelectItem::ExprWithAlias { expr: expression, .. },
            ),
            None,
        ) => Some(expression),
        _ => None,
    }
}

/// The one value `helper` returns.
///
/// # Errors
///
/// Refuses a function returning a set, rows, no value or a type only known
/// at the call.
fn returned_type<'f, DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &'f DB::Function,
    schema: &'f DB,
) -> Result<&'f DB::DataType, Error> {
    let returned = match helper.return_type(schema) {
        Some(returned) if !helper.returns_set() => returned,
        Some(_) => {
            return Err(refusal(
                name,
                "returns a set, which translates only where a query reads its rows, as `FROM \
                 f(...)`, or where a policy compares a value with it, as `x IN (SELECT f(...))` \
                 or `x = (SELECT f(...))`",
            ));
        }
        None => return Err(refusal(name, "declares no return type")),
    };
    if is_pseudo_type(returned, schema) {
        return Err(refusal(
            name,
            &format!("returns {}, which is no one value of a known type", returned.spelled(schema)),
        ));
    }
    Ok(returned)
}

/// Whether `data_type` is a pseudo-type or a row, which no column holds.
fn is_pseudo_type<DB: DatabaseLike>(data_type: &DB::DataType, schema: &DB) -> bool {
    let spelled = data_type.spelled(schema);
    let written = spelled.to_string().to_ascii_lowercase();
    matches!(spelled.as_ref(), DataType::Table(_))
        || written.starts_with("any")
        || ["record", "void", "trigger", "event_trigger", "internal", "cstring", "language_handler"]
            .contains(&written.as_str())
}

/// The type of each column of the rows the set-returning `helper` returns.
///
/// # Errors
///
/// Refuses rows of a table's type or of a pseudo-type, whose columns the
/// declaration does not name.
fn returned_row_types<'f, DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &'f DB::Function,
    schema: &'f DB,
) -> Result<Vec<&'f DB::DataType>, Error> {
    let returned = helper.return_type(schema);
    let columns: Vec<_> = helper.returned_columns(schema).map(|(_, data_type)| data_type).collect();
    if !columns.is_empty() {
        return Ok(columns);
    }
    if helper.returns_set()
        && let Some(element) = returned
        && !matches!(element.spelled(schema).as_ref(), DataType::NamedTable { .. })
        && !is_pseudo_type(element, schema)
        && !is_row_type(element, schema)?
    {
        return Ok(vec![element]);
    }
    Err(refusal(
        name,
        "returns rows whose columns its declaration does not name, as SETOF a table or a \
         pseudo-type does. Declare them with RETURNS TABLE (...)",
    ))
}

/// Whether `data_type` names a table, whose rows it types.
fn is_row_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Result<bool, Error> {
    match data_type.spelled(schema).as_ref() {
        DataType::Custom(type_name, _) => {
            Ok(resolve_translation_table(schema, type_name)?.is_some())
        }
        _ => Ok(false),
    }
}

/// What `validator`'s output parameters hold when it returns under
/// `deployment`, kept in the batch cache against `schema`, since every call
/// selecting its outputs reads the same answer.
fn returned_values<DB: sql_traits::traits::DatabaseLike>(
    validator: &DB::Function,
    schema: &DB,
    deployment: &Deployment,
    options: &TranslationContext<'_, DB>,
) -> Rc<Returned> {
    let (schema_address, validator_address) = (address(schema), address(validator));
    if let Some(kept) =
        options.batch_cache().borrow().returned_values.of(schema_address, validator_address)
    {
        return Rc::clone(kept);
    }
    let returned = Rc::new(validator.returned_values(schema, deployment));
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(schema_address) {
        cache.returned_values.keep(schema_address, validator_address, Rc::clone(&returned));
    }
    returned
}

/// Refuses a `VOLATILE` function, which PostgreSQL may answer differently
/// on each evaluation of a call.
fn check_volatility<F: FunctionLike>(name: &ObjectName, helper: &F) -> Result<(), Error> {
    if helper.volatility() == FunctionBehavior::Volatile {
        return Err(refusal(
            name,
            "is VOLATILE, so PostgreSQL may answer differently on each evaluation of the call, \
             which its body written in place of the call does not keep",
        ));
    }
    Ok(())
}

/// Refuses a body whose expression aggregates or windows rows: run as the
/// function's own `SELECT` over no source it folds one row, and written in
/// place of the call it would fold the caller's.
fn check_groups_no_rows<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    helper: &DB::Function,
    body: &Expr,
    schema: &DB,
) -> Result<(), Error> {
    /// Collects the calls outside every subquery.
    #[derive(Default)]
    struct OuterCalls {
        depth: usize,
        calls: Vec<Expr>,
    }
    impl sqlparser::ast::Visitor for OuterCalls {
        type Break = Infallible;

        fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
            self.depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if matches!(expr, Expr::Function(_)) && self.depth == 0 {
                self.calls.push(expr.clone());
            }
            ControlFlow::Continue(())
        }
    }
    let mut outer = OuterCalls::default();
    let _: ControlFlow<Infallible> = walk(body, &mut outer);
    for expression in &outer.calls {
        let Expr::Function(call) = expression else { unreachable!() };
        let groups = call.over.is_some()
            || crate::impls::translator_impls::query::is_aggregate_call(call)
            || declared_kind(expression, helper, schema)?
                .is_some_and(|kind| kind != FunctionKind::Normal);
        if groups {
            return Err(refusal(
                name,
                &format!(
                    "calls {}, which over the one row its body selects folds that row, and in \
                     place of the call would fold the caller's rows",
                    call.name
                ),
            ));
        }
    }
    Ok(())
}

/// The kind of the overload selected by `call`.
fn declared_kind<DB: sql_traits::traits::DatabaseLike>(
    call: &Expr,
    helper: &DB::Function,
    schema: &DB,
) -> Result<Option<FunctionKind>, Error> {
    let scope = ExpressionScope::FunctionBody(helper);
    let context =
        ExpressionContext::for_expression(call, &scope, schema, IdentifierCase::AsWritten)?;
    let application = context.call(call)?;
    let declared = match application.as_ref().map(|application| application.resolution()) {
        Some(CallResolution::Selected(selected)) => Some(selected.function()),
        Some(CallResolution::Undetermined(functions)) => {
            match functions.as_slice() {
                [function] => Some(*function),
                _ => None,
            }
        }
        _ => None,
    };
    Ok(declared.map(|function| function.kind(schema)).transpose()?)
}

/// `body` as the declared return type, as PostgreSQL coerces what a SQL
/// function selects.
fn cast_to<DB: sql_traits::traits::DatabaseLike>(
    body: Expr,
    returned: &DB::DataType,
    schema: &DB,
) -> Expr {
    let mut written = body;
    while let Expr::Nested(inner) = written {
        written = *inner;
    }
    let keeps = plain_cast_type(&written).is_some_and(|data_type| {
        session_variable::same_postgres_type(
            crate::impls::type_kind::written_type(data_type, schema).as_ref(),
            returned,
            schema,
        )
    });
    match written {
        Expr::Cast { expr, data_type, .. } if keeps => {
            Expr::Cast { kind: CastKind::Cast, expr, data_type, format: None }
        }
        other => {
            Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(other),
                data_type: returned.spelled(schema).into_owned(),
                format: None,
            }
        }
    }
}

/// The type `expr` casts to, when it is a `CAST` or `::` with no format.
fn plain_cast_type(expr: &Expr) -> Option<&DataType> {
    match expr {
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            data_type,
            format: None,
            ..
        } => Some(data_type),
        _ => None,
    }
}

/// Whether what `expr` answers may depend on the role reading it: it reads
/// the role, reads a relation, on which each role has its own privileges, or
/// calls a function the schema declares, which has privileges and a body of
/// its own.
pub(crate) fn depends_on_the_role<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
) -> bool {
    struct RoleReads<'a, DB>(&'a DB);
    impl<DB: sql_traits::traits::DatabaseLike> RoleReads<'_, DB> {
        fn declares(&self, name: &ObjectName) -> ControlFlow<()> {
            let declared = last_ident(name).is_some_and(|name| {
                self.0.functions_named(&name.value).any(|function| !in_pg_catalog(function))
            });
            if declared { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    impl<DB: sql_traits::traits::DatabaseLike> Visitor for RoleReads<'_, DB> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match (session_variable::session_read(expr), expr) {
                (Some(SessionRead::ActingRole(_) | SessionRead::SelectedRole), _) => {
                    ControlFlow::Break(())
                }
                (None, Expr::Function(call)) => self.declares(&call.name),
                _ => ControlFlow::Continue(()),
            }
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            match factor {
                TableFactor::Table { args: None, .. } => ControlFlow::Break(()),
                TableFactor::Table { name, .. } | TableFactor::Function { name, .. } => {
                    self.declares(name)
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    walk(expr, &mut RoleReads(schema)).is_break()
}

/// What `body` reads of the session.
fn session_reads<N: Walk>(body: &N) -> Vec<SessionRead> {
    let mut reads = Vec::new();
    let _: ControlFlow<()> = walk_expressions(body, |expr| {
        if let Some(read) = session_variable::session_read(expr) {
            reads.push(read);
        }
        ControlFlow::Continue(())
    });
    reads
}

/// Refuses a body whose session reads answer differently in place of the
/// call: a setting a function in `enclosing`, the function itself or one
/// whose body it is expanded into, sets for its own duration, and the role
/// when one of them is `SECURITY DEFINER` or sets the role.
fn check_session_reads<'f, N: Walk, F: FunctionLike + 'f>(
    enclosing: impl Iterator<Item = &'f F>,
    body: &N,
    schema: &F::DB,
) -> Result<(), Error> {
    let reads = session_reads(body);
    if reads.is_empty() {
        return Ok(());
    }
    let reads_role = reads.iter().any(|read| matches!(read, SessionRead::ActingRole(_)));
    for function in enclosing {
        if reads_role && function.security_mode() == FunctionSecurity::Definer {
            return Err(catalog_refusal(
                schema,
                function,
                "is SECURITY DEFINER and reads the current role, itself or through a function \
                 it calls, which there names its owner and in place of the call would name the \
                 caller",
            ));
        }
        for parameter in function.configuration_parameters() {
            let set = parameter.name.to_string();
            let changes_role =
                ["role", "session_authorization"].iter().any(|role| set.eq_ignore_ascii_case(role));
            let read = reads.iter().any(|read| {
                match read {
                    SessionRead::Setting(setting) | SessionRead::ServerSetting(setting) => {
                        setting.eq_ignore_ascii_case(&set)
                    }
                    SessionRead::ActingRole(_)
                    | SessionRead::SelectedRole
                    | SessionRead::LoginRole => changes_role,
                }
            });
            if read {
                return Err(catalog_refusal(
                    schema,
                    function,
                    &format!(
                        "sets {set} for its own duration and reads it, itself or through a \
                         function it calls, which in place of the call would read the caller's"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The identifier a parameter declared as `name` is referenced by.
fn identifier(name: &TargetName<'_>) -> Ident {
    crate::impls::object_name::written_ident(name.name(), name.name_is_quoted())
}

/// One parameter of a call, with the argument bound to it.
struct Bound<'f, DB: DatabaseLike> {
    /// The parameter's declared name, `None` for one only `$n` reaches.
    name: Option<Ident>,
    /// The parameter's declared type.
    data_type: &'f DB::DataType,
    /// The argument as written, or the declared default.
    written: Expr,
    /// The argument as the parameter's type, which the body reads.
    value: Expr,
}

impl<DB: DatabaseLike> Bound<'_, DB> {
    /// The reference a body reading no relation makes to the parameter at
    /// `position`, its name or `$n`.
    fn reference(position: usize, bound: &Self) -> Expr {
        match &bound.name {
            Some(name) => Expr::Identifier(name.clone()),
            None => Expr::Value(Value::Placeholder(format!("${}", position + 1)).into()),
        }
    }
}

/// `written` as a parameter of type `data_type` receives it.
fn parameter_value<T: DataTypeLike>(written: &Expr, data_type: &T, schema: &T::DB) -> Expr {
    Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(written.clone()),
        data_type: data_type.spelled(schema).into_owned(),
        format: None,
    }
}

/// The placeholder a stand-in for a parameter reference or a call holds,
/// spelled with a space no placeholder a statement writes holds.
const STAND_IN: &str = "pg2sqlite stand-in";

/// The stand-in at `index`, answering `data_type`.
fn stand_in<T: DataTypeLike>(index: usize, data_type: &T, schema: &T::DB) -> Expr {
    let placeholder = Value::Placeholder(format!("{STAND_IN} {index}"));
    Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(Expr::Value(placeholder.into())),
        data_type: data_type.spelled(schema).into_owned(),
        format: None,
    }
}

/// The index of the stand-in `expr` is, when it is one [`stand_in`] wrote.
fn stood_in(expr: &Expr) -> Option<usize> {
    let Expr::Cast { expr, .. } = expr else { return None };
    let Expr::Value(value) = expr.as_ref() else { return None };
    let Value::Placeholder(placeholder) = &value.value else { return None };
    placeholder.strip_prefix(STAND_IN)?.strip_prefix(' ')?.parse().ok()
}

/// The arguments of one call, bound to the parameters of the function it
/// calls.
pub(crate) struct Arguments<'f, DB: DatabaseLike> {
    bound: Vec<Bound<'f, DB>>,
}

impl<'f, DB: DatabaseLike> Arguments<'f, DB> {
    /// The arguments `call` passes to `helper`, a declared default standing
    /// for each one it leaves out.
    ///
    /// # Errors
    ///
    /// Refuses a parameter other than `IN` and an argument count the
    /// declaration does not take.
    pub(crate) fn of(
        call: &Function,
        helper: &'f DB::Function,
        schema: &'f DB,
    ) -> Result<Self, Error> {
        match &call.args {
            FunctionArguments::List(list)
                if list.duplicate_treatment.is_none() && list.clauses.is_empty() =>
            {
                Self::of_list(&call.name, &list.args, helper, schema)
            }
            other => Err(positional_only(&call.name, other)),
        }
    }

    /// The arguments a call to `helper` written as `name` passes in `list`,
    /// as [`Arguments::of`] binds them.
    ///
    /// # Errors
    ///
    /// Refuses as [`Arguments::of`] does.
    fn of_list(
        name: &ObjectName,
        list: &[FunctionArg],
        helper: &'f DB::Function,
        schema: &'f DB,
    ) -> Result<Self, Error> {
        let written: Vec<(Option<&Ident>, &Expr)> = list
            .iter()
            .map(|argument| {
                match argument {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(expression)) => {
                        Ok((None, expression))
                    }
                    FunctionArg::Named { name, arg: FunctionArgExpr::Expr(expression), .. }
                    | FunctionArg::ExprNamed {
                        name: Expr::Identifier(name),
                        arg: FunctionArgExpr::Expr(expression),
                        ..
                    } => Ok((Some(name), expression)),
                    other => Err(positional_only(name, other)),
                }
            })
            .collect::<Result<_, _>>()?;
        let positional = written.iter().take_while(|(named, _)| named.is_none()).count();
        if let Some((mode, (parameter, data_type))) = helper
            .argument_modes()
            .zip(helper.argument_names(schema).zip(helper.argument_types(schema)))
            .find(|(mode, _)| *mode != ArgMode::In)
        {
            let parameter = parameter.map(|parameter| format!(" {}", identifier(&parameter)));
            return Err(refusal(
                name,
                &format!(
                    "declares the parameter {mode}{} {}, and only IN parameters bind to \
                     a call's arguments",
                    parameter.unwrap_or_default(),
                    data_type.spelled(schema)
                ),
            ));
        }
        if written.len() > helper.argument_types(schema).count() {
            return Err(refusal(name, "is passed more arguments than it declares"));
        }
        let bound = helper
            .argument_names(schema)
            .zip(helper.argument_types(schema))
            .zip(helper.argument_defaults())
            .enumerate()
            .map(|(position, ((parameter, data_type), default))| {
                let passed = if position < positional {
                    written.get(position)
                } else {
                    parameter.as_ref().and_then(|parameter| {
                        written[positional..].iter().find(|(named, _)| {
                            named.is_some_and(|named| {
                                identifiers_match(
                                    &named.value,
                                    named.quote_style.is_some(),
                                    parameter.name(),
                                    parameter.name_is_quoted(),
                                )
                            })
                        })
                    })
                };
                let written = match passed {
                    Some((_, argument)) => (*argument).clone(),
                    None => {
                        default.cloned().ok_or_else(|| {
                            refusal(name, "is passed fewer arguments than it declares")
                        })?
                    }
                };
                let value = parameter_value(&written, data_type, schema);
                Ok(Bound { name: parameter.as_ref().map(identifier), data_type, written, value })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self { bound })
    }

    /// How many parameters the call binds.
    pub(crate) fn len(&self) -> usize {
        self.bound.len()
    }

    /// Replaces every reference `parameters` finds in `body` with a stand-in
    /// of the parameter's type, answering the position of the parameter each
    /// stand-in reads and the reference each replaced.
    fn stand_in(
        &self,
        body: &mut Expr,
        parameters: &Parameters,
        schema: &DB,
    ) -> (Vec<usize>, Vec<Expr>) {
        let mut positions = Vec::new();
        let mut references = Vec::new();
        let _: ControlFlow<()> = walk_expressions_mut(body, |expr| {
            if let Some(position) = parameters.position(expr) {
                let stand_in = stand_in(references.len(), self.bound[position].data_type, schema);
                positions.push(position);
                references.push(core::mem::replace(expr, stand_in));
            }
            ControlFlow::Continue(())
        });
        (positions, references)
    }

    /// Each parameter's name and type with its written argument.
    pub(crate) fn into_parameters(
        self,
    ) -> impl Iterator<Item = (Option<Ident>, &'f DB::DataType, Expr)> {
        self.bound.into_iter().map(|bound| (bound.name, bound.data_type, bound.written))
    }

    /// `body` answering NULL whenever an argument is NULL, as a `STRICT`
    /// function does without running its body, `reference` writing how the
    /// body reads the parameter at a position.
    fn null_on_null(
        &self,
        helper: &DB::Function,
        body: Expr,
        reference: impl Fn(usize, &Bound<'f, DB>) -> Expr,
    ) -> Expr {
        let Some(any_null) = self.any_null(helper, reference) else { return body };
        Expr::Case {
            case_token: AttachedToken::empty(),
            end_token: AttachedToken::empty(),
            operand: None,
            conditions: vec![CaseWhen {
                condition: any_null,
                result: Expr::Value(Value::Null.into()),
            }],
            else_result: Some(Box::new(body)),
        }
    }

    /// Whether any argument is NULL, for a `STRICT` function, which then
    /// answers without running its body, `reference` writing how the body
    /// reads the parameter at a position. `None` for a function that runs
    /// its body on NULL arguments and for a call passing none.
    fn any_null(
        &self,
        helper: &DB::Function,
        reference: impl Fn(usize, &Bound<'f, DB>) -> Expr,
    ) -> Option<Expr> {
        if !is_strict(helper) {
            return None;
        }
        self.bound
            .iter()
            .enumerate()
            .map(|(position, bound)| is_null(reference(position, bound)))
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::Or,
                    right: Box::new(right),
                }
            })
    }

    /// Replaces every reference `parameters` finds in `node` with the
    /// argument bound to the parameter it names.
    ///
    /// # Errors
    ///
    /// Refuses an argument `node` reads other than exactly once that is
    /// neither a column nor a literal and may answer differently on a second
    /// evaluation, since PostgreSQL evaluates each argument once.
    pub(crate) fn bind<N: WalkMut>(
        &self,
        name: &ObjectName,
        node: &mut N,
        parameters: &Parameters,
        options: &TranslationContext<'_, DB>,
    ) -> Result<(), Error> {
        let mut uses = vec![0_usize; self.bound.len()];
        let _: ControlFlow<()> = walk_expressions_mut(node, |expr| {
            if let Some(position) = parameters.position(expr) {
                uses[position] += 1;
                *expr = self.bound[position].value.clone();
            }
            ControlFlow::Continue(())
        });
        for (bound, uses) in self.bound.iter().zip(uses) {
            if uses != 1 && !is_atomic(&bound.written) && !is_replayable(&bound.written, options) {
                return Err(refusal(
                    name,
                    &format!(
                        "reads its argument {} {uses} times where PostgreSQL evaluates it once, \
                         and the argument may answer differently on each evaluation. Pass a \
                         column or a literal",
                        bound.written
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// The references a body makes to its function's parameters, each held by
/// the node writing it, as PostgreSQL resolves them.
pub(crate) struct Parameters {
    /// The address of each referencing node with the position of the
    /// parameter it reads, sorted by address.
    references: Vec<(usize, usize)>,
    /// The address of each name that binds nothing, sorted.
    unbound: Vec<usize>,
}

impl Parameters {
    /// The references to `helper`'s `count` parameters in `body`, an
    /// expression its body computes. A name reads a parameter where
    /// sql-traits resolves it to one in the function's body, so a column of
    /// the same name in reach wins, and `$n` reads parameter `n`.
    ///
    /// # Errors
    ///
    /// Propagates a failure resolving a name.
    pub(crate) fn of_expression<'s, DB: sql_traits::traits::DatabaseLike>(
        body: &Expr,
        helper: &'s DB::Function,
        schema: &'s DB,
        count: usize,
    ) -> Result<Self, Error> {
        let scope = ExpressionScope::FunctionBody(helper);
        let context =
            ExpressionContext::for_expression(body, &scope, schema, IdentifierCase::AsWritten)?;
        let mut unbound = Vec::new();
        let mut parameters = Self::resolve(body, count, |expr| {
            Ok(match context.reference(expr)? {
                Some((ColumnDefinition::Parameter { function, ordinal }, _))
                    if core::ptr::eq(function, helper) =>
                {
                    Some(ordinal)
                }
                Some(_) => None,
                None => {
                    unbound.push(address(expr));
                    None
                }
            })
        })?;
        unbound.sort_unstable();
        parameters.unbound = unbound;
        Ok(parameters)
    }

    /// The references to `count` parameters in `node`, `named` answering
    /// the position of the parameter a name reads, if any, and `$n` reading
    /// parameter `n`.
    ///
    /// # Errors
    ///
    /// Propagates the first error `named` answers.
    pub(crate) fn resolve<N: Walk>(
        node: &N,
        count: usize,
        mut named: impl FnMut(&Expr) -> Result<Option<usize>, Error>,
    ) -> Result<Self, Error> {
        let mut references = Vec::new();
        let flow = walk_expressions(node, |expr| {
            let position = match expr {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                    match named(expr) {
                        Ok(position) => position,
                        Err(error) => return ControlFlow::Break(error),
                    }
                }
                Expr::Value(value) => {
                    match &value.value {
                        Value::Placeholder(placeholder) => {
                            placeholder
                                .strip_prefix('$')
                                .and_then(|position| position.parse::<usize>().ok())
                                .and_then(|position| position.checked_sub(1))
                                .filter(|index| *index < count)
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(position) = position {
                references.push((address(expr), position));
            }
            ControlFlow::Continue(())
        });
        if let ControlFlow::Break(error) = flow {
            return Err(error);
        }
        references.sort_unstable();
        Ok(Self { references, unbound: Vec::new() })
    }

    /// The position of the parameter `expr` reads, when it is one of the
    /// references found.
    fn position(&self, expr: &Expr) -> Option<usize> {
        let address = address(expr);
        self.references
            .binary_search_by_key(&address, |(node, _)| *node)
            .ok()
            .map(|index| self.references[index].1)
    }

    /// Refuses a name in `body` that binds nothing and is no reading of the
    /// session, and a `$n` past the parameters: left as written either would
    /// name something of the caller.
    fn check_references(&self, name: &ObjectName, body: &Expr) -> Result<(), Error> {
        let flow = walk_expressions(body, |expr| {
            let stray = match expr {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                    self.unbound.binary_search(&address(expr)).is_ok()
                        && session_variable::session_read(expr).is_none()
                }
                Expr::Value(value) => {
                    matches!(value.value, Value::Placeholder(_)) && self.position(expr).is_none()
                }
                _ => false,
            };
            if stray {
                return ControlFlow::Break(refusal(
                    name,
                    &format!("names {expr} in its body, which is none of its parameters"),
                ));
            }
            ControlFlow::Continue(())
        });
        match flow {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(error) => Err(error),
        }
    }
}

/// Refuses a catalog function, qualifying its name according to search-path
/// visibility.
fn catalog_refusal<F: FunctionLike>(schema: &F::DB, function: &F, reason: &str) -> Error {
    match diagnostic_function_name(schema, function) {
        Ok(name) => refusal(&name, reason),
        Err(error) => error,
    }
}

/// A refusal of a call to the declared function `name`, which names the
/// other way a destination can serve the call.
pub(crate) fn refusal(name: &ObjectName, reason: &str) -> Error {
    Error::forward_refusal(refused_call(name, reason))
}

/// [`refusal`] of a call PostgreSQL denies the role making it with
/// `message`.
fn denial(name: &ObjectName, reason: &str, message: String) -> Error {
    Error::forward_denial(refused_call(name, reason), message)
}

/// What a refusal of a call to `name` for `reason` says.
fn refused_call(name: &ObjectName, reason: &str) -> String {
    let bare = crate::impls::object_name::last_ident(name).map_or("...", |ident| &ident.value);
    format!(
        "{name}() cannot be translated in place of the call: it {reason}. If the destination \
         registers the function, declare its name with \
         with_user_defined_functions([\"{bare}\"])."
    )
}

/// The refusal of `passed`, an argument list or argument other than a
/// positional one, in a call to `name`.
fn positional_only(name: &ObjectName, passed: &dyn core::fmt::Display) -> Error {
    refusal(
        name,
        &format!("is passed {passed}, and only positional arguments bind to its parameters"),
    )
}
