//! The expr-eval [`Context`] over a translation's own scope.
//!
//! It resolves a column, a variable or a parameter from the statement's scope,
//! and a call, an operator or a scalar subquery from the types the statement
//! settles, and leaves casts and the built-in calls to expr-eval's PostgreSQL
//! rules. [`DecidingContext`] extends it for a condition the acting role
//! decides.

use alloc::{borrow::Cow, collections::BTreeSet, rc::Rc};
use core::{convert::Infallible, ops::ControlFlow};

use sql_traits::{
    structs::{
        CallResolution as SelectedCall, CastHandle, CatalogType, ColumnScope, FunctionHandle,
        IdentifierCase, OperandEvidence, OperandType, OperatorHandle, OperatorResolution,
        TargetName,
    },
    traits::{DataTypeLike as _, FunctionLike},
    utils::walk::walk_expressions,
};
use sqlparser::{
    ast::{
        BinaryOperator, CastKind, DataType, ExactNumberInfo, Expr, Function, InTarget, Interval,
        Query, Select, SetExpr, UnaryOperator, Value, ValueWithSpan,
    },
    dialect::PostgreSqlDialect,
};
use sqlparser_expr_eval::{
    Builtin, CallArgument, CallCoercions, CallResolution, Callee, CalleeKind, Coercion,
    CoercionStep, Context, Evaluation, Guarantees, NullInput, NullResult, OperatorCoercions,
    Planning, QuantifiedCoercions, QuantifiedElements, QueryEvaluation, Raises, Resolved, Rows,
    TextRules, Type, Volatility, builtin_type, evaluate, function_volatility,
    sql_values::postgres::{BuiltinType, PgValue, parse_bool},
    syntax::{and_or_terms, is_reference, unnest},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        definition_answers::DefinitionAnswers,
        expr_helpers::{is_comparison, map_expr_children},
        expression_type::{
            CallTypes, UNKNOWN, argument_type_names, arms_common_type, call_addresses,
            call_type_name, common_type, owned_type_name, parse_type_name, type_name,
        },
        function_helpers::{
            number_literal, plain_catalog_function_args, query_projection, string_literal,
            string_literal_text,
        },
        query_builder::make_query,
        server_settings::readable_by_every_role,
        session_variable::{self, SessionRead},
        shared_helpers::{
            declared_in_scope, equal_values, function_arg_expr, held_scale, is_bound_parameter,
            minor_unit_scale, numeric_literal_value, numeric_scale, query_output,
            referenced_column_name, scalar_query_declared, scale_of, scope_declines_column,
            variable_declaration,
        },
        temporal_literals::TemporalLiteralKind,
        translator_impls::{
            array::WholeRow,
            data_type::MAX_NUMERIC_PRECISION,
            sql_helper::{declared_helper, never_raises},
            trigger_slots::folded_ident,
            uuid::is_blob_uuid_representation,
        },
    },
    options::TranslationContext,
};

/// The scope expr-eval reads a translated expression's references in.
struct ScopeContext<'s, 'o, 'c, DB: sql_traits::traits::DatabaseLike> {
    schema: &'s DB,
    options: &'o TranslationContext<'c, DB>,
    /// The `SELECT`s of the expression [`Context::enter_select`] entered,
    /// outermost first, each the body of a query of its own, with what the
    /// definitions its scope reaches answer and what the calls read in it
    /// return.
    entered: Vec<(Query, Rc<DefinitionAnswers>, CallTypes)>,
    /// The `WITH` clauses [`Context::enter_ctes`] declared, outermost first,
    /// each with whether it is recursive.
    declared: Vec<(Vec<sqlparser::ast::Cte>, bool)>,
    /// The addresses of the calls of the expressions [`Self::reading`] reads.
    kept_calls: Rc<BTreeSet<usize>>,
    /// What those calls return outside every entered `SELECT`.
    call_types: CallTypes,
}

impl<'s, 'o, 'c, DB: sql_traits::traits::DatabaseLike> ScopeContext<'s, 'o, 'c, DB> {
    /// The scope of `options`, no `SELECT` entered.
    fn new(schema: &'s DB, options: &'o TranslationContext<'c, DB>) -> Self {
        let kept_calls = Rc::default();
        let call_types = CallTypes::new(schema, Rc::clone(&kept_calls));
        Self { schema, options, entered: Vec::new(), declared: Vec::new(), kept_calls, call_types }
    }

    /// What `read` answers in this scope, each call `roots` make typed once.
    fn reading<R>(&mut self, roots: &[&Expr], read: impl FnOnce(&mut Self) -> R) -> R {
        let outside = self.keep_calls_of(roots);
        let answer = read(self);
        self.restore_kept_calls(outside);
        answer
    }

    /// Keeps the types of the calls `roots` make from now on, answering what
    /// was kept before. The caller restores that with
    /// [`Self::restore_kept_calls`] while `roots` are still borrowed, so no
    /// other call takes the address of one of theirs while it is kept.
    fn keep_calls_of(&mut self, roots: &[&Expr]) -> (Rc<BTreeSet<usize>>, CallTypes) {
        let kept_calls = Rc::new(call_addresses(roots));
        let call_types = CallTypes::new(self.schema, Rc::clone(&kept_calls));
        (
            core::mem::replace(&mut self.kept_calls, kept_calls),
            core::mem::replace(&mut self.call_types, call_types),
        )
    }

    /// Keeps again what [`Self::keep_calls_of`] answered.
    fn restore_kept_calls(&mut self, (kept_calls, call_types): (Rc<BTreeSet<usize>>, CallTypes)) {
        self.kept_calls = kept_calls;
        self.call_types = call_types;
    }
}

/// What a reference resolves to, equal for the spellings reading one column.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReferenceIdentity {
    /// A column, by how many scopes out of the innermost the scope binding it
    /// stands, the relation and column names it binds and the addresses of
    /// the `FROM` item or the join merging it.
    Column {
        level: usize,
        relation: Option<(String, bool)>,
        column: Option<(String, bool)>,
        item: Option<(usize, usize)>,
        merged: Option<(usize, usize, usize)>,
    },
    /// A parameter, a variable or a name no scope binds alone, as written.
    Written(String),
}

impl ReferenceIdentity {
    /// The identity of `reference` in the scope of `options`.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        reference: &Expr,
        options: &TranslationContext<'_, DB>,
    ) -> Self {
        let read = unnest(reference);
        let column = referenced_column_name(read).filter(|column| {
            variable_declaration(read, options).is_none()
                && !scope_declines_column(read, column, options)
        });
        let Some((level, binding)) = column.and_then(|_| options.column_binding(read)) else {
            return Self::Written(reference.to_string());
        };
        let owned =
            |name: Option<(&str, bool)>| name.map(|(name, quoted)| (name.to_owned(), quoted));
        Self::Column {
            level,
            relation: owned(binding.relation()),
            column: owned(binding.exposed()),
            item: binding
                .entry()
                .map(|entry| (core::ptr::from_ref(entry.factor()).addr(), entry.ordinal())),
            merged: binding.merge().map(|merged| {
                (core::ptr::from_ref(merged.from()).addr(), merged.join(), merged.ordinal())
            }),
        }
    }
}

impl<DB: sql_traits::traits::DatabaseLike> ScopeContext<'_, '_, '_, DB> {
    /// The `WITH` clause a `SELECT` reads its declared common table
    /// expressions through, each name meaning its innermost declaration and
    /// the clauses kept outermost first, so a declaration reads those around
    /// it. A declaration the scope cannot read fails the whole clause, so its
    /// name never reaches a table.
    fn visible_ctes(&self) -> Option<sqlparser::ast::With> {
        use sqlparser::ast::{With, helpers::attached_token::AttachedToken};

        let mut seen = Vec::new();
        let mut kept = Vec::new();
        for (ctes, _) in self.declared.iter().rev() {
            let names = ctes.iter().map(|cte| folded_ident(&cte.alias.name)).collect::<Vec<_>>();
            let unseen = ctes
                .iter()
                .zip(&names)
                .filter(|(_, name)| !seen.contains(*name))
                .map(|(cte, _)| cte.clone())
                .collect::<Vec<_>>();
            seen.extend(names);
            kept.push(unseen);
        }
        let recursive = self.declared.iter().any(|(_, recursive)| *recursive);
        let cte_tables = kept.into_iter().rev().flatten().collect::<Vec<_>>();
        (!cte_tables.is_empty())
            .then(|| With { with_token: AttachedToken::empty(), recursive, cte_tables })
    }

    /// What `read` answers in the scope of the entered `SELECT`s. Each one's
    /// scope is built from the `SELECT` alone, without the `WITH` clauses of
    /// the queries around it, so inside one a failure to resolve answers
    /// `unresolved` and the translation of the query reports it.
    ///
    /// # Errors
    ///
    /// Returns the refusal `read` raises outside every entered `SELECT`.
    fn scoped<R>(
        &self,
        unresolved: R,
        read: impl FnOnce(&TranslationContext<'_, DB>) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let call_types =
            self.entered.last().map_or(&self.call_types, |(_, _, call_types)| call_types);
        let answer = within(&self.entered, self.schema, self.options, |options| {
            if call_types.keeps_none() {
                read(options)
            } else {
                read(&options.with_call_types(call_types))
            }
        });
        if self.entered.is_empty() { answer } else { Ok(answer.unwrap_or(unresolved)) }
    }
}

/// What `read` answers in `options` nested in the scope of each of `entered`,
/// outermost first.
///
/// # Errors
///
/// Returns the error building a scope or `read` raises.
fn within<DB: sql_traits::traits::DatabaseLike, R>(
    entered: &[(Query, Rc<DefinitionAnswers>, CallTypes)],
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    read: impl FnOnce(&TranslationContext<'_, DB>) -> Result<R, Error>,
) -> Result<R, Error> {
    let Some(((query, answers, _), inner)) = entered.split_first() else { return read(options) };
    let scope = ColumnScope::from_query(query, schema, IdentifierCase::AsWritten)?;
    let whole_rows = query
        .body
        .as_select()
        .map(|select| WholeRow::of_relations(&select.from))
        .unwrap_or_default();
    let scoped = options.with_select_scope(&scope, &whole_rows).with_answers(answers);
    within(inner, schema, &scoped, read)
}

/// The conversion PostgreSQL applies to an argument through the nonempty
/// `steps`, carrying it to the type the last step reaches. Only the input of
/// a literal, a relabelling or function cast, a domain read as its base and a
/// domain's check are answered, and any other step leaves the coercion
/// unanswered.
fn argument_coercion<'s, DB: sql_traits::traits::DatabaseLike>(
    steps: &[CoercionStep<CastHandle<'s, DB>, CatalogType>],
    schema: &'s DB,
) -> Option<Coercion<CastHandle<'s, DB>, CatalogType>> {
    let mut target = None;
    for step in steps {
        target = Some(match step {
            CoercionStep::LiteralInput { type_name } => type_name.clone(),
            CoercionStep::Relabel(cast) | CoercionStep::Function(cast) => {
                cast.target_type(schema).into_owned()
            }
            CoercionStep::DomainToBase { base } => base.clone(),
            CoercionStep::DomainCheck { .. } => target?,
            _ => return None,
        });
    }
    Some(Coercion { target: target?, steps: steps.to_vec() })
}

/// The domain `data_type` names in `schema`, as a catalog type.
fn domain_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DataType,
    schema: &DB,
) -> Option<CatalogType> {
    let DataType::Custom(name, modifiers) = data_type else { return None };
    let target = crate::impls::object_name::lookup_target(name)?;
    schema.type_facts(target.clone())?.domain()?;
    modifiers.is_empty().then(|| CatalogType::new(&target))
}

/// The type name PostgreSQL's resolution reads for `operand`, a column of a
/// domain read as the domain, whose conversion to its base type is a step of
/// its own.
///
/// # Errors
///
/// Returns a reference's scope refusal.
fn declared_type_name<'e, DB: sql_traits::traits::DatabaseLike>(
    operand: &'e Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Cow<'e, str>>, Error> {
    let domain = match unnest(operand) {
        reference @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_)) => {
            declared_in_scope(
                reference,
                schema,
                options,
                |column| column.domain().map(|domain| domain.spelled(schema).to_string()),
                |_, _, _| Ok(None),
            )?
        }
        _ => None,
    };
    match domain {
        Some(domain) => Ok(Some(Cow::Owned(domain))),
        None => type_name(operand, schema, options),
    }
}

/// The operand type PostgreSQL's operator resolution reads for an operand
/// whose type is `name`, an untyped literal for a bare string or `NULL`.
fn operand_type(name: Option<&str>) -> OperandType<'_> {
    match name {
        None => OperandType::Unknown,
        Some(UNKNOWN) => OperandType::UntypedLiteral,
        Some(name) => OperandType::Known { type_name: TargetName::new(name, false), typmod: None },
    }
}

/// The operator PostgreSQL selects for `operator` between operands of the types
/// `left` and `right`, with the conversion of each.
///
/// An operand passed as it is takes no conversion, and one whose steps name a
/// catalog type leaves the operator unanswered.
fn operator_between<'s, DB: sql_traits::traits::DatabaseLike>(
    operator: &BinaryOperator,
    left: Option<&str>,
    right: Option<&str>,
    schema: &'s DB,
) -> Option<OperatorCoercions<OperatorHandle<'s, DB>, CastHandle<'s, DB>, CatalogType>> {
    let resolution = schema.resolve_operator(
        TargetName::new(&operator.to_string(), false),
        Some(operand_type(left)),
        operand_type(right),
        IdentifierCase::AsWritten,
    );
    let OperatorResolution::Selected(selected) = resolution else { return None };
    let coercion = |evidence: &OperandEvidence<'s, DB>| {
        match evidence.conversion() {
            [] => Some(None),
            steps => argument_coercion(steps, schema).map(Some),
        }
    };
    Some(OperatorCoercions {
        operator: OperatorHandle::new(selected.operator()),
        left: coercion(selected.left()?)?,
        right: coercion(selected.right())?,
    })
}

/// The type PostgreSQL gives `expr`, as far as the statement settles it.
///
/// # Errors
///
/// Returns the refusal a reference in `expr` raises when its scope cannot be
/// read.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn expression_type<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Type<CatalogType>>, Error> {
    Ok(expression_evaluation(expr, schema, options)?.ty().cloned())
}

/// The outcomes PostgreSQL permits for `expr` in the statement's scope.
///
/// # Errors
///
/// Returns a reference's scope refusal.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn expression_evaluation<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Evaluation<CatalogType>, Error> {
    options.kept_answer(
        expr,
        schema,
        |answers| &answers.evaluations,
        || {
            ScopeContext::new(schema, options).reading(&[expr], |context| {
                evaluate(expr, &PostgreSqlDialect {}, context, &Guarantees::new())
            })
        },
    )
}

/// The operands of `left op right` with each bare string literal PostgreSQL's
/// operator resolution reads as an interval, a date, a timestamp or a time
/// typed as it reads it, an interval as an `INTERVAL` literal and the others
/// as a cast. `None` when no operand is such a literal or the operator does
/// not resolve in the statement's scope.
///
/// # Errors
///
/// Returns a reference's scope refusal.
pub(crate) fn typed_literal_operands<DB: sql_traits::traits::DatabaseLike>(
    (left, op, right): (&Expr, &BinaryOperator, &Expr),
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(Expr, Expr)>, Error> {
    let literal = |operand: &Expr| {
        matches!(operand, Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(_), .. }))
    };
    if !literal(left) && !literal(right) {
        return Ok(None);
    }
    let expression = Expr::BinaryOp {
        left: Box::new(left.clone()),
        op: op.clone(),
        right: Box::new(right.clone()),
    };
    let mut context = ScopeContext::new(schema, options);
    let Some(resolution) = context.operator_coercions(&expression)? else { return Ok(None) };
    let typed = |operand: &Expr, coercion: Option<&Coercion<CastHandle<'_, DB>, CatalogType>>| {
        match coercion.and_then(|coercion| coercion.steps.first())? {
            CoercionStep::LiteralInput {
                type_name:
                    Type::Builtin(
                        read_as @ (BuiltinType::Date
                        | BuiltinType::Timestamp(_)
                        | BuiltinType::TimestampTz(_)
                        | BuiltinType::Time(_)),
                    ),
            } => {
                Some(Expr::Cast {
                    kind: CastKind::DoubleColon,
                    expr: Box::new(operand.clone()),
                    data_type: parse_type_name(&read_as.to_string())?,
                    format: None,
                })
            }
            CoercionStep::LiteralInput { type_name: Type::Builtin(BuiltinType::Interval(_)) } => {
                Some(Expr::Interval(Interval {
                    value: Box::new(operand.clone()),
                    leading_field: None,
                    leading_precision: None,
                    last_field: None,
                    fractional_seconds_precision: None,
                }))
            }
            _ => None,
        }
    };
    let typed_left = literal(left).then(|| typed(left, resolution.left.as_ref())).flatten();
    let typed_right = literal(right).then(|| typed(right, resolution.right.as_ref())).flatten();
    if typed_left.is_none() && typed_right.is_none() {
        return Ok(None);
    }
    Ok(Some((
        typed_left.unwrap_or_else(|| left.clone()),
        typed_right.unwrap_or_else(|| right.clone()),
    )))
}

/// The operands PostgreSQL reads as the type of the operands beside them, where
/// the replica stores that type as something other than the text at hand: a
/// literal, a bound parameter, a date or timestamp beside a wider one, and a
/// number beside one held in minor units.
struct OperandTypes<'e, 's, 'o, 'c, DB: sql_traits::traits::DatabaseLike> {
    schema: &'s DB,
    options: &'o TranslationContext<'c, DB>,
    /// Each such operand with a type PostgreSQL converts it to, in the order
    /// it does.
    typed: Vec<(&'e Expr, DataType)>,
}

impl<'e, DB: sql_traits::traits::DatabaseLike> OperandTypes<'e, '_, '_, '_, DB> {
    /// Whether `operand` is a string literal, or a parameter of no declared
    /// type, parenthesized or not.
    fn is_untyped(&self, operand: &Expr) -> bool {
        is_untyped_operand(operand, self.options)
    }

    /// [`base_builtin_type`] in the scope of these operands.
    fn type_of(&self, operand: &Expr) -> Option<BuiltinType> {
        base_builtin_type(operand, self.schema, self.options)
    }

    /// Types each untyped operand of `operands` as `ty`, a parameter only
    /// where it converts what the caller binds.
    fn settle(&mut self, operands: impl Iterator<Item = &'e Expr>, ty: BuiltinType) {
        if !matches!(
            ty,
            BuiltinType::Uuid
                | BuiltinType::Boolean
                | BuiltinType::Bytea
                | BuiltinType::Date
                | BuiltinType::Time(_)
                | BuiltinType::TimeTz(_)
                | BuiltinType::Timestamp(_)
                | BuiltinType::TimestampTz(_)
                | BuiltinType::Numeric(_)
        ) {
            return;
        }
        let Some(data_type) = parse_type_name(&ty.to_string()) else { return };
        let converts_parameters =
            ty == BuiltinType::Uuid && is_blob_uuid_representation(self.options);
        for operand in operands {
            if self.is_untyped(operand)
                && (converts_parameters || !is_bound_parameter(unnest(operand)))
            {
                self.typed.push((operand, data_type.clone()));
            }
        }
    }

    /// The type `operand` is read as once the types settled so far are written
    /// on it.
    fn settled_type(&self, operand: &Expr) -> Option<BuiltinType> {
        match self.typed.iter().rev().find(|(typed, _)| core::ptr::eq(*typed, operand)) {
            Some((_, data_type)) => builtin_type(data_type),
            None if self.is_untyped(operand) => None,
            None => self.type_of(operand),
        }
    }

    /// Types each date and timestamp of `operands` as the widest of them.
    ///
    /// The request's zone has one fixed offset, so the conversion keeps both
    /// the equality and the order of the values it is applied to.
    fn widened(&mut self, operands: impl Iterator<Item = &'e Expr>) {
        let mut temporal: Vec<(&Expr, TemporalLiteralKind)> = Vec::new();
        let mut widest: Option<(TemporalLiteralKind, BuiltinType)> = None;
        for operand in operands {
            let Some(ty) = self.settled_type(operand) else { continue };
            let Some(kind) = TemporalLiteralKind::of_builtin(ty) else { return };
            temporal.push((operand, kind));
            if widest.is_none_or(|(widest, _)| widest.widens_to(kind)) {
                widest = Some((kind, ty));
            }
        }
        let Some((widest, ty)) = widest else { return };
        temporal.retain(|(_, kind)| kind.widens_to(widest));
        if temporal.is_empty() {
            return;
        }
        let Some(data_type) = parse_type_name(&ty.pg_type().to_string()) else { return };
        self.typed.extend(temporal.into_iter().map(|(operand, _)| (operand, data_type.clone())));
    }

    /// Types each number of `operands` at the finest scale among them, where
    /// one of them is held in minor units.
    fn scaled(&mut self, operands: impl Iterator<Item = &'e Expr> + Clone) {
        let mut numeric = false;
        for operand in operands.clone() {
            if is_null_literal(operand) || is_bound_parameter(unnest(operand)) {
                continue;
            }
            let Some(ty) = self.settled_type(operand).filter(|ty| is_number(*ty)) else { return };
            numeric |= matches!(ty, BuiltinType::Numeric(_));
        }
        if !numeric {
            return;
        }
        let numbers: Vec<(&Expr, Option<NumberForm>)> = operands
            .filter(|operand| !is_null_literal(operand))
            .map(|operand| (operand, NumberForm::of(operand, self.schema, self.options)))
            .collect();
        let forms = || numbers.iter().filter_map(|(_, form)| *form);
        if !forms().any(NumberForm::is_minor_units) {
            return;
        }
        let scale = forms().map(|form| form.places).max().unwrap_or(0);
        self.typed.extend(
            numbers
                .iter()
                .filter(|(_, form)| form.and_then(|form| form.held) != Some(scale))
                .map(|(operand, _)| (*operand, numeric_of_scale(scale))),
        );
    }

    /// Types each number of `operands` held in minor units as the widest float
    /// among them, which PostgreSQL converts a `numeric` beside a float to.
    fn floated(&mut self, operands: impl Iterator<Item = &'e Expr> + Clone) {
        let mut float = None;
        for operand in operands.clone() {
            match self.settled_type(operand) {
                Some(BuiltinType::DoublePrecision) => float = Some(DataType::DoublePrecision),
                Some(BuiltinType::Real) if float.is_none() => float = Some(DataType::Real),
                _ => {}
            }
        }
        let Some(float) = float else { return };
        let held: Vec<(&Expr, DataType)> = operands
            .filter(|operand| matches!(self.settled_type(operand), Some(BuiltinType::Numeric(_))))
            .filter(|operand| held_scale(operand, self.schema, self.options).is_some())
            .map(|operand| (operand, float.clone()))
            .collect();
        self.typed.extend(held);
    }

    /// The scale of the minor units the rows of `query` hold at `position`,
    /// where `field` they are compared with is a float. `None` where the rows
    /// are no `numeric` or hold plain values.
    ///
    /// # Errors
    ///
    /// Refuses `numeric` rows of no single scale.
    fn rows_scale_beside_float(
        &self,
        field: &Expr,
        query: &Query,
        position: usize,
    ) -> Result<Option<u32>, Error> {
        let Self { schema, options, .. } = *self;
        if !is_float(self.type_of(field))
            || !matches!(
                query_output_type(query, position, schema, options),
                Some(BuiltinType::Numeric(_))
            )
        {
            return Ok(None);
        }
        let Ok(Some(scale)) = query_output(
            query,
            position,
            schema,
            options,
            |column| Some(minor_unit_scale(column.data_type(), schema).unwrap_or(0)),
            |expression, schema, options| {
                Ok(Some(held_scale(expression, schema, options).unwrap_or(0)))
            },
            &|_, arms: Vec<Option<u32>>| {
                let mut arms = arms.into_iter();
                let first = arms.next()??;
                arms.all(|arm| arm == Some(first)).then_some(first)
            },
        ) else {
            return Err(Error::forward_refusal(format!(
                "the scale of the NUMERIC rows of ({query}) compared with `{field}` is not \
                 settled. Cast the column the subquery answers to DOUBLE PRECISION."
            )));
        };
        Ok((scale > 0).then_some(scale))
    }

    /// The form of `field`, that of the rows of `query` at `position` it is
    /// compared with, and the scale both are compared at. `None` where neither
    /// is held in minor units.
    ///
    /// # Errors
    ///
    /// Refuses rows of no single form beside a field held in minor units.
    fn scale_beside_rows(
        &self,
        field: &Expr,
        query: &Query,
        position: usize,
    ) -> Result<Option<(Option<NumberForm>, NumberForm, u32)>, Error> {
        let Self { schema, options, .. } = *self;
        let field_type = if self.is_untyped(field) {
            None
        } else {
            let Some(ty) = self.type_of(field).filter(|ty| is_number(*ty)) else {
                return Ok(None);
            };
            Some(ty)
        };
        let Some(rows_type) =
            query_output_type(query, position, schema, options).filter(|ty| is_number(*ty))
        else {
            return Ok(None);
        };
        if ![field_type, Some(rows_type)]
            .into_iter()
            .flatten()
            .any(|ty| matches!(ty, BuiltinType::Numeric(_)))
        {
            return Ok(None);
        }
        let form = NumberForm::of(field, schema, options);
        let rows = query_output(
            query,
            position,
            schema,
            options,
            |column| {
                let scale = minor_unit_scale(column.data_type(), schema).unwrap_or(0);
                Some(NumberForm { held: Some(scale), places: scale })
            },
            |expression, schema, options| Ok(NumberForm::of(expression, schema, options)),
            &|_, arms: Vec<Option<NumberForm>>| {
                let mut arms = arms.into_iter();
                let first = arms.next()??;
                arms.try_fold(first, |form, arm| form.beside(arm?))
            },
        )?;
        let Some(rows) = rows else {
            if form.is_some_and(NumberForm::is_minor_units) {
                return Err(Error::forward_refusal(format!(
                    "`{field}` is held as an INTEGER of minor units, and the scale of the rows of \
                     ({query}) it is compared with is not settled. Cast the column the subquery \
                     answers to a declared NUMERIC."
                )));
            }
            return Ok(None);
        };
        Ok((rows.is_minor_units() || form.is_some_and(NumberForm::is_minor_units))
            .then(|| (form, rows, form.map_or(0, |form| form.places).max(rows.places))))
    }

    /// Reads `subject` compared with each of `others` on its own, a row field
    /// by field.
    fn compared(&mut self, subject: &'e Expr, others: &[&'e Expr]) {
        if let Expr::Tuple(fields) = unnest(subject) {
            if let [other] = others
                && let Expr::Subquery(query) = unnest(other)
            {
                return self.beside_rows(subject, query);
            }
            for (position, field) in fields.iter().enumerate() {
                let beside: Vec<&Expr> = others
                    .iter()
                    .filter_map(|other| {
                        let Expr::Tuple(others) = unnest(other) else { return None };
                        (others.len() == fields.len()).then(|| &others[position])
                    })
                    .collect();
                self.compared(field, &beside);
            }
            return;
        }
        self.settled(subject, others);
        let operands = core::iter::once(subject).chain(others.iter().copied());
        self.widened(operands.clone());
        self.scaled(operands.clone());
        self.floated(operands);
    }

    /// Types each untyped operand among `subject` and `others` as the operand
    /// it is compared with.
    fn settled(&mut self, subject: &'e Expr, others: &[&'e Expr]) {
        if !self.is_untyped(subject) {
            if others.iter().any(|other| self.is_untyped(other))
                && let Some(ty) = self.type_of(subject)
            {
                self.settle(others.iter().copied(), ty);
            }
            return;
        }
        let mut types = others
            .iter()
            .filter(|other| !self.is_untyped(other))
            .filter_map(|other| self.type_of(other));
        if let Some(ty) = types.next()
            && types.all(|other| other == ty)
        {
            self.settle(core::iter::once(subject).chain(others.iter().copied()), ty);
        }
    }

    /// Reads `subject` compared with the rows of `query`, a row field by
    /// field.
    fn beside_rows(&mut self, subject: &'e Expr, query: &Query) {
        let fields = match unnest(subject) {
            Expr::Tuple(fields) => fields.as_slice(),
            _ => core::slice::from_ref(subject),
        };
        for (position, field) in fields.iter().enumerate() {
            if self.is_untyped(field) {
                if let Some(ty) = query_output_type(query, position, self.schema, self.options) {
                    self.settle(core::iter::once(field), ty);
                }
            } else if let Some(kind) = self.type_of(field).and_then(TemporalLiteralKind::of_builtin)
                && let Some(ty) = query_output_type(query, position, self.schema, self.options)
                && TemporalLiteralKind::of_builtin(ty).is_some_and(|rows| kind.widens_to(rows))
                && let Some(data_type) = parse_type_name(&ty.to_string())
            {
                self.typed.push((field, data_type));
            }
            if is_float(query_output_type(query, position, self.schema, self.options))
                && held_scale(field, self.schema, self.options).is_some()
            {
                self.typed.push((field, DataType::DoublePrecision));
            }
            // The rows' own conversion raises the refusal.
            if let Ok(Some((form, _, scale))) = self.scale_beside_rows(field, query, position)
                && form.and_then(|form| form.held) != Some(scale)
            {
                self.typed.push((field, numeric_of_scale(scale)));
            }
        }
    }

    /// Reads `operands` brought to the one type PostgreSQL joins them into.
    fn joined(&mut self, operands: impl Iterator<Item = &'e Expr> + Clone) {
        self.settled_together(operands.clone());
        self.widened(operands.clone());
        self.floated(operands);
    }

    /// Types each untyped operand of `operands` as the one type the others
    /// have in common.
    fn settled_together(&mut self, operands: impl Iterator<Item = &'e Expr> + Clone) {
        if !operands.clone().any(|operand| self.is_untyped(operand)) {
            return;
        }
        let names: Vec<String> = operands
            .clone()
            .filter(|operand| !self.is_untyped(operand))
            .filter_map(|operand| Some(self.type_of(operand)?.to_string()))
            .collect();
        let names: Vec<Option<&str>> = names.iter().map(|name| Some(name.as_str())).collect();
        let common = self.schema.common_type_name(&names);
        let common = common.and_then(|name| builtin_type(&parse_type_name(&name)?));
        let Some(ty) = common else { return };
        self.settle(operands, ty.pg_type());
    }

    /// Reads the operands `node` compares or joins.
    fn read(&mut self, node: &'e Expr) {
        match node {
            Expr::BinaryOp { left, op, right } if is_comparison(op) => {
                if matches!(unnest(left), Expr::Tuple(_)) {
                    self.compared(left, &[&**right]);
                } else {
                    // The operator's own translation widens a date and
                    // scales a number.
                    self.settled(left, &[&**right]);
                }
            }
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                self.compared(left, &[&**right]);
            }
            Expr::Between { expr, low, high, .. } => self.compared(expr, &[&**low, &**high]),
            Expr::In { expr, target: InTarget::List(list), .. } => {
                self.compared(expr, &list.iter().collect::<Vec<_>>());
            }
            Expr::AnyOp { left, compare_op, right, .. }
            | Expr::AllOp { left, compare_op, right }
                if is_comparison(compare_op) =>
            {
                if let Expr::Array(array) = unnest(right) {
                    self.joined(array.elem.iter());
                    self.compared(left, &array.elem.iter().collect::<Vec<_>>());
                }
            }
            Expr::Case { operand, conditions, else_result, .. } => {
                if let Some(operand) = operand {
                    let compared: Vec<&Expr> =
                        conditions.iter().map(|arm| &arm.condition).collect();
                    self.compared(operand, &compared);
                }
                self.joined(conditions.iter().map(|arm| &arm.result).chain(else_result.as_deref()));
            }
            Expr::Function(call) => {
                if let Some(arguments) = plain_catalog_function_args(call, "nullif") {
                    if let [left, right] = arguments.args.as_slice()
                        && let Some((left, right)) =
                            function_arg_expr(left).zip(function_arg_expr(right))
                    {
                        // The call answers its first operand unconverted.
                        self.settled(left, &[right]);
                    }
                } else if let Some(arguments) = ["coalesce", "greatest", "least"]
                    .into_iter()
                    .find_map(|name| plain_catalog_function_args(call, name))
                {
                    self.joined(arguments.args.iter().filter_map(function_arg_expr));
                }
            }
            _ => {}
        }
    }

    /// `operand` with the types read written on the operands in it.
    fn written(&self, operand: &Expr) -> Expr {
        let typed = self.typed.iter().filter(|(typed, _)| core::ptr::eq(*typed, operand)).fold(
            None,
            |typed: Option<Expr>, (_, data_type)| {
                Some(typed_operand(typed.as_ref().unwrap_or(operand), data_type))
            },
        );
        match typed {
            Some(typed) => typed,
            None if matches!(operand, Expr::Tuple(_) | Expr::Nested(_) | Expr::Array(_)) => {
                map_expr_children(operand, &|child| self.written(child))
            }
            None => operand.clone(),
        }
    }
}

/// Whether `operand` is a string literal, or a parameter of no declared type,
/// parenthesized or not.
pub(crate) fn is_untyped_operand<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    options: &TranslationContext<'_, DB>,
) -> bool {
    matches!(unnest(operand), Expr::Value(value)
        if string_literal_text(&value.value).is_some()
            || (matches!(value.value, Value::Placeholder(_))
                && options.parameter_type(&value.value).is_none()))
}

/// The built-in type of `operand`, read under its domain and without its
/// modifier, `None` where the scope does not settle it.
pub(crate) fn base_builtin_type<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<BuiltinType> {
    let context = ScopeContext::new(schema, options);
    let read = |operand: &Expr| {
        let ty = expression_type(operand, schema, options).ok().flatten()?;
        let builtin = ty.base(&context).builtin()?.pg_type();
        (builtin != BuiltinType::Unknown).then_some(builtin)
    };
    // An untyped parameter leaves the construct holding it without a type.
    read(operand).or_else(|| read(&typed_beside_operands(operand, schema, options)?))
}

/// The built-in type of the column `query` answers at `position`, without its
/// modifier.
fn query_output_type<DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    position: usize,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<BuiltinType> {
    let name = query_output(
        query,
        position,
        schema,
        options,
        |column| Some(crate::impls::expression_type::declared_type_name(column, schema)),
        |expression, schema, options| {
            // Arithmetic has a type only the evaluator settles.
            Ok(owned_type_name(expression, schema, options)?.or_else(|| {
                base_builtin_type(expression, schema, options).map(|ty| ty.to_string())
            }))
        },
        &arms_common_type(schema),
    )
    .ok()
    .flatten()?;
    Some(builtin_type(&parse_type_name(&name)?)?.pg_type())
}

/// How the replica holds a number.
#[derive(Clone, Copy)]
struct NumberForm {
    /// The scale of the integer it is held as, `None` for a plain decimal.
    held: Option<u32>,
    /// The most decimal places it has.
    places: u32,
}

impl NumberForm {
    /// The form of `expr`, `None` where the statement does not settle it.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        expr: &Expr,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Option<Self> {
        if let Some(number) = numeric_literal_value(expr) {
            let places = number.to_string().split_once('.').map_or(0, |(_, places)| places.len());
            return Some(Self { held: None, places: u32::try_from(places).ok()? });
        }
        let held = scale_of(expr, schema, options);
        let places = match held {
            Some(scale) => scale,
            None => numeric_scale(expr, schema, options).ok().flatten()?,
        };
        Some(Self { held, places })
    }

    /// Whether the replica holds other digits than PostgreSQL shows.
    fn is_minor_units(self) -> bool {
        self.held.is_some_and(|scale| scale > 0)
    }

    /// The one form of a column answering both `self` and `other`.
    fn beside(self, other: Self) -> Option<Self> {
        let held = if self.held == other.held {
            self.held
        } else if self.is_minor_units() || other.is_minor_units() {
            return None;
        } else {
            None
        };
        Some(Self { held, places: self.places.max(other.places) })
    }
}

/// Whether `ty` is a float, which the replica holds as a REAL.
pub(crate) fn is_float(ty: Option<BuiltinType>) -> bool {
    matches!(ty, Some(BuiltinType::Real | BuiltinType::DoublePrecision))
}

/// Whether a value of `ty` compares with a `numeric` as one.
fn is_number(ty: BuiltinType) -> bool {
    matches!(
        ty,
        BuiltinType::Smallint
            | BuiltinType::Integer
            | BuiltinType::Bigint
            | BuiltinType::Numeric(_)
    )
}

/// Whether `operand` is `NULL`, or `NULL::numeric` as PostgreSQL's catalog
/// writes it, parenthesized or not.
pub(crate) fn is_null_literal(operand: &Expr) -> bool {
    match unnest(operand) {
        Expr::Value(value) => value.value == Value::Null,
        Expr::Cast { data_type: DataType::Numeric(ExactNumberInfo::None), expr, .. } => {
            is_null_literal(expr)
        }
        _ => false,
    }
}

/// The widest `numeric` of `scale` the replica holds.
fn numeric_of_scale(scale: u32) -> DataType {
    DataType::Numeric(ExactNumberInfo::PrecisionAndScale(MAX_NUMERIC_PRECISION, i64::from(scale)))
}

/// What brings a column of a subquery to the type of the field it is compared
/// with.
pub(crate) enum RowConversion {
    /// A date or timestamp to the wider kind of the field.
    Temporal { held: TemporalLiteralKind, wider: TemporalLiteralKind },
    /// A number to minor units of `scale`, from those of `held` or from a plain
    /// decimal.
    MinorUnits { held: Option<u32>, scale: u32 },
    /// A number held in minor units of `held` to a float.
    Float { held: u32 },
}

/// For each field of `subject`, compared with the rows of `query`, the
/// conversion PostgreSQL's comparison applies to the rows. `None` when it
/// converts none.
///
/// # Errors
///
/// Refuses rows of no settled scale beside a number held in minor units.
pub(crate) fn converted_rows<DB: sql_traits::traits::DatabaseLike>(
    subject: &Expr,
    query: &Query,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Vec<Option<RowConversion>>>, Error> {
    let operands = OperandTypes { schema, options, typed: Vec::new() };
    let fields = match unnest(subject) {
        Expr::Tuple(fields) => fields.as_slice(),
        _ => core::slice::from_ref(subject),
    };
    let temporal = |position: usize, field: &Expr| {
        let wider = TemporalLiteralKind::of_builtin(operands.type_of(field)?)?;
        let held = query_output_type(query, position, schema, options)?;
        let held = TemporalLiteralKind::of_builtin(held)?;
        held.widens_to(wider).then_some(RowConversion::Temporal { held, wider })
    };
    let conversions = fields
        .iter()
        .enumerate()
        .map(|(position, field)| {
            if let Some(conversion) = temporal(position, field) {
                return Ok(Some(conversion));
            }
            if let Some(held) = operands.rows_scale_beside_float(field, query, position)? {
                return Ok(Some(RowConversion::Float { held }));
            }
            Ok(operands.scale_beside_rows(field, query, position)?.and_then(|(_, rows, scale)| {
                (rows.held != Some(scale))
                    .then_some(RowConversion::MinorUnits { held: rows.held, scale })
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(conversions.iter().any(Option::is_some).then_some(conversions))
}

/// `operand` typed as `data_type`.
pub(crate) fn typed_operand(operand: &Expr, data_type: &DataType) -> Expr {
    // PostgreSQL stores a boolean literal as the constant it reads.
    if matches!(data_type, DataType::Boolean)
        && let Expr::Value(value) = unnest(operand)
        && let Some(boolean) = string_literal_text(&value.value).and_then(parse_bool)
    {
        return Expr::Value(Value::Boolean(boolean).with_empty_span());
    }
    if matches!(data_type, DataType::Numeric(ExactNumberInfo::None))
        && let Some(number) = numeric_literal_value(operand)
        && !number.is_nan()
        && !number.is_infinite()
    {
        let digits = number_literal(&number.clone().abs().to_string());
        return if number.is_negative() {
            Expr::UnaryOp { op: UnaryOperator::Minus, expr: Box::new(digits) }
        } else {
            digits
        };
    }
    Expr::Cast {
        kind: CastKind::DoubleColon,
        expr: Box::new(unnest(operand).clone()),
        data_type: data_type.clone(),
        format: None,
    }
}

/// `node` with each operand PostgreSQL reads as the type of the operands beside
/// it typed as that type, see [`OperandTypes`]. `None` when `node` holds none.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn typed_beside_operands<DB: sql_traits::traits::DatabaseLike>(
    node: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<Expr> {
    let mut operands = OperandTypes { schema, options, typed: Vec::new() };
    operands.read(node);
    (!operands.typed.is_empty())
        .then(|| map_expr_children(node, &|operand| operands.written(operand)))
}

/// `expression` with each call and `CASE` its arithmetic is over typed as
/// [`typed_beside_operands`] types it. `None` when it holds none.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn typed_in_arithmetic<DB: sql_traits::traits::DatabaseLike>(
    expression: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<Expr> {
    match unnest(expression) {
        call @ (Expr::Case { .. } | Expr::Function(_)) => {
            typed_beside_operands(call, schema, options)
        }
        Expr::UnaryOp { op: op @ (UnaryOperator::Minus | UnaryOperator::Plus), expr } => {
            let expr = Box::new(typed_in_arithmetic(expr, schema, options)?);
            Some(Expr::UnaryOp { op: *op, expr })
        }
        Expr::BinaryOp {
            left,
            op:
                op @ (BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Modulo),
            right,
        } => {
            let typed = [left, right].map(|operand| typed_in_arithmetic(operand, schema, options));
            if typed.iter().all(Option::is_none) {
                return None;
            }
            let [typed_left, typed_right] = typed;
            Some(Expr::BinaryOp {
                left: typed_left.map_or_else(|| left.clone(), Box::new),
                op: op.clone(),
                right: typed_right.map_or_else(|| right.clone(), Box::new),
            })
        }
        _ => None,
    }
}

/// `subject`, compared with the rows of `query`, with each operand in it typed
/// as [`typed_beside_operands`] types one.
/// `None` when `subject` holds none.
///
/// The scope of `query` is found by the node itself, so the comparison is not
/// rebuilt around a copy of it.
pub(crate) fn typed_beside_rows<DB: sql_traits::traits::DatabaseLike>(
    subject: &Expr,
    query: &Query,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<Expr> {
    let mut operands = OperandTypes { schema, options, typed: Vec::new() };
    operands.beside_rows(subject, query);
    (!operands.typed.is_empty()).then(|| operands.written(subject))
}

/// Normalizes literal casts in the expression's own scope.
pub(crate) fn bare_literals<DB: sql_traits::traits::DatabaseLike>(
    expression: Expr,
    destination: Option<&DataType>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    sqlparser_expr_eval::bare_literals(
        expression,
        destination,
        &mut ScopeContext::new(schema, options),
    )
}

/// `node` with each spelling PostgreSQL stores alike written one way and
/// without the parentheses its SQL does not need, as either catalog holds it.
pub(crate) fn stored_spelling<N: sql_traits::utils::walk::WalkMut>(node: N) -> N {
    sqlparser_expr_eval::minimal_parentheses(sqlparser_expr_eval::stored_forms(node))
}

/// Whether `expr` may hold an infinity once SQLite's date functions read it.
/// Text holds none in PostgreSQL but reads as one here, and so may a value of
/// a type the statement does not settle.
pub(crate) fn may_hold_infinity<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> bool {
    use sql_values::postgres::BuiltinType::{
        Bigint, Date, DoublePrecision, Integer, Interval, Numeric, Real, Smallint, Time, TimeTz,
        Timestamp, TimestampTz, Unknown,
    };
    let Ok(evaluation) = expression_evaluation(expr, schema, options) else {
        return true;
    };
    let modelled = matches!(
        evaluation.ty(),
        Some(Type::Builtin(
            Unknown
                | Date
                | Time(_)
                | TimeTz(_)
                | Timestamp(_)
                | TimestampTz(_)
                | Interval(_)
                | Smallint
                | Integer
                | Bigint
                | Numeric(_)
                | Real
                | DoublePrecision
        ))
    );
    !evaluation.is_always_null() && (!modelled || evaluation.may_be_infinite())
}

/// Always `value`.
fn boolean(value: bool) -> Evaluation<CatalogType> {
    Evaluation::known(PgValue::Boolean(value), Type::Builtin(BuiltinType::Boolean))
}

/// The evaluator builtin named by a call.
fn builtin(function: &Function) -> Option<Builtin> {
    let name = crate::impls::object_name::postgres_catalog_function_name(&function.name)?;
    Builtin::from_postgres_name(&name)
}

/// The scope a condition the acting role decides is read in, the
/// translation's scope where a node standing for a parameter or a call reads
/// what `bound` answers, a session read the replica answers with a literal
/// reads that literal, a subquery selecting from nothing returns its one
/// row, and an `OR` and each `AND` term of it run left to right.
pub(crate) struct DecidingContext<'d, 'c, DB: sql_traits::traits::DatabaseLike> {
    scope: ScopeContext<'d, 'd, 'c, DB>,
    bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
}

impl<'d, 'c, DB: sql_traits::traits::DatabaseLike> DecidingContext<'d, 'c, DB> {
    /// The deciding scope of `schema` under `options`, where `bound` answers
    /// what a node standing for a parameter or a call reads.
    pub(crate) fn new(
        schema: &'d DB,
        options: &'d TranslationContext<'c, DB>,
        bound: &'d dyn Fn(&Expr) -> Option<&'d Expr>,
    ) -> Self {
        Self { scope: ScopeContext::new(schema, options), bound }
    }

    /// What `read` answers in this scope, each call `roots` make typed once.
    pub(crate) fn reading<R>(&mut self, roots: &[&Expr], read: impl FnOnce(&mut Self) -> R) -> R {
        let outside = self.scope.keep_calls_of(roots);
        let answer = read(self);
        self.scope.restore_kept_calls(outside);
        answer
    }

    /// What `node`, which stands for `read`, evaluates to, `read` cast to the
    /// type `node` casts to as PostgreSQL converts an argument to its
    /// parameter's type.
    fn bound_evaluation(
        &mut self,
        node: &Expr,
        read: &Expr,
    ) -> Result<Evaluation<CatalogType>, Error> {
        let converted;
        let read = match node {
            Expr::Cast { kind, data_type, format, .. } => {
                converted = Expr::Cast {
                    kind: kind.clone(),
                    expr: Box::new(read.clone()),
                    data_type: data_type.clone(),
                    format: format.clone(),
                };
                &converted
            }
            _ => read,
        };
        evaluate(read, &PostgreSqlDialect {}, self, &Guarantees::new())
    }

    /// The literal the session read `node` answers on every request the
    /// replica serves, and a text never `NULL` and never raising for a read
    /// of PostgreSQL's own setting every role reads.
    fn session_answer(&self, node: &Expr) -> Option<Evaluation<CatalogType>> {
        let read = session_variable::session_read(node)?;
        // A read the replica cannot answer stays, and its translation refuses
        // it.
        let answer =
            session_variable::translate_session_read(&read, self.scope.schema, self.scope.options);
        // What is translated for one role is run by that role alone.
        let settled = self.scope.options.role_in_force().filter(|_| {
            self.scope.options.is_settled()
                && matches!(read, SessionRead::ActingRole(_) | SessionRead::SelectedRole)
        });
        let answer = match (answer, settled) {
            (Ok(Expr::Case { .. }), Some(role)) => Ok(string_literal(role)),
            (answer, _) => answer,
        };
        let Ok(Expr::Value(answer)) = answer else {
            return match read {
                // A runtime role function answers one role a connection.
                SessionRead::ActingRole(_) if answer.is_ok() => {
                    Some(
                        Evaluation::unknown(Type::Builtin(BuiltinType::Name))
                            .with_null(false)
                            .with_raises(Raises::Never)
                            .with_collation(TextRules::C),
                    )
                }
                SessionRead::ServerSetting(name) if readable_by_every_role(&name) => {
                    Some(
                        Evaluation::unknown(Type::Builtin(BuiltinType::Text))
                            .with_null(false)
                            .with_raises(Raises::Never),
                    )
                }
                _ => None,
            };
        };
        let text = PgValue::Text(string_literal_text(&answer.value)?.to_owned());
        Some(match read {
            SessionRead::ActingRole(_) | SessionRead::LoginRole => {
                Evaluation::known(text, Type::Builtin(BuiltinType::Name))
                    .with_collation(TextRules::C)
            }
            SessionRead::SelectedRole | SessionRead::Setting(_) | SessionRead::ServerSetting(_) => {
                Evaluation::known(text, Type::Builtin(BuiltinType::Text))
            }
        })
    }

    /// The boolean the `AND` chain of `left` and `right` answers, or the `OR`
    /// chain when `and` is `false`, as PostgreSQL runs the terms left to
    /// right up to the first deciding one. That is the deciding boolean once
    /// a term answers it and no term left of it may raise, and the other one
    /// once every term answers the other one.
    ///
    /// # Errors
    ///
    /// Returns the refusal resolving a call in a term raises.
    fn ordered_chain(
        &mut self,
        left: &Expr,
        right: &Expr,
        and: bool,
    ) -> Result<Option<Evaluation<CatalogType>>, Error> {
        let deciding = !and;
        let mut undecided = false;
        for term in and_or_terms(left, right, and) {
            let evaluation = if and {
                evaluate(term, &PostgreSqlDialect {}, self, &Guarantees::new())?
            } else {
                self.disjunct(term)?
            };
            match evaluation.constant() {
                Some(&PgValue::Boolean(value)) if value == deciding => {
                    return Ok(Some(boolean(deciding)));
                }
                Some(&PgValue::Boolean(_)) => {}
                _ if evaluation.may_raise() => return Ok(None),
                _ => undecided = true,
            }
        }
        Ok((!undecided).then(|| boolean(!deciding)))
    }

    /// What `term` of an `OR` evaluates to. PostgreSQL splits only an `AND`
    /// at the top of a condition into quals it orders by cost, so an `AND`
    /// term runs left to right.
    ///
    /// # Errors
    ///
    /// Returns the refusal resolving a call in `term` raises.
    pub(crate) fn disjunct(&mut self, term: &Expr) -> Result<Evaluation<CatalogType>, Error> {
        if let Expr::BinaryOp { left, op: BinaryOperator::And, right } = unnest(term)
            && let Some(evaluation) = self.ordered_chain(left, right, true)?
        {
            return Ok(evaluation);
        }
        evaluate(term, &PostgreSqlDialect {}, self, &Guarantees::new())
    }

    /// How PostgreSQL plans `argument` where an inlined helper reads it, as a
    /// constant when it is built of literals and immutable calls alone.
    ///
    /// # Errors
    ///
    /// Returns the refusal resolving a call in `argument` raises.
    fn argument_planning(&mut self, argument: &Expr) -> Result<Planning, Error> {
        let opaque = walk_expressions(argument, |node| {
            if is_reference(node)
                || matches!(
                    node,
                    Expr::Subquery(_)
                        | Expr::Exists { .. }
                        | Expr::In { target: InTarget::Subquery(_) | InTarget::Table { .. }, .. }
                )
            {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break();
        if opaque {
            return Ok(Planning::RunTime);
        }
        let volatility = function_volatility(argument, &PostgreSqlDialect {}, self)?;
        Ok(if volatility == Volatility::Immutable { Planning::Constant } else { Planning::RunTime })
    }

    /// Whether `expr` calls a function that is neither a built-in expr-eval
    /// reads, a session read nor a declared function returning one row, so
    /// may return a set of rows.
    fn may_return_set(&self, expr: &Expr) -> bool {
        walk_expressions(expr, |node| {
            match node {
                Expr::Function(call)
                    if builtin(call).is_none()
                        && session_variable::session_read_of_function(call).is_none()
                        && !matches!(
                            declared_helper(call, self.scope.schema, self.scope.options),
                            Ok(Some(helper)) if !helper.returns_set()
                        ) =>
                {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        })
        .is_break()
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Context for DecidingContext<'_, '_, DB> {
    type Reference = ReferenceIdentity;
    type Type = CatalogType;
    type Operator = Infallible;
    type Function = Infallible;
    type Cast = Infallible;
    type OperatorFamily = Infallible;
    type Error = Error;

    fn reference(
        &mut self,
        expression: &Expr,
    ) -> Result<Option<Resolved<ReferenceIdentity, CatalogType>>, Error> {
        self.scope.reference(expression)
    }

    fn callees(&mut self, call: &Function) -> Result<Vec<Callee<CatalogType>>, Error> {
        let mut callees = self.scope.callees(call)?;
        let (schema, options) = (self.scope.schema, self.scope.options);
        if let Ok(Some(helper)) = declared_helper(call, schema, options)
            && never_raises(&call.name, helper, schema, options)
        {
            for callee in &mut callees {
                callee.error = false;
            }
        }
        Ok(callees)
    }

    fn expression(&mut self, expression: &Expr) -> Result<Option<Evaluation<CatalogType>>, Error> {
        if let Some(read) = (self.bound)(expression) {
            return self.bound_evaluation(expression, read).map(Some);
        }
        if let Expr::BinaryOp { left, op: BinaryOperator::Or, right } = expression {
            return self.ordered_chain(left, right, false);
        }
        Ok(self.session_answer(expression))
    }

    fn planning(&mut self, expression: &Expr) -> Result<Planning, Error> {
        if let Some(argument) = (self.bound)(expression) {
            return self.argument_planning(argument);
        }
        Ok(match expression {
            // A statement parameter, which a custom plan binds as a constant
            // and a generic plan reads at run time.
            Expr::Value(_) => Planning::MaybeConstant,
            // A column, and a session read, which is stable.
            _ => Planning::RunTime,
        })
    }

    fn query(
        &mut self,
        query: &Query,
        guarantees: &Guarantees<ReferenceIdentity, CatalogType>,
    ) -> Result<QueryEvaluation<CatalogType>, Error> {
        let Some(projected) =
            query_projection(query).filter(|projected| !self.may_return_set(projected))
        else {
            return Ok(QueryEvaluation::unknown());
        };
        let column = evaluate(projected, &PostgreSqlDialect {}, self, guarantees)?;
        let error = column.may_raise();
        Ok(QueryEvaluation::new(Rows::ONE, Some(vec![column]), error))
    }
}

impl<'s, DB: sql_traits::traits::DatabaseLike> Context for ScopeContext<'s, '_, '_, DB> {
    type Reference = ReferenceIdentity;
    type Type = CatalogType;
    type Operator = OperatorHandle<'s, DB>;
    type Function = FunctionHandle<'s, DB>;
    type Cast = CastHandle<'s, DB>;
    type OperatorFamily = Infallible;
    type Error = Error;

    fn reference(
        &mut self,
        expression: &Expr,
    ) -> Result<Option<Resolved<ReferenceIdentity, CatalogType>>, Error> {
        let schema = self.schema;
        self.scoped(None, |options| {
            let evaluation = match expression {
                Expr::Value(value) => {
                    options
                        .parameter_type(&value.value)
                        .and_then(builtin_type)
                        .map(|ty| Evaluation::unknown(Type::Builtin(ty)))
                }
                _ => {
                    declared_in_scope(
                        expression,
                        schema,
                        options,
                        |column| {
                            Some(Evaluation::unknown(
                                builtin_type(column.data_type().spelled(schema).as_ref())
                                    .map(Type::Builtin),
                            ))
                        },
                        |expression, schema, options| {
                            expression_evaluation(expression, schema, options).map(Some)
                        },
                    )?
                }
            };
            let reference = ReferenceIdentity::of(expression, options);
            let evaluation = evaluation.or_else(|| {
                matches!(reference, ReferenceIdentity::Column { .. })
                    .then(|| Evaluation::unknown(None))
            });
            Ok(evaluation.map(|evaluation| Resolved { reference, evaluation }))
        })
    }

    fn data_type(&self, data_type: &DataType) -> Option<Type<CatalogType>> {
        builtin_type(data_type)
            .map(Type::Builtin)
            .or_else(|| domain_type(data_type, self.schema).map(Type::Catalog))
    }

    fn domain_base(&self, handle: &CatalogType) -> Option<Type<CatalogType>> {
        let name = handle.type_name(self.schema)?;
        let facts = self.schema.type_facts(name)?;
        let base = facts.domain()?.base();
        let spelled = parse_type_name(&base.to_string())?;
        Some(
            builtin_type(&spelled)
                .map_or_else(|| Type::Catalog(CatalogType::new(base)), Type::Builtin),
        )
    }

    fn enter_select(&mut self, select: &Select) -> Result<bool, Error> {
        let query = make_query(self.visible_ctes(), SetExpr::Select(Box::new(select.clone())));
        let scoped =
            ColumnScope::from_query(&query, self.schema, IdentifierCase::AsWritten).is_ok();
        self.entered.extend(scoped.then(|| {
            (query, Rc::default(), CallTypes::new(self.schema, Rc::clone(&self.kept_calls)))
        }));
        Ok(scoped)
    }

    fn leave_select(&mut self) {
        self.entered.pop();
    }

    fn enter_ctes(&mut self, ctes: &[sqlparser::ast::Cte], recursive: bool) -> Result<(), Error> {
        self.declared.push((ctes.to_vec(), recursive));
        Ok(())
    }

    fn leave_ctes(&mut self) {
        self.declared.pop();
    }

    fn call_resolution(
        &mut self,
        expression: &Expr,
    ) -> Result<
        Option<CallResolution<FunctionHandle<'s, DB>, CastHandle<'s, DB>, CatalogType>>,
        Error,
    > {
        let Expr::Function(call) = expression else { return Ok(None) };
        let schema = self.schema;
        self.scoped(None, |options| {
            let argument_types = argument_type_names(call, |argument| {
                declared_type_name(argument, schema, options)
            })?;
            let argument_types = argument_types.iter().map(Option::as_deref).collect::<Vec<_>>();
            let resolution =
                schema.resolve_call(call, &argument_types, IdentifierCase::AsWritten)?;
            let Some(SelectedCall::Selected(selected)) = resolution else { return Ok(None) };
            let arguments = selected.arguments().iter().map(|argument| {
                match argument.evidence().conversion() {
                    [] => Some(None),
                    steps => argument_coercion(steps, schema).map(Some),
                }
            });
            let Some(arguments) = arguments.collect::<Option<Vec<_>>>() else { return Ok(None) };
            let positional = selected.variadic().is_some()
                || selected
                    .arguments()
                    .iter()
                    .enumerate()
                    .all(|(position, argument)| argument.parameter() == position);
            let parameters = (!positional).then(|| {
                (0..selected.arguments().len() + selected.defaulted())
                    .map(|parameter| {
                        selected
                            .arguments()
                            .iter()
                            .position(|argument| argument.parameter() == parameter)
                            .map_or_else(
                                || CallArgument::Default(Evaluation::unknown(None)),
                                CallArgument::Written,
                            )
                    })
                    .collect()
            });
            Ok(Some(CallResolution::Function(CallCoercions {
                function: FunctionHandle::new(selected.function()),
                arguments,
                parameters,
            })))
        })
    }

    fn operator_coercions(
        &mut self,
        expression: &Expr,
    ) -> Result<
        Option<OperatorCoercions<OperatorHandle<'s, DB>, CastHandle<'s, DB>, CatalogType>>,
        Error,
    > {
        let Expr::BinaryOp { left, op, right } = expression else { return Ok(None) };
        let schema = self.schema;
        self.scoped(None, |options| {
            let left = declared_type_name(left, schema, options)?;
            let right = declared_type_name(right, schema, options)?;
            Ok(operator_between(op, left.as_deref(), right.as_deref(), schema))
        })
    }

    fn quantified_coercions(
        &mut self,
        expression: &Expr,
    ) -> Result<
        Option<QuantifiedCoercions<OperatorHandle<'s, DB>, CastHandle<'s, DB>, CatalogType>>,
        Error,
    > {
        let (Expr::AnyOp { left, compare_op, right, .. } | Expr::AllOp { left, compare_op, right }) =
            expression
        else {
            return Ok(None);
        };
        let Expr::Array(array) = unnest(right) else { return Ok(None) };
        let schema = self.schema;
        self.scoped(None, |options| {
            let left = declared_type_name(left, schema, options)?;
            let element = common_type(&array.elem, schema, options)?;
            let comparison =
                operator_between(compare_op, left.as_deref(), element.as_deref(), schema);
            // Elements the operator converts would need that conversion
            // spelled over the array.
            Ok(comparison.filter(|comparison| comparison.right.is_none()).map(|comparison| {
                QuantifiedCoercions::Scalar {
                    comparison,
                    elements: QuantifiedElements::Whole,
                    array: None,
                }
            }))
        })
    }

    fn callees(&mut self, call: &Function) -> Result<Vec<Callee<CatalogType>>, Error> {
        let builtin = builtin(call);
        let schema = self.schema;
        let returns = self
            .scoped(None, |options| call_type_name(call, schema, options))
            .ok()
            .flatten()
            .and_then(|name| parse_type_name(&name))
            .and_then(|data_type| builtin_type(&data_type))
            .map(|ty| {
                if matches!(ty, sql_values::postgres::BuiltinType::Numeric(_)) {
                    Type::Builtin(sql_values::postgres::BuiltinType::Numeric(None))
                } else {
                    Type::Builtin(ty)
                }
            });
        Ok(vec![Callee::new(
            builtin,
            NullInput::CalledOnNull(Vec::new()),
            NullResult::AnyInput,
            if builtin.is_some() { Volatility::Immutable } else { Volatility::Volatile },
            if matches!(
                builtin,
                Some(Builtin::Count | Builtin::Min | Builtin::Max | Builtin::Avg | Builtin::Sum)
            ) {
                CalleeKind::Aggregate
            } else {
                CalleeKind::Normal
            },
            returns,
            false,
            true,
            false,
            0,
        )])
    }

    fn expression(&mut self, expression: &Expr) -> Result<Option<Evaluation<CatalogType>>, Error> {
        let Expr::Subquery(query) = expression else { return Ok(None) };
        let schema = self.schema;
        self.scoped(None, |options| {
            scalar_query_declared(
                query,
                schema,
                options,
                |column| {
                    builtin_type(column.data_type().spelled(schema).as_ref())
                        .map(|ty| Evaluation::unknown(Type::Builtin(ty)))
                },
                |expression, schema, options| {
                    expression_evaluation(expression, schema, options).map(Some)
                },
                &equal_values,
            )
        })
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::{
        structs::{ColumnScope, IdentifierCase, ParserDB, TargetName},
        traits::DatabaseLike,
    };
    use sqlparser::{ast::Expr, dialect::PostgreSqlDialect};
    use sqlparser_expr_eval::{
        CoercionStep, Context, Guarantees, QuantifiedCoercions, Type, evaluate,
        sql_values::postgres::BuiltinType,
    };

    use super::ScopeContext;
    use crate::{
        impls::{
            expression_type::CALL_TYPINGS,
            test_fixtures::{parse_expr, parse_query},
        },
        options::TranslationContext,
        prelude::Pg2SqliteOptions,
    };

    /// Runs `read` over the scope of `items`, whose `feeling` is an enum.
    fn over_items(read: impl FnOnce(&mut ScopeContext<'_, '_, '_, ParserDB>)) {
        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TYPE mood AS ENUM ('calm'); CREATE DOMAIN label AS TEXT; \
             CREATE TABLE items (slug TEXT, name TEXT, feeling mood, tag label, codes VARCHAR[], \
             short VARCHAR(4));",
        )
        .expect("the schema parses");
        let table = schema
            .table_by_target(TargetName::new("items", false), IdentifierCase::Folded)
            .expect("the lookup answers")
            .expect("items exists");
        let scope = ColumnScope::for_table(table, &schema, IdentifierCase::AsWritten);
        let options = Pg2SqliteOptions::default();
        let root = TranslationContext::new(&options);
        let scoped = root.with_select_scope(&scope, &[]);
        read(&mut ScopeContext::new(&schema, &scoped));
    }

    /// An operand of a domain type is read as the domain's base, the
    /// conversion `tag = 'x'` takes to PostgreSQL's `text = text`.
    #[test]
    fn a_domain_operand_is_read_as_its_base() {
        over_items(|context| {
            let resolution = context
                .operator_coercions(&parse_expr("tag = 'x'"))
                .expect("typed")
                .expect("resolved");
            let text = Type::Builtin(BuiltinType::Text);
            assert_eq!(
                resolution.left.map(|coercion| (coercion.target, coercion.steps)),
                Some((text.clone(), vec![CoercionStep::DomainToBase { base: text.clone() }]))
            );
            assert_eq!(
                resolution.right.map(|coercion| coercion.steps),
                Some(vec![CoercionStep::LiteralInput { type_name: text }])
            );
        });
    }

    /// A column a derived table computes from a domain is of the type the
    /// expression has, which `text = text` compares unconverted.
    #[test]
    fn an_operand_computed_from_a_domain_is_of_no_domain() {
        over_items(|context| {
            let query =
                parse_query("SELECT loud FROM (SELECT tag || '!' AS loud FROM items) AS shouted");
            let select = query.body.as_select().expect("the query is a SELECT");
            assert!(context.enter_select(select).expect("the scope is read"));
            let resolution = context
                .operator_coercions(&parse_expr("loud = 'x'"))
                .expect("typed")
                .expect("resolved");
            assert_eq!(resolution.left, None);
        });
    }

    /// A reference no relation in scope declares is refused.
    #[test]
    fn an_operand_no_relation_declares_is_refused() {
        over_items(|context| {
            context
                .operator_coercions(&parse_expr("gone = 'x'"))
                .expect_err("items has no such column");
        });
    }

    /// A list stored as an array compares a domain operand as its base. A
    /// subquery and an array no constructor writes are left unanswered.
    #[test]
    fn a_domain_operand_beside_an_array_is_read_as_its_base() {
        over_items(|context| {
            let resolution = context
                .quantified_coercions(&parse_expr("tag = ANY (ARRAY['x'::text, 'y'::text])"))
                .expect("typed");
            assert!(
                matches!(
                    &resolution,
                    Some(QuantifiedCoercions::Scalar { comparison, array: None, .. })
                        if comparison.left.as_ref().is_some_and(|coercion| {
                            coercion.target == Type::Builtin(BuiltinType::Text)
                        })
                ),
                "{resolution:?}"
            );
            for sql in ["tag IN (SELECT name FROM items)", "name = ANY (codes)"] {
                let resolution = context.quantified_coercions(&parse_expr(sql)).expect("typed");
                assert!(resolution.is_none(), "{sql} {resolution:?}");
            }
        });
    }

    /// An array operand converted element by element leaves the operator
    /// unanswered.
    #[test]
    fn an_array_conversion_leaves_the_operator_unanswered() {
        over_items(|context| {
            let resolution = context.operator_coercions(&parse_expr("codes || ARRAY[name]"));
            assert!(resolution.expect("typed").is_none());
        });
    }

    /// `name || '!'` and `slug = name || '!'` run the operator PostgreSQL
    /// selects for the literal stored cast to `text` and for the literal
    /// written bare, which it reads as `text` through its input function.
    #[test]
    fn a_concatenated_literal_selects_one_operator_cast_or_bare() {
        over_items(|context| {
            let mut resolved = |sql: &str| {
                context.operator_coercions(&parse_expr(sql)).expect("typed").expect("resolved")
            };
            let stored = resolved("name || '!'::text");
            let bare = resolved("name || '!'");
            assert_eq!(stored.operator, bare.operator);
            assert_eq!((&stored.left, &stored.right, &bare.left), (&None, &None, &None));
            let read_as_text =
                CoercionStep::LiteralInput { type_name: Type::Builtin(BuiltinType::Text) };
            assert_eq!(bare.right.map(|coercion| coercion.steps), Some(vec![read_as_text]));

            let stored = resolved("slug = (name || '!'::text)");
            let bare = resolved("slug = name || '!'");
            assert_eq!(stored, bare);
        });
    }

    /// Evaluating calls nested `DEPTH` deep types each call once, where
    /// typing every level's arguments again grows with the square of the
    /// depth.
    #[test]
    fn a_nested_call_chain_is_typed_once_per_call() {
        const DEPTH: usize = 30;
        let mut chain = String::from("lower(name)");
        for level in 0..DEPTH {
            chain = format!("replace({chain}, '{}', '!')", level % 10);
        }
        let chain = parse_expr(&chain);
        over_items(|context| {
            let before = CALL_TYPINGS.get();
            let evaluation = context
                .reading(&[&chain], |context| {
                    evaluate(&chain, &PostgreSqlDialect {}, context, &Guarantees::new())
                })
                .expect("the chain evaluates");
            assert_eq!(CALL_TYPINGS.get() - before, DEPTH + 1);
            assert_eq!(evaluation.ty(), Some(&Type::Builtin(BuiltinType::Text)));
        });
    }

    /// One call read outside every `SELECT` and in two `SELECT`s entered one
    /// after the other returns the type its argument has in each.
    #[test]
    fn a_call_is_typed_in_the_scope_of_each_select() {
        let root = parse_expr("abs(amount)");
        let Expr::Function(call) = &root else { unreachable!("abs(amount) is a call") };
        let returned = |context: &mut ScopeContext<'_, '_, '_, ParserDB>| {
            let callees = context.callees(call).expect("the callees are read");
            callees.first().and_then(|callee| callee.returns.clone())
        };
        over_items(|context| {
            context.reading(&[&root], |context| {
                assert_eq!(returned(context), None, "items has no amount");
                for (sql, returns) in [
                    ("SELECT abs(amount) FROM (SELECT 1 AS amount) AS t", BuiltinType::Integer),
                    (
                        "SELECT abs(amount) FROM (SELECT 1.5 AS amount) AS t",
                        BuiltinType::Numeric(None),
                    ),
                ] {
                    let query = parse_query(sql);
                    let select = query.body.as_select().expect("the query is a SELECT");
                    assert!(context.enter_select(select).expect("the scope is read"));
                    assert_eq!(returned(context), Some(Type::Builtin(returns)), "{sql}");
                    context.leave_select();
                }
            });
        });
    }

    /// An operand whose type nothing settles and an expression that is no
    /// binary operator leave the operator unanswered, so `bare_literals`
    /// keeps the casts around it.
    #[test]
    fn an_operand_the_scope_cannot_type_leaves_the_operator_unanswered() {
        over_items(|context| {
            for sql in ["name = $1", "-1"] {
                let resolution = context.operator_coercions(&parse_expr(sql)).expect("typed");
                assert!(resolution.is_none(), "{sql} {resolution:?}");
            }
        });
    }
}
