//! Shared helper functions for translating table references, joins, and select
//! items. Generic over translation direction (forward or reverse).

use alloc::borrow::Cow;
use core::ops::ControlFlow;

use sql_traits::{
    structs::{
        ColumnDefinition, ColumnDefinitionScope, ColumnQueryScope, ColumnScope, FunctionResultType,
        QueryOutput,
    },
    traits::{
        ColumnCollation, ColumnLike, DataTypeLike as _, DatabaseLike, IdentityGeneration, TableLike,
    },
    utils::walk::{walk, walk_expressions},
};
use sql_values::postgres::{CastValue, PgNumeric, PgValue, number_constant};
use sqlparser::ast::{
    Assignment, AssignmentTarget, BinaryOperator, CastKind, ColumnOption, Cte, CteAsMaterialized,
    DataType, Expr, ExprWithAlias, ExprWithAliasAndOrderBy, Fetch, FromTable, Function,
    FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList, FunctionArguments,
    GroupByExpr, HavingBound, Ident, InTarget, Join, JoinConstraint, JoinOperator, LimitClause,
    ListAggOnOverflow, Measure, NamedWindowDefinition, NamedWindowExpr, ObjectName, ObjectNamePart,
    OrderBy, OrderByExpr, OrderByKind, PipeOperator, PivotValueSource, Query, Select, SelectItem,
    SetExpr, SetOperator, SetQuantifier, Setting, Statement, SymbolDefinition, TableAlias,
    TableAliasColumnDef, TableFactor, TableFunctionArgs, TableSample, TableSampleBucket,
    TableSampleKind, TableSampleQuantity, TableVersion, TableWithJoins, UnaryOperator,
    UpdateTableFromKind, Value, ValueWithSpan, Values, Visitor, WildcardAdditionalOptions,
    WindowFrame, WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType, With, WithFill,
    XmlNamespaceDefinition, XmlPassingArgument, XmlPassingClause, XmlTableColumn,
    XmlTableColumnOption, helpers::attached_token::AttachedToken,
};
use sqlparser_expr_eval::syntax::unnest;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expr_helpers::is_null,
        object_name::{
            COLUMN_LOOKUP_CASE, last_ident, resolve_translation_table, target_object_name,
        },
        query_builder::{
            from_relation, make_query, make_simple_select, plain_table_factor,
            plain_table_with_joins,
        },
        returning_rows::ReturningRows,
        returning_scope::{aliased_target, delete_target, translate_target_returning},
        translator_impls::{
            unused_cte_name,
            uuid::{
                is_blob_uuid_representation, make_uuid_conversion_call,
                maybe_canonicalize_text_uuid_literal, maybe_wrap_text_uuid_literal,
                uuid_columns_of_table,
            },
            vector::{
                UnstoredVector, maybe_wrap_text_vector_literal, stored_vector,
                vector_columns_of_table,
            },
        },
        type_kind::TypeKind,
    },
    prelude::Pg2SqliteOptions,
};

/// Abstracts the direction of translation so that shared helper functions
/// can work for both forward (`Translator`) and reverse (`ReverseTranslator`)
/// translation.
pub(crate) trait TranslationDirection<DB: sql_traits::traits::DatabaseLike> {
    /// `true` for forward (PostgreSQL → SQLite) translation, `false` for
    /// reverse.
    const IS_FORWARD: bool = false;
    type Options<'a>;
    fn config<'options>(options: &'options Self::Options<'_>) -> &'options Pg2SqliteOptions;

    fn forward_context<'options, 'config>(
        _options: &'options Self::Options<'config>,
    ) -> Option<&'options crate::options::TranslationContext<'config, DB>> {
        None
    }

    /// The `WITH` clause of the query being translated, so a scope built for
    /// one arm of a set operation keeps a CTE reference opaque.
    fn cte_clause<'options>(
        _options: &'options Self::Options<'_>,
    ) -> Option<&'options sqlparser::ast::With> {
        None
    }

    /// The same options with `scope` attached, which is how a `SELECT` puts its
    /// own relations in scope for the expressions inside it.
    fn with_scope<'scope>(
        options: &'scope Self::Options<'_>,
        scope: &'scope sql_traits::structs::ColumnScope<'scope, 'scope, DB>,
    ) -> Self::Options<'scope>;

    /// The same options for the body of a derived table `item` that is not
    /// `LATERAL`, which sees the queries enclosing the one holding it and none
    /// of that query's own `FROM` items.
    fn derived_table_body<'options>(
        options: &'options Self::Options<'_>,
        item: &TableFactor,
    ) -> Self::Options<'options>;

    fn translate_expr(
        expr: &Expr,
        schema: &DB,
        options: &Self::Options<'_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Expr, Error>;
    fn translate_query(
        query: &Query,
        schema: &DB,
        options: &Self::Options<'_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Query, Error>;
    fn translate_insert(
        insert: &sqlparser::ast::Insert,
        schema: &DB,
        options: &Self::Options<'_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<sqlparser::ast::Insert, Error>;
    fn translate_update(
        update: &sqlparser::ast::Update,
        schema: &DB,
        options: &Self::Options<'_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<sqlparser::ast::Update, Error>;
    fn translate_delete(
        delete: &sqlparser::ast::Delete,
        schema: &DB,
        options: &Self::Options<'_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<sqlparser::ast::Delete, Error>;

    fn translate_object_name(
        name: &ObjectName,
        _schema: &DB,
        _options: &Self::Options<'_>,
    ) -> Result<ObjectName, Error> {
        Ok(name.clone())
    }
}
fn required_forward_context<
    'options,
    'config,
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    options: &'options D::Options<'config>,
) -> &'options crate::options::TranslationContext<'config, DB> {
    D::forward_context(options).expect("forward translation context")
}

/// Shared unsupported-feature message for `generate_series` usage.
pub(crate) const GENERATE_SERIES_UNSUPPORTED_MESSAGE: &str = "generate_series() is not available in standard SQLite. \
     Use a recursive CTE instead: \
     WITH RECURSIVE s(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM s WHERE n < N) SELECT n FROM s";

/// Returns `true` when an object name resolves to `generate_series`.
#[must_use]
pub(crate) fn is_generate_series_object_name(name: &ObjectName) -> bool {
    name.0
        .last()
        .and_then(|part| {
            if let ObjectNamePart::Identifier(id) = part { Some(id.value.as_str()) } else { None }
        })
        .is_some_and(|value| value.eq_ignore_ascii_case("generate_series"))
}

/// Returns the standardized error for unsupported `generate_series`.
#[must_use]
pub(crate) fn generate_series_not_supported_error() -> Error {
    Error::forward_refusal(GENERATE_SERIES_UNSUPPORTED_MESSAGE.to_string())
}

/// Returns the standardised error for `WITH ORDINALITY`, which SQLite has no
/// clause for.
///
/// Refused rather than dropped, because the ordinality column is projected by
/// the query around it, so losing the clause loses a column the caller selects.
/// `UNNEST ... WITH ORDINALITY` does NOT come here: forward translation lowers
/// it onto `json_each`, whose `key` column supplies the ordinality.
#[must_use]
pub(crate) fn with_ordinality_not_supported_error() -> Error {
    Error::forward_refusal(
        "WITH ORDINALITY is not supported in SQLite, which has no clause that numbers the rows of \
     a FROM item. Number them in the query instead, with ROW_NUMBER() OVER (), or use UNNEST, \
     which is translated through json_each and does supply an ordinality column."
            .to_string(),
    )
}

/// Returns the standardised error for `MATCH PARTIAL` on a foreign key.
///
/// PostgreSQL 17 refuses the clause itself, with `MATCH PARTIAL not yet
/// implemented`, so no valid PostgreSQL input carries one. SQLite parses a
/// MATCH clause and then always behaves as `MATCH SIMPLE`, so emitting this
/// one would claim an enforcement neither engine implements.
#[must_use]
pub(crate) fn match_partial_not_supported_error() -> Error {
    Error::forward_refusal(
        "FOREIGN KEY ... MATCH PARTIAL cannot be translated. PostgreSQL does not implement it \
     either, answering `MATCH PARTIAL not yet implemented`, and SQLite ignores every MATCH \
     clause, so the emitted constraint would enforce nothing. Use MATCH FULL, which is \
     translated, or the default MATCH SIMPLE."
            .to_string(),
    )
}

/// The name of the column `expr` refers to.
///
/// The qualifier of a compound name is dropped, since it may be an alias rather
/// than a table.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn referenced_column_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(ident) => Some(ident.value.as_str()),
        Expr::CompoundIdentifier(parts) => Some(parts.last()?.value.as_str()),
        Expr::Nested(inner) => referenced_column_name(inner),
        _ => None,
    }
}

/// The complete column references in an expression, or an explicit unknown
/// result when resolving names requires query scope.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ColumnReferences {
    Complete(Vec<String>),
    Unknown,
}

impl ColumnReferences {
    fn extend(&mut self, other: Self) {
        match other {
            Self::Unknown => *self = Self::Unknown,
            Self::Complete(mut additional) => {
                if let Self::Complete(columns) = self {
                    columns.append(&mut additional);
                }
            }
        }
    }
}

struct FunctionColumnCollector {
    references: Vec<Expr>,
}

impl Visitor for FunctionColumnCollector {
    type Break = ();

    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                self.references.push(expr.clone());
            }
            Expr::Wildcard(_) | Expr::QualifiedWildcard(..) | Expr::MatchAgainst { .. } => {
                return ControlFlow::Break(());
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Returns every column name `expr` mentions.
#[must_use]
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn extract_columns_from_expr(expr: &Expr) -> ColumnReferences {
    match expr {
        Expr::Identifier(ident) => ColumnReferences::Complete(vec![ident.value.clone()]),
        Expr::CompoundIdentifier(idents) => {
            ColumnReferences::Complete(
                idents.last().map(|ident| vec![ident.value.clone()]).unwrap_or_default(),
            )
        }
        Expr::Function(function) => extract_columns_from_function(function),
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::In { target: InTarget::Subquery(_), .. }
        | Expr::Wildcard(_)
        | Expr::QualifiedWildcard(..)
        | Expr::MatchAgainst { .. } => ColumnReferences::Unknown,
        _ => {
            let mut columns = ColumnReferences::Complete(Vec::new());
            crate::impls::expr_helpers::for_each_child_expr(expr, &mut |child| {
                columns.extend(extract_columns_from_expr(child));
            });
            columns
        }
    }
}

/// Returns every structured column reference in a function, unless it contains
/// a query or wildcard.
#[must_use]
pub(crate) fn extract_column_references_from_function(function: &Function) -> Option<Vec<Expr>> {
    let mut collector = FunctionColumnCollector { references: Vec::new() };
    match walk(function, &mut collector) {
        ControlFlow::Continue(()) => Some(collector.references),
        ControlFlow::Break(()) => None,
    }
}

/// Returns every column name in a function, unless it contains a query.
#[must_use]
pub(crate) fn extract_columns_from_function(function: &Function) -> ColumnReferences {
    extract_column_references_from_function(function).map_or(ColumnReferences::Unknown, |refs| {
        ColumnReferences::Complete(
            refs.iter().filter_map(referenced_column_name).map(ToString::to_string).collect(),
        )
    })
}

/// The name a reference carries when it names nothing but itself.
///
/// A bare name arrives as an `Identifier` and, in some positions, as a
/// one-part `CompoundIdentifier`, and the PL/pgSQL substituter replaces a
/// variable in both shapes, so whatever decides that a reference is bare has
/// to read both the same way.
pub(crate) fn bare_identifier_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(ident) => Some(ident.value.as_str()),
        Expr::CompoundIdentifier(parts) if parts.len() == 1 => Some(parts[0].value.as_str()),
        _ => None,
    }
}

/// True when the scope answers nothing for `reference` by rule rather than by
/// failing to find it.
///
/// `rowid` is SQLite's own and the variable-value column is the shape a
/// PL/pgSQL variable is carried in, so neither has a declaration to read
/// however it is written. A variable itself is neither resolved nor refused
/// by contract, its type read from [`variable_declaration`] instead, but it
/// shadows only the bare name, so a qualified reference is the relation's
/// column and is read as one. Declining `t.amount` because a variable named
/// `amount` is in scope skipped the column's own numeric scale, which emits a
/// comparison against major units where the column holds minor ones. A bare
/// `NEW` or `OLD` a row trigger reads whole names the row itself, which has
/// no column declaration.
pub(crate) fn scope_declines_column<DB: sql_traits::traits::DatabaseLike>(
    reference: &Expr,
    column_name: &str,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    column_name.eq_ignore_ascii_case("rowid")
        || column_name == crate::impls::translator_impls::plpgsql::VARIABLE_VALUE_COLUMN
        || (bare_identifier_name(reference).is_some() && options.is_variable(column_name))
        || options.trigger_row(reference).is_some()
}

/// The declaration a bare reference to a PL/pgSQL variable reads, as a
/// reference to a column reads the column's.
pub(crate) fn variable_declaration<'o, DB: sql_traits::traits::DatabaseLike>(
    reference: &Expr,
    options: &'o crate::options::TranslationContext<'_, DB>,
) -> Option<&'o sqlparser::ast::ColumnDef> {
    options.variable_declaration(bare_identifier_name(unnest(reference))?)
}

/// What a column's declaration says about it, its type and where its
/// collation comes from, as the readers of a declared column read it.
pub(crate) struct ColumnDeclaration<'d, DB: sql_traits::traits::DatabaseLike> {
    data_type: Cow<'d, DB::DataType>,
    collation: DeclaredCollation<'d, DB>,
}

/// Where the collation of a declared column comes from.
pub(crate) enum DeclaredCollation<'d, DB: sql_traits::traits::DatabaseLike> {
    /// The default collation of the column's type.
    TypeDefault,
    /// The collation a `COLLATE` clause names.
    Named(Cow<'d, ObjectName>),
    /// The collation PostgreSQL derives for a call from the arguments it
    /// writes, read in `scope`, which the column of a function of one output
    /// called in `FROM` takes.
    Call { arguments: &'d [FunctionArg], scope: ColumnDefinitionScope<'d, 'd, 'd, DB> },
    /// A collation the declaration changes without naming it.
    Unnamed,
}

impl<'d, DB: sql_traits::traits::DatabaseLike> ColumnDeclaration<'d, DB> {
    /// A column of `data_type` under its type's default collation, which no
    /// statement declares.
    fn implied(data_type: DB::DataType) -> Self {
        Self { data_type: Cow::Owned(data_type), collation: DeclaredCollation::TypeDefault }
    }

    /// The type the column declares.
    pub(crate) fn data_type(&self) -> &DB::DataType {
        &self.data_type
    }

    /// Where the column's collation comes from.
    pub(crate) const fn collation(&self) -> &DeclaredCollation<'d, DB> {
        &self.collation
    }
}

impl<'d, DB: sql_traits::traits::DatabaseLike> ColumnDeclaration<'d, DB> {
    /// Reads the catalog column's type and collation.
    fn stored(column: &'d <DB as DatabaseLike>::Column, schema: &'d DB) -> Result<Self, Error> {
        let collation = match column.collation(schema)? {
            ColumnCollation::DatabaseDefault => DeclaredCollation::TypeDefault,
            ColumnCollation::Named(named) => {
                DeclaredCollation::Named(Cow::Owned(target_object_name(named.name())))
            }
            ColumnCollation::Unknown | ColumnCollation::Absent => DeclaredCollation::Unnamed,
        };
        Ok(Self { data_type: Cow::Borrowed(column.data_type(schema)), collation })
    }
}

impl<'d, DB: sql_traits::traits::DatabaseLike> ColumnDeclaration<'d, DB> {
    fn written(column: &'d sqlparser::ast::ColumnDef, schema: &'d DB) -> Self {
        let collation = column
            .options
            .iter()
            .find_map(|option| {
                match &option.option {
                    ColumnOption::Collation(name) => {
                        Some(DeclaredCollation::Named(Cow::Borrowed(name)))
                    }
                    _ => None,
                }
            })
            .unwrap_or(DeclaredCollation::TypeDefault);
        Self {
            data_type: crate::impls::type_kind::written_type(&column.data_type, schema),
            collation,
        }
    }
}

/// What decides the type and collation of a column of a function's result,
/// its own declaration or, for a row type, the column of the definition it
/// names.
enum FunctionResultDeclaration<'d, DB: sql_traits::traits::DatabaseLike> {
    Column(ColumnDeclaration<'d, DB>),
    Row(ColumnDefinition<'d, 'd, 'd, DB>),
}

/// The declaration or row column that determines a function result's type.
fn function_result_declaration<'d, DB: sql_traits::traits::DatabaseLike>(
    data_type: &FunctionResultType<'d, 'd, 'd, DB>,
    schema: &'d DB,
) -> Option<FunctionResultDeclaration<'d, DB>> {
    let declared = |name: &str| {
        crate::impls::expression_type::parse_type_name(name).map(|data_type| {
            Cow::Owned(crate::impls::type_kind::written_type(&data_type, schema).into_owned())
        })
    };
    Some(FunctionResultDeclaration::Column(match data_type {
        FunctionResultType::Signature(name) => {
            ColumnDeclaration {
                data_type: declared(name)?,
                collation: DeclaredCollation::TypeDefault,
            }
        }
        FunctionResultType::Scalar { name, arguments, scope } => {
            ColumnDeclaration {
                data_type: declared(name)?,
                collation: DeclaredCollation::Call { arguments, scope: *scope },
            }
        }
        FunctionResultType::Attribute { field, .. } => {
            let collation = match field.collation() {
                ColumnCollation::DatabaseDefault => DeclaredCollation::TypeDefault,
                ColumnCollation::Named(named) => {
                    DeclaredCollation::Named(Cow::Owned(target_object_name(named.name())))
                }
                ColumnCollation::Unknown | ColumnCollation::Absent => DeclaredCollation::Unnamed,
            };
            ColumnDeclaration { data_type: Cow::Borrowed(field.data_type()), collation }
        }
        FunctionResultType::DefinitionList(data_type) => {
            ColumnDeclaration {
                data_type: crate::impls::type_kind::written_type(data_type, schema),
                collation: DeclaredCollation::TypeDefault,
            }
        }
        FunctionResultType::RowType(column) => {
            return Some(FunctionResultDeclaration::Row(column.definition()));
        }
    }))
}

/// Resolves a column declaration and requires an inspectable definition.
pub(crate) fn declared_in_scope<T: PartialEq, DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, crate::errors::Error>,
) -> Result<Option<T>, crate::errors::Error> {
    read_scoped_declaration(
        expr,
        schema,
        options,
        read_column,
        read_expression,
        true,
        &equal_values,
    )
}

/// [`declared_in_scope`] with the arms of a set operation and the rows of a
/// `VALUES` list settled by `combine`, where they otherwise settle only on a
/// value every one of them carries.
pub(crate) fn combined_in_scope<T, DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, crate::errors::Error>,
    combine: &impl Fn(Combination, Vec<Option<T>>) -> Option<T>,
) -> Result<Option<T>, crate::errors::Error> {
    read_scoped_declaration(expr, schema, options, read_column, read_expression, true, combine)
}

/// Inspects a column declaration without claiming a type for opaque bindings.
pub(crate) fn inspect_declared_in_scope<T: PartialEq, DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, crate::errors::Error>,
) -> Result<Option<T>, crate::errors::Error> {
    read_scoped_declaration(
        expr,
        schema,
        options,
        read_column,
        read_expression,
        false,
        &equal_values,
    )
}

/// [`combined_in_scope`] without claiming a value for opaque bindings.
pub(crate) fn inspect_combined_in_scope<T, DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, crate::errors::Error>,
    combine: &impl Fn(Combination, Vec<Option<T>>) -> Option<T>,
) -> Result<Option<T>, crate::errors::Error> {
    read_scoped_declaration(expr, schema, options, read_column, read_expression, false, combine)
}

fn read_scoped_declaration<T, DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, crate::errors::Error>,
    opaque_is_error: bool,
    combine: &impl Fn(Combination, Vec<Option<T>>) -> Option<T>,
) -> Result<Option<T>, crate::errors::Error> {
    let reference = unnest(expr);
    let bare_column;
    let pseudo_row_reference = match reference {
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2
                && matches!(parts[0].value.to_ascii_uppercase().as_str(), "NEW" | "OLD") =>
        {
            bare_column = Expr::Identifier(parts[1].clone());
            Some(&bare_column)
        }
        _ => None,
    };
    let Some(column_name) = referenced_column_name(pseudo_row_reference.unwrap_or(reference))
    else {
        return Ok(None);
    };
    if let Some(declaration) = variable_declaration(reference, options) {
        return Ok(read_column(&ColumnDeclaration::written(declaration, schema)));
    }
    if scope_declines_column(reference, column_name, options) {
        return Ok(None);
    }

    let mut tried_any = false;
    for definition in options.column_definitions(reference, pseudo_row_reference) {
        tried_any = true;
        let Some(definition) = definition.map_err(|error| {
            unresolved_reference(
                reference,
                &format!("more than one relation in scope exposes it ({error})"),
            )
        })?
        else {
            continue;
        };
        return match evaluate_definition(
            &definition,
            schema,
            options,
            &read_column,
            &read_expression,
            combine,
        )? {
            DefinitionValue::Known(value) => Ok(value),
            DefinitionValue::Opaque if !opaque_is_error => Ok(None),
            DefinitionValue::Opaque => {
                Err(unresolved_reference(
                    reference,
                    "the relation exposes the column without an inspectable definition",
                ))
            }
        };
    }

    Err(unresolved_reference(
        reference,
        if tried_any {
            "no relation in scope declares it"
        } else {
            "no relation is in scope where this expression appears"
        },
    ))
}

enum DefinitionValue<T> {
    Known(Option<T>),
    Opaque,
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn evaluate_definition<T, DB: sql_traits::traits::DatabaseLike>(
    definition: &ColumnDefinition<'_, '_, '_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: &impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: &impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, crate::errors::Error>,
    combine: &impl Fn(Combination, Vec<Option<T>>) -> Option<T>,
) -> Result<DefinitionValue<T>, crate::errors::Error> {
    let evaluate = |definition: &ColumnDefinition<'_, '_, '_, DB>| {
        evaluate_definition(definition, schema, options, read_column, read_expression, combine)
    };
    match definition {
        ColumnDefinition::Base { column, database, .. } => {
            Ok(DefinitionValue::Known(read_column(&ColumnDeclaration::stored(*column, *database)?)))
        }
        ColumnDefinition::Expression { expression, scope } => {
            let scoped = options.with_definition_scope(*scope);
            Ok(DefinitionValue::Known(read_expression(expression, schema, &scoped)?))
        }
        // PostgreSQL types a set operation on its two arms, a nested one
        // first, a column a USING or NATURAL join merged on its two sides,
        // and a VALUES list on all of its rows at once.
        ColumnDefinition::SetOperation { operator, quantifier, left, right } => {
            let combination =
                Combination::SetOperation { operator: *operator, quantifier: *quantifier };
            let arms = [evaluate(&left.definition())?, evaluate(&right.definition())?];
            Ok(combined(combination, arms, combine))
        }
        ColumnDefinition::Merged { left, right, .. } => {
            let sides = [evaluate(&left.definition())?, evaluate(&right.definition())?];
            Ok(combined(Combination::Merged, sides, combine))
        }
        ColumnDefinition::Values { rows } => {
            let rows = rows
                .iter()
                .map(|row| evaluate(&row.definition()))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(if rows.is_empty() {
                DefinitionValue::Opaque
            } else {
                combined(Combination::Values, rows, combine)
            })
        }
        ColumnDefinition::ArrayElement { array, scope } => {
            Ok(match element_column(array, *scope, schema, options)? {
                Some(column) => DefinitionValue::Known(read_column(&column)),
                None => DefinitionValue::Opaque,
            })
        }
        ColumnDefinition::Ordinality => {
            Ok(DefinitionValue::Known(read_column(&ordinality_column(schema))))
        }
        ColumnDefinition::RecursiveUnion { anchor, .. } => evaluate(&anchor.definition()),
        ColumnDefinition::FunctionResult { data_type, .. } => {
            Ok(match function_result_declaration(data_type, schema) {
                Some(FunctionResultDeclaration::Column(declaration)) => {
                    DefinitionValue::Known(read_column(&declaration))
                }
                Some(FunctionResultDeclaration::Row(definition)) => return evaluate(&definition),
                None => DefinitionValue::Opaque,
            })
        }
        ColumnDefinition::Parameter { .. }
        | ColumnDefinition::Variable(_)
        | ColumnDefinition::VariableField(_)
        | ColumnDefinition::Opaque => Ok(DefinitionValue::Opaque),
    }
}

/// What combines the arms `combine` settles.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Combination {
    /// A set operation, with its quantifier.
    SetOperation { operator: SetOperator, quantifier: SetQuantifier },
    /// The rows of a `VALUES` list.
    Values,
    /// The two sides of a column a `USING` or `NATURAL` join merges.
    Merged,
}

/// What `combine` settles the known `arms` `combination` combines on,
/// opaque where any arm is.
fn combined<T>(
    combination: Combination,
    arms: impl IntoIterator<Item = DefinitionValue<T>>,
    combine: &impl Fn(Combination, Vec<Option<T>>) -> Option<T>,
) -> DefinitionValue<T> {
    let mut known = Vec::new();
    for arm in arms {
        match arm {
            DefinitionValue::Known(value) => known.push(value),
            DefinitionValue::Opaque => return DefinitionValue::Opaque,
        }
    }
    DefinitionValue::Known(combine(combination, known))
}

/// The value every one of `values` carries, `None` where two differ.
fn equal_values<T: PartialEq>(_combination: Combination, values: Vec<Option<T>>) -> Option<T> {
    let mut values = values.into_iter();
    let first = values.next().flatten()?;
    values.all(|value| value.as_ref() == Some(&first)).then_some(first)
}

/// The column an element of `array`, the argument `unnest` expands, stands
/// for, typed as the array's element. `None` when the array's type is not
/// known.
fn element_column<'s, DB: sql_traits::traits::DatabaseLike>(
    array: &Expr,
    scope: ColumnDefinitionScope<'s, 's, 's, DB>,
    schema: &DB,
    options: &'s crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ColumnDeclaration<'static, DB>>, Error> {
    let scoped = options.with_definition_scope(scope);
    let Some(name) = crate::impls::expression_type::type_name(array, schema, &scoped)? else {
        return Ok(None);
    };
    Ok(match crate::impls::expression_type::parse_type_name(&name) {
        Some(DataType::Array(
            sqlparser::ast::ArrayElemTypeDef::SquareBracket(element, _)
            | sqlparser::ast::ArrayElemTypeDef::AngleBracket(element)
            | sqlparser::ast::ArrayElemTypeDef::Parenthesis(element),
        )) => {
            Some(ColumnDeclaration::implied(
                crate::impls::type_kind::written_type(&element, schema).into_owned(),
            ))
        }
        _ => None,
    })
}

/// The `bigint` column `WITH ORDINALITY` adds.
fn ordinality_column<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
) -> ColumnDeclaration<'static, DB> {
    ColumnDeclaration::implied(
        crate::impls::type_kind::written_type(&DataType::BigInt(None), schema).into_owned(),
    )
}

/// Runs `inspect` over the output scope of `query`, recorded or built from the
/// enclosing statement, or over [`None`] when the statement records none.
fn with_output_scope<R, DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    inspect: impl FnOnce(Option<ColumnQueryScope<'_, '_, '_, DB>>) -> Result<R, Error>,
) -> Result<R, Error> {
    if let Some(scope) = options.query_scope(query) {
        return inspect(Some(scope));
    }
    let graph = ColumnScope::from_query(
        options.original_query().unwrap_or(query),
        schema,
        sql_traits::structs::IdentifierCase::AsWritten,
    )?;
    inspect(graph.scope_for_query(query))
}

/// The first answer `read_column` or `read_expression` gives for a known
/// output of `query`, preserving unknown wildcard widths.
///
/// A query the statement records no scope for answers [`None`], as an opaque
/// output does.
pub(crate) fn query_output_find<T, DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    with_output_scope(query, schema, options, |scope| {
        for output in scope.iter().flat_map(ColumnQueryScope::outputs) {
            if let QueryOutput::Column { definition, .. } = output
                && let Some(found) =
                    definition_find(&definition, schema, options, &read_column, &read_expression)?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    })
}

/// Whether any known output of `query` answers `Some` through `read_column`
/// or `read_expression`, reading the scope `query` itself declares. Unlike
/// [`query_output_find`], the scope is built from `query` rather than the
/// enclosing statement, so a `query` the statement does not contain answers.
///
/// # Errors
///
/// Propagates the refusal a scope that cannot be built answers, and the error
/// `read_expression` answers.
pub(crate) fn query_output_carries<T, DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, Error>,
) -> Result<bool, Error> {
    let graph =
        ColumnScope::from_query(query, schema, sql_traits::structs::IdentifierCase::AsWritten)?;
    let outputs = graph.scope_for_query(query).map(|scope| scope.outputs()).into_iter().flatten();
    for output in outputs {
        if let QueryOutput::Column { definition, .. } = output
            && definition_find(&definition, schema, options, &read_column, &read_expression)?
                .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Each output of a query, by the name PostgreSQL stores, with what a reader
/// answers for it.
pub(crate) type QueryOutputs<T> = Vec<(Option<String>, Option<T>)>;

/// The outputs of `query` in order, each with its name folded the way
/// PostgreSQL stores it and what `read_column` or `read_expression` answers
/// for it, or `None` when a `*` hides how many outputs there are.
///
/// # Errors
///
/// Propagates the refusal a scope that cannot be built answers, and the error
/// `read_expression` answers.
pub(crate) fn query_outputs<T, DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, Error>,
) -> Result<Option<QueryOutputs<T>>, Error> {
    let graph =
        ColumnScope::from_query(query, schema, sql_traits::structs::IdentifierCase::AsWritten)?;
    let mut read = Vec::new();
    for output in graph.scope_for_query(query).map(|scope| scope.outputs()).into_iter().flatten() {
        let QueryOutput::Column { name, definition, .. } = output else {
            return Ok(None);
        };
        let name = name
            .map(|(name, quoted)| if quoted { name.to_owned() } else { name.to_ascii_lowercase() });
        let read_value =
            definition_find(&definition, schema, options, &read_column, &read_expression)?;
        read.push((name, read_value));
    }
    Ok(Some(read))
}

/// Reads the first output column of `query`, the value a scalar subquery
/// answers, or [`None`] when the statement records no scope for it or that
/// output has no inspectable definition. `combine` settles the arms of a set
/// operation and the rows of a `VALUES` list, as [`combined_in_scope`] does.
pub(crate) fn first_query_output<T, DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, Error>,
    combine: &impl Fn(Combination, Vec<Option<T>>) -> Option<T>,
) -> Result<Option<T>, Error> {
    with_output_scope(query, schema, options, |scope| {
        let Some(QueryOutput::Column { definition, .. }) =
            scope.and_then(|scope| scope.outputs().next())
        else {
            return Ok(None);
        };
        let value = evaluate_definition(
            &definition,
            schema,
            options,
            &read_column,
            &read_expression,
            combine,
        )?;
        Ok(match value {
            DefinitionValue::Known(value) => value,
            DefinitionValue::Opaque => None,
        })
    })
}

/// The declaration of a scalar query's one output column, read from the query
/// on its own.
///
/// # Errors
///
/// Refuses a query that does not answer exactly one column, which PostgreSQL
/// refuses as a scalar subquery too, and an output with no inspectable
/// definition.
pub(crate) fn scalar_query_declared<T: PartialEq, DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    let graph =
        ColumnScope::from_query(query, schema, sql_traits::structs::IdentifierCase::AsWritten)?;
    let mut outputs = graph.scope_for_query(query).into_iter().flat_map(|root| root.outputs());
    let (Some(QueryOutput::Column { definition, .. }), None) = (outputs.next(), outputs.next())
    else {
        return Err(Error::forward_refusal(format!(
            "({query}) has to answer exactly one column to be read as a value, which PostgreSQL \
             requires of a scalar subquery with `subquery must return only one column`."
        )));
    };
    let value = evaluate_definition(
        &definition,
        schema,
        options,
        &read_column,
        &read_expression,
        &equal_values,
    )?;
    match value {
        DefinitionValue::Known(value) => Ok(value),
        DefinitionValue::Opaque => {
            Err(Error::UnresolvedColumnReference {
                reference: format!("({query})"),
                reason: "the relation exposes the column without an inspectable definition"
                    .to_owned(),
            })
        }
    }
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn definition_find<T, DB: sql_traits::traits::DatabaseLike>(
    definition: &ColumnDefinition<'_, '_, '_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    read_column: &impl Fn(&ColumnDeclaration<'_, DB>) -> Option<T>,
    read_expression: &impl Fn(
        &Expr,
        &DB,
        &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    match definition {
        ColumnDefinition::Base { column, database, .. } => {
            Ok(read_column(&ColumnDeclaration::stored(*column, *database)?))
        }
        ColumnDefinition::Expression { expression, scope } => {
            read_expression(expression, schema, &options.with_definition_scope(*scope))
        }
        ColumnDefinition::SetOperation { left, right, .. }
        | ColumnDefinition::Merged { left, right, .. } => {
            match definition_find(
                &left.definition(),
                schema,
                options,
                read_column,
                read_expression,
            )? {
                Some(found) => Ok(Some(found)),
                None => {
                    definition_find(
                        &right.definition(),
                        schema,
                        options,
                        read_column,
                        read_expression,
                    )
                }
            }
        }
        ColumnDefinition::RecursiveUnion { anchor, .. } => {
            definition_find(&anchor.definition(), schema, options, read_column, read_expression)
        }
        ColumnDefinition::Values { rows } => {
            for row in rows.iter() {
                if let Some(found) = definition_find(
                    &row.definition(),
                    schema,
                    options,
                    read_column,
                    read_expression,
                )? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        }
        ColumnDefinition::ArrayElement { array, scope } => {
            Ok(element_column(array, *scope, schema, options)?
                .and_then(|column| read_column(&column)))
        }
        ColumnDefinition::Ordinality => Ok(read_column(&ordinality_column(schema))),
        ColumnDefinition::FunctionResult { data_type, .. } => {
            match function_result_declaration(data_type, schema) {
                Some(FunctionResultDeclaration::Column(column)) => Ok(read_column(&column)),
                Some(FunctionResultDeclaration::Row(definition)) => {
                    definition_find(&definition, schema, options, read_column, read_expression)
                }
                None => Ok(None),
            }
        }
        ColumnDefinition::Parameter { .. }
        | ColumnDefinition::Variable(_)
        | ColumnDefinition::VariableField(_)
        | ColumnDefinition::Opaque => Ok(None),
    }
}

/// The query a column scope should be built from, when the written one has a
/// shape the resolver reads as opaque.
///
/// A nested join is one: `FROM (a JOIN b) JOIN c` hides `a` and `b`, so the
/// relations are flattened into a list. The `WITH` clause travels along, since
/// a reference to a CTE must stay unresolvable rather than match a base table
/// of the same name. `None` means the written query needs no substitute.
pub(crate) fn scope_query_for(query: &Query) -> Option<Query> {
    let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    if !select.from.iter().any(has_nested_join) {
        return None;
    }
    let mut flattened = Vec::new();
    for entry in &select.from {
        flatten_relations(entry, &mut flattened);
    }
    let mut substitute = relations_scope_query(flattened);
    substitute.with.clone_from(&query.with);
    Some(substitute)
}
/// The query the columns of `select` resolve against once its function
/// relations read as the derived tables `translated_from` holds, or `None`
/// when no relation of `select` is rewritten.
///
/// A call read from one of the `hosted` helper functions keeps its written
/// relation, whose columns sql-traits types as the function declares them,
/// since the derived table reads them out of a function the schema does not
/// hold.
fn scope_query_after_factor_rewrites(
    select: &sqlparser::ast::Select,
    translated_from: &[sqlparser::ast::TableWithJoins],
    with: Option<&sqlparser::ast::With>,
    hosted: &[crate::script::HelperFunction],
) -> Option<Query> {
    /// Whether the translation turns `written` into the derived table
    /// `translated`, directly or inside a nested join.
    fn rewrites(
        written: &sqlparser::ast::TableFactor,
        translated: &sqlparser::ast::TableFactor,
        hosted: &[crate::script::HelperFunction],
    ) -> bool {
        match (written, translated) {
            // sql-traits types the columns of `unnest` as written, which the
            // translated derived table would hide.
            (written, _) if expands_an_array(written) => false,
            (_, sqlparser::ast::TableFactor::Derived { subquery, .. })
                if reads_a_hosted_function(subquery, hosted) =>
            {
                false
            }
            (
                sqlparser::ast::TableFactor::Table { args: Some(_), .. }
                | sqlparser::ast::TableFactor::Function { .. }
                | sqlparser::ast::TableFactor::UNNEST { .. },
                sqlparser::ast::TableFactor::Derived { .. },
            ) => true,
            (
                sqlparser::ast::TableFactor::NestedJoin { table_with_joins: written, .. },
                sqlparser::ast::TableFactor::NestedJoin { table_with_joins: translated, .. },
            ) => entry_rewrites(written, translated, hosted),
            _ => false,
        }
    }

    /// Whether the translation rewrites a relation of `written`.
    fn entry_rewrites(
        written: &sqlparser::ast::TableWithJoins,
        translated: &sqlparser::ast::TableWithJoins,
        hosted: &[crate::script::HelperFunction],
    ) -> bool {
        rewrites(&written.relation, &translated.relation, hosted)
            || written.joins.iter().zip(&translated.joins).any(|(written, translated)| {
                rewrites(&written.relation, &translated.relation, hosted)
            })
    }

    /// Replaces each relation of `written` the translation rewrites with its
    /// translation.
    fn replace_factor(
        written: &mut sqlparser::ast::TableFactor,
        translated: &sqlparser::ast::TableFactor,
        hosted: &[crate::script::HelperFunction],
    ) {
        match (&mut *written, translated) {
            (
                sqlparser::ast::TableFactor::NestedJoin { table_with_joins: written, .. },
                sqlparser::ast::TableFactor::NestedJoin { table_with_joins: translated, .. },
            ) => replace_entry(written, translated, hosted),
            (written, translated) if rewrites(written, translated, hosted) => {
                *written = translated.clone();
            }
            _ => {}
        }
    }

    /// Replaces the relations of `written` the translation rewrites.
    fn replace_entry(
        written: &mut sqlparser::ast::TableWithJoins,
        translated: &sqlparser::ast::TableWithJoins,
        hosted: &[crate::script::HelperFunction],
    ) {
        replace_factor(&mut written.relation, &translated.relation, hosted);
        for (written, translated) in written.joins.iter_mut().zip(&translated.joins) {
            replace_factor(&mut written.relation, &translated.relation, hosted);
        }
    }

    // The relations may hold whole inlined helper sets, so they are copied
    // only when a rewrite needs them.
    if !select
        .from
        .iter()
        .zip(translated_from)
        .any(|(written, translated)| entry_rewrites(written, translated, hosted))
    {
        return None;
    }
    let mut relations = select.from.clone();
    for (written, translated) in relations.iter_mut().zip(translated_from) {
        replace_entry(written, translated, hosted);
    }

    let mut scoped_select = select.clone();
    scoped_select.from = relations;
    let query = crate::impls::query_builder::make_query(
        with.cloned(),
        sqlparser::ast::SetExpr::Select(Box::new(scoped_select)),
    );
    scope_query_for(&query).or(Some(query))
}

/// Whether `query` reads its rows from one of the `hosted` helper functions,
/// as a call the translation answers through one does.
fn reads_a_hosted_function(query: &Query, hosted: &[crate::script::HelperFunction]) -> bool {
    let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else { return false };
    match select.from.as_slice() {
        [
            sqlparser::ast::TableWithJoins {
                relation: sqlparser::ast::TableFactor::Table { name, args: Some(_), .. },
                joins,
            },
        ] if joins.is_empty() => {
            crate::impls::object_name::last_ident(name)
                .is_some_and(|ident| hosted.iter().any(|function| function.name == ident.value))
        }
        _ => false,
    }
}

/// Whether `factor` is a call of `unnest`, whose columns hold the elements of
/// the arrays it expands.
fn expands_an_array(factor: &sqlparser::ast::TableFactor) -> bool {
    match factor {
        sqlparser::ast::TableFactor::UNNEST { .. } => true,
        sqlparser::ast::TableFactor::Table { name, args: Some(_), .. }
        | sqlparser::ast::TableFactor::Function { name, .. } => {
            crate::impls::object_name::last_ident(name)
                .is_some_and(|ident| ident.value.eq_ignore_ascii_case("unnest"))
        }
        _ => false,
    }
}

fn has_nested_join(entry: &sqlparser::ast::TableWithJoins) -> bool {
    core::iter::once(&entry.relation)
        .chain(entry.joins.iter().map(|join| &join.relation))
        .any(|factor| matches!(factor, sqlparser::ast::TableFactor::NestedJoin { .. }))
}

/// The relations `from` reads, joined ones and those inside nested joins
/// included.
pub(crate) fn leaf_factors<'a>(
    from: impl IntoIterator<Item = &'a sqlparser::ast::TableWithJoins>,
) -> Vec<&'a sqlparser::ast::TableFactor> {
    let mut factors = Vec::new();
    let mut pending: Vec<&sqlparser::ast::TableWithJoins> = from.into_iter().collect();
    while let Some(table) = pending.pop() {
        for factor in
            core::iter::once(&table.relation).chain(table.joins.iter().map(|join| &join.relation))
        {
            match factor {
                sqlparser::ast::TableFactor::NestedJoin { table_with_joins, .. } => {
                    pending.push(table_with_joins);
                }
                factor => factors.push(factor),
            }
        }
    }
    factors
}

/// Appends `entry` and everything a nested join inside it hides.
#[cfg_attr(feature = "std", recursive::recursive)]
fn flatten_relations(
    entry: &sqlparser::ast::TableWithJoins,
    out: &mut Vec<sqlparser::ast::TableWithJoins>,
) {
    let mut factors = vec![&entry.relation];
    factors.extend(entry.joins.iter().map(|join| &join.relation));
    for factor in factors {
        match factor {
            sqlparser::ast::TableFactor::NestedJoin { table_with_joins, .. } => {
                flatten_relations(table_with_joins, out);
            }
            other => {
                out.push(sqlparser::ast::TableWithJoins { relation: other.clone(), joins: vec![] });
            }
        }
    }
}

/// A query whose `FROM` carries `relations`, so a statement that has relations
/// but no query of its own can build a column scope with the same resolver a
/// `SELECT` uses.
///
/// `DELETE ... USING` and `UPDATE ... FROM` are the cases: an unqualified
/// reference names the target, and a qualified one may name any relation the
/// statement lists.
pub(crate) fn relations_scope_query(
    relations: Vec<sqlparser::ast::TableWithJoins>,
) -> sqlparser::ast::Query {
    crate::impls::query_builder::make_query(
        None,
        sqlparser::ast::SetExpr::Select(alloc::boxed::Box::new(
            crate::impls::query_builder::make_simple_select(
                vec![sqlparser::ast::SelectItem::Wildcard(
                    sqlparser::ast::WildcardAdditionalOptions::default(),
                )],
                relations,
                None,
            ),
        )),
    )
}

fn unresolved_reference(reference: &Expr, reason: &str) -> crate::errors::Error {
    crate::errors::Error::UnresolvedColumnReference {
        reference: reference.to_string(),
        reason: reason.to_string(),
    }
}

/// True when the column `expr` names is declared with a type `predicate`
/// accepts.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn declared_type_matches<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    predicate: impl Fn(&str) -> bool + Copy,
) -> Result<bool, crate::errors::Error> {
    Ok(declared_in_scope(
        expr,
        schema,
        options,
        |column| predicate(&column.data_type().spelled(schema).to_string()).then_some(()),
        |expression, schema, options| {
            Ok(declared_type_matches(expression, schema, options, predicate)?.then_some(()))
        },
    )?
    .is_some())
}

/// True when `expr` is a whole number by construction, so its scale is 0.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn is_integral_expression<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    match expr {
        Expr::Nested(inner) => is_integral_expression(inner, schema, options),
        Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, expr } => {
            is_integral_expression(expr, schema, options)
        }
        Expr::Value(ValueWithSpan { value: Value::Number(digits, _), .. }) => {
            Ok(!digits.contains('.') && !digits.contains(['e', 'E']))
        }
        Expr::Cast { data_type, .. } => {
            Ok(matches!(
                TypeKind::of(
                    crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                    schema
                ),
                TypeKind::Integer(_) | TypeKind::ForeignInteger
            ))
        }
        _ => {
            Ok(declared_type_matches(expr, schema, options, |declared| {
                let lowered = declared.to_ascii_lowercase();
                ["int", "smallint", "bigint", "serial"]
                    .iter()
                    .any(|integral| lowered.starts_with(integral))
            })? || matches!(
                crate::impls::scope_context::expression_type(expr, schema, options),
                Ok(Some(sqlparser_expr_eval::Type::Builtin(
                    sql_values::postgres::BuiltinType::Smallint
                        | sql_values::postgres::BuiltinType::Integer
                        | sql_values::postgres::BuiltinType::Bigint
                )))
            ))
        }
    }
}

/// The upper bound on the numeric display scale of `expr`.
pub(crate) fn numeric_scale<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<u32>, crate::errors::Error> {
    let evaluation = crate::impls::scope_context::expression_evaluation(expr, schema, options)?;
    Ok(match evaluation.numeric_scale_range().high {
        core::ops::Bound::Included(scale) => Some(scale),
        core::ops::Bound::Excluded(scale) => scale.checked_sub(1),
        core::ops::Bound::Unbounded => None,
    })
}

/// The minor-unit storage scale, leaving plain decimal expressions unscaled.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn scale_of<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Option<u32> {
    let scale = numeric_scale(expr, schema, options).ok().flatten()?;
    if scale == 0 {
        return Some(scale);
    }
    let stored = match expr {
        Expr::Nested(inner)
        | Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, expr: inner } => {
            scale_of(inner, schema, options).is_some()
        }
        Expr::Value(ValueWithSpan { value: Value::Number(_, _), .. }) => false,
        Expr::BinaryOp { left, right, .. } => {
            [left.as_ref(), right.as_ref()]
                .into_iter()
                .any(|operand| scale_of(operand, schema, options).is_some_and(|scale| scale > 0))
        }
        Expr::Function(function) => {
            crate::impls::translator_impls::function::uses_minor_units(function, schema, options)
        }
        Expr::Case { conditions, else_result, .. } => {
            conditions
                .iter()
                .map(|condition| &condition.result)
                .chain(else_result.as_deref())
                .any(|branch| scale_of(branch, schema, options).is_some_and(|scale| scale > 0))
        }
        Expr::Subquery(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            let read_expression =
                |expression: &Expr,
                 schema: &DB,
                 options: &crate::options::TranslationContext<'_, DB>| {
                    Ok(scale_of(expression, schema, options).map(|_| true))
                };
            let declared = if let Expr::Subquery(query) = expr {
                scalar_query_declared(query, schema, options, |_| Some(true), read_expression)
            } else {
                declared_in_scope(expr, schema, options, |_| Some(true), read_expression)
            };
            declared.ok().flatten().unwrap_or(false)
        }
        _ => true,
    };
    stored.then_some(scale)
}

/// An upper bound on the minor-unit digits needed by `expr`.
pub(crate) fn declared_numeric_precision<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<u64>, crate::errors::Error> {
    use sql_values::postgres::BuiltinType;
    use sqlparser_expr_eval::Type;

    let evaluation = crate::impls::scope_context::expression_evaluation(expr, schema, options)?;
    let Some(Type::Builtin(BuiltinType::Numeric(modifier))) = evaluation.ty() else {
        return Ok(None);
    };
    if let Some(modifier) = modifier {
        let integer_padding =
            u64::from(modifier.scale().unsigned_abs()) * u64::from(modifier.scale() < 0);
        return Ok(Some(u64::from(modifier.precision()) + integer_padding));
    }
    let scale = match evaluation.numeric_scale_range().high {
        core::ops::Bound::Included(scale) => scale,
        core::ops::Bound::Excluded(scale) => {
            let Some(scale) = scale.checked_sub(1) else { return Ok(None) };
            scale
        }
        core::ops::Bound::Unbounded => return Ok(None),
    };
    let numbers = evaluation.number_range();
    Ok(numeric_bound_digits(&numbers.low)
        .zip(numeric_bound_digits(&numbers.high))
        .map(|(low, high)| (low.max(high) + u64::from(scale)).max(1)))
}

/// The integer digits required by a finite numeric endpoint.
fn numeric_bound_digits(bound: &core::ops::Bound<sql_values::postgres::PgNumeric>) -> Option<u64> {
    use core::ops::Bound;

    use sql_values::postgres::PgNumeric;

    let (Bound::Included(value) | Bound::Excluded(value)) = bound else { return None };
    let rounded = value.to_i64_rounded()?;
    let magnitude = rounded.unsigned_abs();
    let mut digits = magnitude.checked_ilog10().map_or(0, |digits| digits + 1);
    if digits > 0 {
        let threshold = 10_i64.checked_pow(digits - 1)?;
        let threshold = PgNumeric::from(if value.is_negative() { -threshold } else { threshold });
        let ordering = value.cmp(&threshold);
        if (value.is_negative() && ordering.is_gt())
            || (!value.is_negative() && ordering.is_lt())
            || (matches!(bound, Bound::Excluded(_)) && ordering.is_eq())
        {
            digits -= 1;
        }
    }
    Some(u64::from(digits))
}

/// Calls whose translated arguments share a minor-unit representation.
const SCALE_PRESERVING_CALLS: [&str; 9] =
    ["abs", "avg", "coalesce", "greatest", "least", "max", "min", "nullif", "sum"];

/// True when `function` answers on the scale of its NUMERIC arguments.
pub(crate) fn is_scale_preserving_call(function: &Function) -> bool {
    crate::impls::object_name::last_ident(&function.name).is_some_and(|name| {
        SCALE_PRESERVING_CALLS.contains(&name.value.to_ascii_lowercase().as_str())
    })
}

/// Runs `rewrite` over the argument expressions of `function`'s argument
/// list, following a nested scale-preserving call, which a `greatest`
/// lowering leaves one level in.
///
/// # Errors
///
/// Propagates an error `rewrite` answers.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn visit_scale_arguments(
    function: &mut Function,
    rewrite: &mut dyn FnMut(&mut Expr) -> Result<(), Error>,
) -> Result<(), Error> {
    let FunctionArguments::List(list) = &mut function.args else {
        return Ok(());
    };
    for argument in &mut list.args {
        let (FunctionArg::Named { arg, .. }
        | FunctionArg::ExprNamed { arg, .. }
        | FunctionArg::Unnamed(arg)) = argument;
        let FunctionArgExpr::Expr(expr) = arg else {
            continue;
        };
        rewrite(expr)?;
        let Expr::Function(nested) = expr else {
            continue;
        };
        if is_scale_preserving_call(nested) {
            visit_scale_arguments(nested, rewrite)?;
        }
    }
    Ok(())
}

/// Rescales minor units, rounding discarded fractions half away from zero.
pub(crate) fn rescale_minor_units(value: Expr, from: u32, to: u32) -> Expr {
    if from == to {
        return value;
    }
    if to > from {
        return Expr::Nested(Box::new(Expr::BinaryOp {
            left: Box::new(value),
            op: BinaryOperator::Multiply,
            right: Box::new(crate::impls::function_helpers::number_literal(
                &10_i128.pow(to - from).to_string(),
            )),
        }));
    }

    let divisor = 10_i128.pow(from - to);
    let half = divisor / 2;
    let quotient = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(value.clone()),
        op: BinaryOperator::Divide,
        right: Box::new(crate::impls::function_helpers::number_literal(&divisor.to_string())),
    }));
    let remainder = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(value),
        op: BinaryOperator::Modulo,
        right: Box::new(crate::impls::function_helpers::number_literal(&divisor.to_string())),
    }));
    Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(quotient),
        op: BinaryOperator::Plus,
        right: Box::new(Expr::BinaryOp {
            left: Box::new(remainder),
            op: BinaryOperator::Divide,
            right: Box::new(crate::impls::function_helpers::number_literal(&half.to_string())),
        }),
    }))
}

/// Reads a numeric token or quoted numeric input.
pub(crate) fn numeric_literal_value(expr: &Expr) -> Option<PgNumeric> {
    let (negated, value) = match unnest(expr) {
        Expr::Value(value) => (false, &value.value),
        Expr::UnaryOp { op: op @ (UnaryOperator::Minus | UnaryOperator::Plus), expr } => {
            match unnest(expr) {
                Expr::Value(value) if matches!(value.value, Value::Number(..)) => {
                    (matches!(op, UnaryOperator::Minus), &value.value)
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    let number = match value {
        Value::Number(digits, _) => {
            match number_constant(digits).ok()? {
                CastValue::Numeric(number) => number,
                integer => {
                    PgValue::from(integer).as_numeric().expect("number constants are numeric")
                }
            }
        }
        Value::SingleQuotedString(text) => PgNumeric::parse(text).ok()?,
        _ => return None,
    };
    Some(if negated { -number } else { number })
}

/// Emits exact integer minor units, refusing values finer than `scale`.
pub(crate) fn scale_decimal_literal(expr: &Expr, scale: u32) -> Result<Option<Expr>, Error> {
    let Some(number) = numeric_literal_value(expr) else { return Ok(None) };
    let multiplier = 10_i64.checked_pow(scale).map(PgNumeric::from).ok_or_else(|| {
        Error::forward_refusal(format!("numeric scale {scale} exceeds integer minor units."))
    })?;
    let scaled = number
        .checked_mul(&multiplier)
        .map_err(|error| Error::forward_refusal(error.to_string()))?;
    if !scaled.is_integral() {
        return Err(Error::forward_refusal(format!(
            "the literal {expr} cannot be represented exactly at the column's scale {scale}."
        )));
    }
    let minor_units = scaled.to_i64_rounded().ok_or_else(|| {
        Error::forward_refusal(format!("the literal {expr} exceeds integer minor units."))
    })?;
    Ok(Some(crate::impls::function_helpers::number_literal(&minor_units.to_string())))
}

/// The minor-unit scale of a declared type, or `None` when it is not a
/// `NUMERIC` that carries one.
pub(crate) fn minor_unit_scale<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Option<u32> {
    let (_, scale) =
        crate::impls::translator_impls::data_type::scaled_numeric(data_type, schema)?.ok()?;
    (scale > 0).then_some(scale)
}

/// The minor-unit scale of every scaled column `table` declares.
///
/// Table-based like its siblings `vector_columns_of_table` and
/// `uuid_columns_of_table`, so a caller that already resolved the table does
/// not resolve it again.
pub(crate) fn numeric_minor_unit_scales_of_table<DB: sql_traits::traits::DatabaseLike>(
    table: &<DB as DatabaseLike>::Table,
    schema: &DB,
) -> Vec<(String, u32)> {
    let Ok(columns) = table.columns(schema) else { return Vec::new() };
    columns
        .filter_map(|column| {
            minor_unit_scale(column.data_type(schema), schema)
                .map(|scale| (column.column_name().to_string(), scale))
        })
        .collect()
}

/// Storage-representation conversions applied to values written into typed
/// columns.
pub(crate) struct ColumnRewrites<DB: sql_traits::traits::DatabaseLike> {
    vector_cols: Vec<(String, sql_traits::traits::VectorKind)>,
    uuid_cols: Vec<String>,
    pub(crate) numeric_scales: Vec<(String, u32)>,
    /// Array columns under the JSON representation; a bound parameter here is
    /// refused.
    array_cols: Vec<String>,
    /// Columns whose written value has to be read before it is emitted: a
    /// float special SQLite cannot hold, a bit string in PostgreSQL's own
    /// spelling, or a temporal value to bring to the text the column holds.
    literal_checked_cols: Vec<(String, DB::DataType)>,
    /// Boolean and scaled `NUMERIC` columns, where a string literal stands for
    /// the boolean or number PostgreSQL reads it as.
    typed_text_cols: Vec<(String, DB::DataType)>,
    /// Columns an assigned number reaches through a cast that changes how
    /// the replica holds it, with their types.
    number_cols: Vec<(String, DB::DataType)>,
    character_cols: Vec<(String, u64)>,
    text_cols: Vec<String>,
}

impl<DB: sql_traits::traits::DatabaseLike> ColumnRewrites<DB> {
    /// The rewrites `table`'s declared columns require.
    pub(crate) fn of_table(
        table: &<DB as DatabaseLike>::Table,
        schema: &DB,
        options: &Pg2SqliteOptions,
    ) -> Result<Self, Error> {
        let context = crate::options::TranslationContext::new(options);
        let scope =
            if table.columns(schema)?.any(|column| column.created_from_query(schema).is_some()) {
                crate::options::table_column_scope(Some(table), schema)
            } else {
                None
            };
        let scoped = scope.as_ref().map(|scope| context.with_scope(scope));
        let mut character_cols = Vec::new();
        for column in table.columns(schema)? {
            let length = crate::impls::character::declared_length(column.data_type(schema), schema);
            let length = match length {
                Some(length) => Some(length),
                None if column.created_from_query(schema).is_some() => {
                    let expression =
                        Expr::Identifier(Ident::with_quote('"', column.column_name().to_string()));
                    match crate::impls::scope_context::expression_type(
                        &expression,
                        schema,
                        scoped.as_ref().unwrap_or(&context),
                    )? {
                        Some(sqlparser_expr_eval::Type::Builtin(
                            sql_values::postgres::BuiltinType::Bpchar(Some(length)),
                        )) => {
                            Some(
                                u64::try_from(length.get())
                                    .expect("PostgreSQL character lengths fit in u64"),
                            )
                        }
                        _ => None,
                    }
                }
                None => None,
            };
            if let Some(length) = length {
                character_cols.push((column.column_name().to_string(), length));
            }
        }
        let array_cols =
            if crate::impls::translator_impls::array::is_json_array_representation(options) {
                table
                    .columns(schema)
                    .into_iter()
                    .flatten()
                    .filter(|col| {
                        matches!(TypeKind::of(col.data_type(schema), schema), TypeKind::Array(_))
                    })
                    .map(|col| col.column_name().to_string())
                    .collect()
            } else {
                Vec::new()
            };
        let literal_checked_cols = table
            .columns(schema)
            .into_iter()
            .flatten()
            .filter(|col| literal_checks_apply(col.data_type(schema), schema))
            .map(|col| (col.column_name().to_string(), col.data_type(schema).clone()))
            .collect();
        Ok(Self {
            vector_cols: vector_columns_of_table(table, schema).unwrap_or_default(),
            uuid_cols: if is_blob_uuid_representation(options) {
                uuid_columns_of_table(table, schema).unwrap_or_default()
            } else {
                Vec::new()
            },
            numeric_scales: numeric_minor_unit_scales_of_table(table, schema),
            text_cols: table
                .columns(schema)
                .into_iter()
                .flatten()
                .filter(|column| {
                    matches!(
                        TypeKind::of(column.data_type(schema), schema),
                        TypeKind::Text | TypeKind::VarChar { .. }
                    )
                })
                .map(|column| column.column_name().to_string())
                .collect(),
            character_cols,
            array_cols,
            literal_checked_cols,
            typed_text_cols: table
                .columns(schema)
                .into_iter()
                .flatten()
                .filter(|col| reads_typed_text(col.data_type(schema), schema))
                .map(|col| (col.column_name().to_string(), col.data_type(schema).clone()))
                .collect(),
            number_cols: table
                .columns(schema)
                .into_iter()
                .flatten()
                .filter(|col| number_target(col.data_type(schema), schema).is_some())
                .map(|col| (col.column_name().to_string(), col.data_type(schema).clone()))
                .collect(),
        })
    }

    /// Finishes a translated value written into `column`, handling both
    /// literals and parameters, a temporal literal read in the zone `site`
    /// settles.
    pub(crate) fn finish_value(
        &self,
        column: &str,
        value: Expr,
        schema: &DB,
        options: &Pg2SqliteOptions,
        site: Option<ZoneSite<'_, '_, DB>>,
    ) -> Result<Expr, Error> {
        if let Some((_, length)) =
            self.character_cols.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))
        {
            return crate::impls::character::assigned(value, *length, options);
        }
        let is_param = is_bound_parameter(&value);
        if is_param && self.array_cols.iter().any(|col| col.eq_ignore_ascii_case(column)) {
            return Err(Error::forward_refusal(
                "a bound parameter in an array column position cannot be translated: SQLite \
                 stores arrays as JSON and has no way to parse PostgreSQL array text at run \
                 time. Bind JSON text (e.g., '[1,2,3]') or use an ARRAY[…] constructor."
                    .to_string(),
            ));
        }
        let mut value = if let Some(kind) = self
            .vector_cols
            .iter()
            .find(|(col, _)| col.eq_ignore_ascii_case(column))
            .map(|(_, kind)| *kind)
        {
            if let Some(unstored) = UnstoredVector::of(kind) {
                return Err(unstored.refusal());
            }
            if is_param {
                crate::impls::function_helpers::simple_function_expr("vec_f32", vec![value], None)
            } else {
                maybe_wrap_text_vector_literal(value)
            }
        } else if self.uuid_cols.iter().any(|col| col.eq_ignore_ascii_case(column)) {
            if is_param {
                make_uuid_conversion_call(value, options)
            } else {
                maybe_wrap_text_uuid_literal(value, options)?
            }
        } else {
            value
        };
        if is_param {
            if let Some((_, scale)) =
                self.numeric_scales.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))
            {
                value = scale_parameter(value, *scale);
            }
        } else {
            if let Some((_, data_type)) =
                self.typed_text_cols.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))
                && let Some(literal) = typed_text_literal(data_type, schema, &value)?
            {
                value = literal;
            }
            scale_literal_for_column(&mut value, column, &self.numeric_scales)?;
            if let Some((_, data_type)) =
                self.literal_checked_cols.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))
            {
                value = convert_value_for_column_type(data_type, value, schema, options, site)?;
            }
        }
        Ok(value)
    }

    /// Refuses `value` written into `column` where PostgreSQL refuses it,
    /// which is decided on the value as written, before translation.
    pub(crate) fn reject_untyped_array(
        &self,
        column: &str,
        value: &Expr,
        schema: &DB,
    ) -> Result<(), Error> {
        let Some((name, data_type)) =
            self.literal_checked_cols.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))
        else {
            return Ok(());
        };
        untyped_array_refusal(name, data_type, value, schema).map_or(Ok(()), Err)
    }

    /// [`Self::reject_untyped_array`] for every column an assignment writes,
    /// with the tuple spelling zipped name by name against a row or a
    /// sub-select's projection.
    pub(crate) fn reject_untyped_array_assignment(
        &self,
        target: &AssignmentTarget,
        value: &Expr,
        schema: &DB,
    ) -> Result<(), Error> {
        let reject = |name: &ObjectName, value: &Expr| {
            last_ident(name)
                .map_or(Ok(()), |column| self.reject_untyped_array(&column.value, value, schema))
        };
        let names = match target {
            AssignmentTarget::ColumnName(name) => return reject(name, value),
            AssignmentTarget::Tuple(names) => names,
        };
        match value {
            Expr::Tuple(items) => {
                names.iter().zip(items).try_for_each(|(name, item)| reject(name, item))
            }
            Expr::Subquery(query) => {
                let SetExpr::Select(select) = query.body.as_ref() else { return Ok(()) };
                names.iter().zip(&select.projection).try_for_each(|(name, item)| {
                    match item {
                        SelectItem::UnnamedExpr(item)
                        | SelectItem::ExprWithAlias { expr: item, .. } => reject(name, item),
                        _ => Ok(()),
                    }
                })
            }
            _ => Ok(()),
        }
    }

    /// PostgreSQL's assignment cast of `value` into `column` of this table,
    /// where the replica's text changes with it: [`Self::number_cast`] for a
    /// number held at another scale, [`temporal_assignment_cast`] into a
    /// temporal column, and [`jsonb::assignment_cast`] into a `jsonb` one.
    ///
    /// [`jsonb::assignment_cast`]: crate::impls::jsonb::assignment_cast
    pub(crate) fn column_cast(
        &self,
        column: &str,
        value: &Expr,
        schema: &DB,
        context: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Option<Expr>, Error> {
        if self.text_cols.iter().any(|name| name.eq_ignore_ascii_case(column))
            && crate::impls::character::is_character(value, schema, context)?
        {
            return Ok(Some(Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(value.clone()),
                data_type: sqlparser::ast::DataType::Text,
                format: None,
            }));
        }
        if let Some(cast) = self.number_cast(column, value, schema, context) {
            return Ok(Some(cast));
        }
        let Some((_, data_type)) =
            self.literal_checked_cols.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))
        else {
            return Ok(None);
        };
        if TypeKind::of(data_type, schema) == TypeKind::Jsonb {
            return Ok(crate::impls::jsonb::assignment_cast(value, schema, context));
        }
        temporal_precision_replay_refusal(value, data_type, schema, context)?;
        Ok(temporal_assignment_cast(value, data_type, schema, context))
    }

    /// `value` cast to `column`'s type where the replica holds the number at
    /// another scale than the column does, a literal and a value of unsettled
    /// scale left as written.
    fn number_cast(
        &self,
        column: &str,
        value: &Expr,
        schema: &DB,
        context: &crate::options::TranslationContext<'_, DB>,
    ) -> Option<Expr> {
        let (_, data_type) =
            self.number_cols.iter().find(|(name, _)| name.eq_ignore_ascii_case(column))?;
        if is_number_literal(value)
            || is_bound_parameter(value)
            || is_default_keyword(value)
            || matches!(value, Expr::Value(ValueWithSpan { value: Value::Null, .. }))
        {
            return None;
        }
        let held = scale_of(value, schema, context);
        let converts = match number_target(data_type, schema)? {
            NumberTarget::Scaled(scale) => {
                held.map_or_else(
                    || {
                        scale > 0
                            && matches!(is_integral_expression(value, schema, context), Ok(true))
                    },
                    |held| held != scale,
                )
            }
            NumberTarget::Unscaled => held.is_some_and(|held| held > 0),
        };
        converts.then(|| {
            Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(value.clone()),
                data_type: data_type.spelled(schema).into_owned(),
                format: None,
            }
        })
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Default for ColumnRewrites<DB> {
    fn default() -> Self {
        Self {
            vector_cols: Vec::new(),
            uuid_cols: Vec::new(),
            numeric_scales: Vec::new(),
            array_cols: Vec::new(),
            literal_checked_cols: Vec::new(),
            typed_text_cols: Vec::new(),
            number_cols: Vec::new(),
            character_cols: Vec::new(),
            text_cols: Vec::new(),
        }
    }
}

/// How a column a number is assigned to holds it in the replica.
enum NumberTarget {
    /// An exact `NUMERIC` holding minor units at this scale.
    Scaled(u32),
    /// An integer, a float or text, holding the number's own value.
    Unscaled,
}

/// How a column of `data_type` holds an assigned number, or `None` for a type
/// no number is assigned to by a cast that changes the replica's value.
fn number_target<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Option<NumberTarget> {
    match TypeKind::of(data_type, schema) {
        TypeKind::Numeric { precision, scale } => {
            let (_, scale) =
                crate::impls::translator_impls::data_type::numeric_precision_and_scale(
                    precision, scale,
                )
                .ok()?;
            Some(NumberTarget::Scaled(scale))
        }
        TypeKind::Integer(_) | TypeKind::Float(_) | TypeKind::Text | TypeKind::VarChar { .. } => {
            Some(NumberTarget::Unscaled)
        }
        _ => None,
    }
}

/// True when `expr` is a number literal, signed or not.
fn is_number_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(ValueWithSpan { value: Value::Number(..), .. }) => true,
        Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, expr } => {
            is_number_literal(expr)
        }
        _ => false,
    }
}

/// Refuses the precision rounding of a non-literal temporal value when
/// re-reading the value would not answer the same way.
pub(crate) fn temporal_precision_replay_refusal<DB: sql_traits::traits::DatabaseLike>(
    value: &Expr,
    data_type: &DB::DataType,
    schema: &DB,
    context: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(kind) =
        crate::impls::temporal_literals::temporal_literal_kind(&TypeKind::of(data_type, schema))
    else {
        return Ok(());
    };
    if kind.rounding_precision().is_none() {
        return Ok(());
    }
    if crate::impls::function_helpers::single_quoted_literal(value).is_some() {
        return Ok(());
    }
    if !crate::impls::replay::is_replayable(value, context) {
        return Err(crate::impls::replay::reject_duplicated_operand(
            "rounding a temporal value to its declared precision",
            value,
        ));
    }
    Ok(())
}

/// `value` cast to the temporal `data_type` it is written into, when the
/// value's zone differs from the column's.
///
/// PostgreSQL applies that cast on assignment, and on the replica it changes
/// the text: a zoneless timestamp into a `timestamptz` column has to become the
/// canonical text, and an instant into a zoneless column has to drop it.
pub(crate) fn temporal_assignment_cast<DB: sql_traits::traits::DatabaseLike>(
    value: &Expr,
    data_type: &DB::DataType,
    schema: &DB,
    context: &crate::options::TranslationContext<'_, DB>,
) -> Option<Expr> {
    use crate::impls::{temporal_literals::TemporalLiteralKind, timezone::TimestampAwareness};
    let kind =
        crate::impls::temporal_literals::temporal_literal_kind(&TypeKind::of(data_type, schema))?;
    // A value whose zone cannot be read keeps the column's own conversion.
    let awareness =
        crate::impls::timezone::timestamp_awareness(value, schema, context).ok().flatten()?;
    let zoned = matches!(kind, TemporalLiteralKind::Timestamp { zoned: true, .. });
    (zoned == (awareness == TimestampAwareness::Naive)).then(|| {
        Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(value.clone()),
            data_type: data_type.spelled(schema).into_owned(),
            format: None,
        }
    })
}

/// True when `expr` is a bound parameter (`$1`, `?1`, etc.).
#[must_use]
pub(crate) fn is_bound_parameter(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(ValueWithSpan { value: Value::Placeholder(_), .. }))
}

/// Emits `CAST(ROUND(expr * 10^scale) AS INTEGER)` for a NUMERIC column
/// parameter.
///
/// Rounding note: SQLite uses float arithmetic; PostgreSQL converts the bound
/// `f64` via its shortest decimal string first, so `1.005_f64 → 100` here but
/// `101` in PostgreSQL.  Bind the pre-computed minor-unit integer for exact
/// matching on such half-boundary values.
pub(crate) fn scale_parameter(expr: Expr, scale: u32) -> Expr {
    let factor = 10_u64.pow(scale);
    let multiplied = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(expr),
        op: BinaryOperator::Multiply,
        right: Box::new(crate::impls::function_helpers::number_literal(&factor.to_string())),
    }));
    let rounded =
        crate::impls::function_helpers::simple_function_expr("ROUND", vec![multiplied], None);
    Expr::Cast {
        expr: Box::new(rounded),
        data_type: DataType::Integer(None),
        format: None,
        kind: CastKind::Cast,
    }
}

/// Applies the storage-representation conversion for a typed column position,
/// a temporal literal read in the zone `site` settles.
pub(crate) fn convert_value_for_column_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    expr: Expr,
    schema: &DB,
    options: &Pg2SqliteOptions,
    site: Option<ZoneSite<'_, '_, DB>>,
) -> Result<Expr, Error> {
    if let Some(length) = crate::impls::character::declared_length(data_type, schema) {
        return crate::impls::character::assigned(expr, length, options);
    }
    let kind = TypeKind::of(data_type, schema);
    let expr = typed_text_literal(data_type, schema, &expr)?.unwrap_or(expr);
    if let Some(scale) = minor_unit_scale(data_type, schema) {
        if is_bound_parameter(&expr) {
            return Ok(scale_parameter(expr, scale));
        }
        if let Some(scaled) = scale_decimal_literal(&expr, scale)? {
            return Ok(scaled);
        }
        return Ok(expr);
    }
    if kind == TypeKind::Uuid {
        match options.get_uuid_representation() {
            Some(crate::traits::UuidRepresentation::Blob) => {
                if is_bound_parameter(&expr) {
                    return Ok(make_uuid_conversion_call(expr, options));
                }
                return maybe_wrap_text_uuid_literal(expr, options);
            }
            Some(crate::traits::UuidRepresentation::Text) => {
                // Parameter passthrough: caller binds the canonical form.
                if !is_bound_parameter(&expr) {
                    return maybe_canonicalize_text_uuid_literal(expr);
                }
                return Ok(expr);
            }
            None => return Ok(expr),
        }
    }
    if stored_vector(data_type, schema)?.is_some() {
        if is_bound_parameter(&expr) {
            return Ok(crate::impls::function_helpers::simple_function_expr(
                "vec_f32",
                vec![expr],
                None,
            ));
        }
        return Ok(maybe_wrap_text_vector_literal(expr));
    }
    if matches!(kind, TypeKind::Array(_)) && is_bound_parameter(&expr) {
        return Err(Error::forward_refusal(
            "a bound parameter in an array position cannot be translated: SQLite stores arrays \
             as JSON and has no way to parse PostgreSQL array text at run time. Bind JSON text \
             (e.g., '[1,2,3]') or use an ARRAY[…] constructor."
                .to_string(),
        ));
    }
    if let Some(special) = float_special_value(data_type, schema, &expr) {
        return special;
    }
    if matches!(kind, TypeKind::Array(_))
        && crate::impls::function_helpers::single_quoted_literal(&expr).is_some()
    {
        return Err(array_text_literal_refusal(&data_type.spelled(schema).to_string()));
    }
    if kind == TypeKind::Bytea {
        return convert_bytea_hex_literal(expr);
    }
    if matches!(kind, TypeKind::Bit { .. } | TypeKind::VarBit { .. }) {
        return convert_bit_literal(expr);
    }
    if let Some(temporal) = crate::impls::temporal_literals::temporal_literal_kind(&kind) {
        return convert_temporal_value(temporal, expr, None, None, None, None, site);
    }
    if kind == TypeKind::Interval {
        return normalize_interval_literal_expr(expr, &data_type.spelled(schema), schema);
    }
    if matches!(kind, TypeKind::Json | TypeKind::Jsonb) {
        return check_json_document_literal(
            &data_type.spelled(schema).to_string(),
            kind == TypeKind::Jsonb,
            expr,
            options,
        );
    }
    Ok(expr)
}

/// Whether a string literal written into a column of this type stands for a
/// boolean or a number, which the column stores as an integer.
pub(crate) fn reads_typed_text<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> bool {
    minor_unit_scale(data_type, schema).is_some()
        || TypeKind::of(data_type, schema) == TypeKind::Boolean
}

/// The literal a string written into a boolean or scaled `NUMERIC` column
/// stands for, which PostgreSQL reads with the column type's input function,
/// or `None` for any other column or expression.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] for text the input function rejects,
/// and for `NaN` and the infinities, which a column of minor units cannot hold.
pub(crate) fn typed_text_literal<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
    expr: &Expr,
) -> Result<Option<Expr>, Error> {
    if minor_unit_scale(data_type, schema).is_some() {
        return numeric_text_literal(expr);
    }
    if TypeKind::of(data_type, schema) == TypeKind::Boolean {
        return boolean_text_literal(expr);
    }
    Ok(None)
}

/// Reads quoted numeric input as a finite number literal.
pub(crate) fn quoted_decimal_as_number(text: &str) -> Option<Expr> {
    let number = PgNumeric::parse(text).ok()?;
    if number.is_nan() || number.is_infinite() {
        return None;
    }
    Some(crate::impls::function_helpers::number_literal(&number.to_string()))
}

fn numeric_text_literal(expr: &Expr) -> Result<Option<Expr>, Error> {
    let Some(text) = crate::impls::function_helpers::single_quoted_literal(expr) else {
        return Ok(None);
    };
    quoted_decimal_as_number(text).map(Some).ok_or_else(|| {
        Error::forward_refusal(format!(
            "'{text}' is not a number a NUMERIC column can hold as minor units, so it cannot be \
             written into one."
        ))
    })
}

fn boolean_text_literal(expr: &Expr) -> Result<Option<Expr>, Error> {
    let Some(text) = crate::impls::function_helpers::single_quoted_literal(expr) else {
        return Ok(None);
    };
    let Some(value) = sql_values::postgres::parse_bool(text) else {
        return Err(Error::forward_refusal(format!(
            "'{text}' is not a boolean PostgreSQL accepts, so it cannot be written into a boolean \
             column."
        )));
    };
    Ok(Some(Expr::Value(Value::Boolean(value).with_empty_span())))
}

/// Converts PostgreSQL's hex-format `bytea` literal into the bytes it names.
///
/// `'\x00ff'` is two bytes on the server, and the text it is written as is
/// six characters. Casting the text is not the same thing: measured,
/// `CAST('\x00ff' AS BLOB)` stores those six characters, so `hex(raw)`
/// answered 5C7830306666 where the server answers 00FF, and a comparison with
/// the real bytes never matched. `unhex` decodes the digits instead.
///
/// The escape format is refused rather than decoded, since the same text is
/// also a perfectly ordinary string and this cannot tell which was meant.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] for a literal that is not in the hex
/// format, carries an odd number of nibbles, or holds a non-hex character.
pub(crate) fn convert_bytea_hex_literal(expr: Expr) -> Result<Expr, Error> {
    let Some(text) = crate::impls::function_helpers::single_quoted_literal(&expr) else {
        return Ok(expr);
    };
    let Some(hex) = text.strip_prefix("\\x") else {
        return Err(Error::forward_refusal(format!(
            "bytea literal '{text}' is not in the PostgreSQL hex format (\\x<hex>). \
             Use the hex format: E.g., '\\x414243' for the bytes 'ABC'."
        )));
    };
    if hex.len() % 2 != 0 {
        return Err(Error::forward_refusal(format!(
            "bytea literal '\\x{hex}' has an odd number of nibbles. \
             PostgreSQL requires pairs of hex digits."
        )));
    }
    if !hex.chars().all(|character| character.is_ascii_hexdigit()) {
        return Err(Error::forward_refusal(format!(
            "bytea literal '\\x{hex}' contains a non-hex character."
        )));
    }
    Ok(crate::impls::function_helpers::simple_function_expr(
        "unhex",
        vec![crate::impls::function_helpers::string_literal(hex)],
        None,
    ))
}

/// Refuses a literal a JSON column cannot hold, and brings a `jsonb` document
/// or bound parameter to the text PostgreSQL prints for it.
///
/// PostgreSQL types the value, so `INSERT INTO t (j) VALUES (1)` over a `jsonb`
/// column answers `column "j" is of type jsonb but expression is of type
/// integer`, where the replica's `TEXT` column would take the number.
pub(crate) fn check_json_document_literal(
    data_type: &impl core::fmt::Display,
    jsonb: bool,
    expr: Expr,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    let Expr::Value(ValueWithSpan { value, .. }) = &expr else { return Ok(expr) };
    match value {
        Value::SingleQuotedString(text) if jsonb => {
            Ok(crate::impls::function_helpers::string_literal(
                &crate::impls::jsonb::canonical_text(text)?,
            ))
        }
        Value::Placeholder(_) if jsonb => {
            let functions =
                crate::impls::jsonb::functions(options, &format!("the parameter {expr}"))?;
            Ok(crate::impls::function_helpers::simple_function_expr(
                &functions.canonical,
                vec![expr],
                None,
            ))
        }
        Value::SingleQuotedString(_) | Value::Null | Value::Placeholder(_) => Ok(expr),
        other => {
            Err(Error::forward_refusal(format!(
                "{other} is not a document a {data_type} column can hold: PostgreSQL answers \
                 `column is of type {data_type} but expression is of type ...` for a value that \
                 is not JSON text, where the replica's TEXT column would take it. Write the \
                 document as a string, as '{other}'."
            )))
        }
    }
}

/// The refusal for MySQL's `ALTER VIEW ... AS`, which PostgreSQL rejects.
///
/// Raised before the translation schema is built, since the schema refuses
/// the statement too, and this message is the one that names the fix.
pub(crate) fn alter_view_as_refusal(statement: &Statement) -> Error {
    Error::forward_refusal(format!(
        "{statement} is MySQL syntax, which PostgreSQL rejects with `syntax error at or near \
         \"AS\"`. Redefine the view with CREATE OR REPLACE VIEW instead."
    ))
}

/// Rewrites a string literal in an interval column or cast position to the
/// text PostgreSQL stores for that type, or refuses what PostgreSQL refuses.
pub(crate) fn normalize_interval_literal_expr<DB: sql_traits::traits::DatabaseLike>(
    expr: Expr,
    data_type: &DataType,
    schema: &DB,
) -> Result<Expr, Error> {
    let Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(text), span }) = &expr else {
        return Ok(expr);
    };
    let typmod =
        crate::impls::interval::interval_data_type_typmod(data_type, schema)?.unwrap_or_default();
    let normalized = crate::impls::interval::normalize_interval_literal(text, typmod)?;
    Ok(Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(normalized), span: *span }))
}

/// Where a temporal value is translated, the schema and the request that
/// settle the zone a conversion reads.
pub(crate) struct ZoneSite<'s, 'o, DB: sql_traits::traits::DatabaseLike> {
    pub(crate) schema: &'s DB,
    pub(crate) options: &'s crate::options::TranslationContext<'o, DB>,
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for ZoneSite<'_, '_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for ZoneSite<'_, '_, DB> {}

/// Rewrites a string literal in a temporal column position to the text
/// PostgreSQL prints for it, or refuses what PostgreSQL refuses.
///
/// At a `site` of the forward direction a `timestamptz` written without an
/// offset reads in the request's zone, and a `timetz` written without one
/// takes the zone's offset now. Without one the text is the replica's own,
/// which holds an instant in UTC. Anything that is not a string literal
/// passes through: a function call, a parameter or an already-translated
/// expression carries no text to read.
pub(crate) fn normalize_temporal_literal_expr<DB: sql_traits::traits::DatabaseLike>(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    expr: Expr,
    site: Option<ZoneSite<'_, '_, DB>>,
) -> Result<Expr, Error> {
    use crate::impls::{
        expr_helpers::concat,
        function_helpers::single_quoted_literal,
        temporal_literals::{TemporalLiteralKind, normalize_temporal_literal},
        zone_clock::{offset_now, zoned_wall_clock},
    };
    let Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(text), span }) = &expr else {
        return Ok(expr);
    };
    let operation = format!("'{text}'");
    let offset_of = |local: &str| {
        let Some(site) = site else { return Ok(0) };
        site.options
            .request_zone(site.schema)
            .map_err(|unavailable| unavailable.refusal(&operation, "read a wall clock in"))?
            .offset_at(local)
    };
    let normalized = normalize_temporal_literal(kind, text, &offset_of)?;
    let literal = |text: String| {
        Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(text), span: *span })
    };
    let Some(site) = site.filter(|_| {
        matches!(kind, TemporalLiteralKind::Time { zoned: true, .. })
            && !normalized.contains(['+', '-'])
    }) else {
        return Ok(literal(normalized));
    };
    let zoned = zoned_wall_clock(&operation, "read the UTC offset of", site.schema, site.options)?;
    let offset = offset_now(zoned);
    Ok(match single_quoted_literal(&offset) {
        Some(offset) => literal(format!("{normalized}{offset}")),
        None => concat(literal(normalized), offset),
    })
}

/// `text`, already in the form a column of `kind` holds, rounded to the
/// kind's declared precision.
pub(crate) fn round_column_text(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    text: Expr,
) -> Expr {
    use crate::impls::{
        datetime_helpers::{round_naive_timestamp, round_time, round_timestamptz, round_timetz},
        temporal_literals::TemporalLiteralKind::{Time, Timestamp},
    };
    match kind {
        Time { zoned: true, precision: Some(precision) } => {
            round_timetz(&text, precision, text.clone())
        }
        Time { zoned: false, precision: Some(precision) } => {
            round_time(&text, precision, text.clone())
        }
        Timestamp { zoned: true, precision: Some(precision) } => round_timestamptz(text, precision),
        Timestamp { zoned: false, precision: Some(precision) } => {
            round_naive_timestamp(&text, precision, text.clone())
        }
        _ => text,
    }
}

/// Brings a value written into, or compared with, a temporal column to the
/// text that column holds.
///
/// A literal is normalised. A `timestamptz` column takes the canonical text of
/// a timestamp SQLite's date functions computed, and every other temporal
/// column takes its own form of a canonical `timestamptz`. `source` is the
/// value's own zone where it is known, and decides a value that is neither: a
/// zoneless one is moved to the canonical text and an instant to the column's
/// form. Anything else already holds the column's text. A read that `zone`
/// settles on a zone other than UTC answers from that zone's wall clock.
/// `written` and `operation` name the operand and the read as written, so a
/// refusal for an operand the read names twice can show both, and `site`
/// settles the zone a literal reads in, none reading the replica's own text.
pub(crate) fn convert_temporal_value<DB: sql_traits::traits::DatabaseLike>(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    mut expr: Expr,
    source: Option<crate::impls::timezone::TimestampAwareness>,
    zone: Option<crate::impls::zone_clock::ZonedWallClock<'_>>,
    written: Option<&Expr>,
    operation: Option<&str>,
    site: Option<ZoneSite<'_, '_, DB>>,
) -> Result<Expr, Error> {
    use crate::impls::{
        datetime_helpers::{
            build_strftime_call, canonical_timestamptz_call, canonical_timestamptz_value,
            take_canonical_timestamptz_operand,
        },
        replay::{is_replayable, reject_duplicated_operand},
        temporal_literals::TemporalLiteralKind,
        timezone::TimestampAwareness,
        zone_clock::ZonedWallClock,
    };
    let options = site.map(|site| site.options);
    // An instant's literal text is read on the zone's wall clock like any
    // other.
    if crate::impls::function_helpers::single_quoted_literal(&expr).is_some()
        && source != Some(TimestampAwareness::Aware)
    {
        return normalize_temporal_literal_expr(kind, expr, site);
    }
    // The date functions keep either infinity, which is NULL as a time of day.
    let infinite_answer = match kind {
        TemporalLiteralKind::Time { .. } => crate::impls::temporal_infinity::InfiniteAnswer::Null,
        _ => crate::impls::temporal_infinity::InfiniteAnswer::Same,
    };
    let guarded = |operand: Expr,
                   source: &Expr,
                   finite: &dyn Fn(Expr) -> Result<Expr, Error>|
     -> Result<Expr, Error> {
        match site {
            Some(site) => {
                crate::impls::temporal_infinity::guard(
                    operation.unwrap_or("a temporal write"),
                    written.unwrap_or(source),
                    operand,
                    infinite_answer,
                    site.schema,
                    site.options,
                    finite,
                )
            }
            None => finite(operand),
        }
    };
    if matches!(kind, TemporalLiteralKind::Timestamp { zoned: true, .. }) {
        // A wall clock SQLite's date functions computed names its instant
        // only in the zone, so it is not canonicalised as UTC first.
        if source != Some(TimestampAwareness::Naive) {
            return Ok(round_column_text(kind, canonical_timestamptz_value(expr)));
        }
        let source_expr = expr.clone();
        let value = guarded(expr, &source_expr, &|expr| {
            Ok(match zone {
                Some(zoned @ ZonedWallClock::Zone(_)) => {
                    if zoned.instant_reads_twice()
                        && let (Some(written), Some(options)) = (written, options)
                        && !is_replayable(written, options)
                    {
                        return Err(reject_duplicated_operand(
                            operation.unwrap_or("a temporal write"),
                            written,
                        ));
                    }
                    // The date functions bring any SQLite time value to the
                    // wall clock text the zone's conversion reads.
                    zoned.instant(build_strftime_call("%Y-%m-%d %H:%M:%f", expr))
                }
                Some(ZonedWallClock::Utc) | None => canonical_timestamptz_call(expr),
            })
        })?;
        return Ok(round_column_text(kind, value));
    }
    // The operand of a canonical call is any SQLite time value, not text the
    // slicing builders read. A value named on its own is a column's or a
    // canonical call's own text, which they can read.
    let (instant, is_text) = match take_canonical_timestamptz_operand(&mut expr) {
        Some(operand) => (operand, false),
        None if source == Some(TimestampAwareness::Aware) => (expr, true),
        // The value already holds the column's text and only the precision
        // rounds it, apart from a `time with time zone` whose offset may be
        // printed as `±HH`.
        None => {
            return Ok(round_column_text(kind, stored_timetz_offset(kind, expr, options)));
        }
    };
    if is_text
        && let Some(options) = options
        && !is_replayable(&instant, options)
    {
        return Err(reject_duplicated_operand("a temporal write", &instant));
    }
    let source_expr = instant.clone();
    guarded(instant, &source_expr, &|instant| {
        if let Some(ZonedWallClock::Zone(clock)) = zone {
            return zoned_temporal_value(
                kind, instant, is_text, clock, written, operation, options,
            );
        }
        Ok(utc_temporal_value(kind, instant, is_text))
    })
}

/// `value` with a `±HH` offset written as the `±HH:MM` a `timetz` column
/// holds, when `kind` is `time with time zone`, and `value` itself otherwise.
///
/// `current_time` prints its offset as PostgreSQL does, `+00` or `+05:30`,
/// and a value already in the column's form passes unchanged. The rewrite
/// reads `value` twice, so an operand that may answer differently each time,
/// such as a subquery over a relation, is left as written, as are a bound
/// parameter, which is stored as bound, and a value with no options to judge
/// it by. One of those holding a `±HH` offset then fails the column's
/// `CHECK`.
fn stored_timetz_offset<DB: sql_traits::traits::DatabaseLike>(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    value: Expr,
    options: Option<&crate::options::TranslationContext<'_, DB>>,
) -> Expr {
    use crate::impls::{
        function_helpers::{number_literal, simple_function_expr, string_literal},
        replay::is_replayable,
        temporal_literals::TemporalLiteralKind,
    };
    let (TemporalLiteralKind::Time { zoned: true, .. }, Some(options)) = (kind, options) else {
        return value;
    };
    if is_bound_parameter(&value) || !is_replayable(&value, options) {
        return value;
    }
    let sign = simple_function_expr(
        "substr",
        vec![value.clone(), number_literal("-3"), number_literal("1")],
        None,
    );
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![sqlparser::ast::CaseWhen {
            condition: Expr::In {
                expr: Box::new(sign),
                target: InTarget::List(vec![string_literal("+"), string_literal("-")]),
                negated: false,
                global: false,
            },
            result: crate::impls::expr_helpers::concat(value.clone(), string_literal(":00")),
        }],
        else_result: Some(Box::new(value)),
    }
}

/// [`convert_temporal_value`] of an instant read in UTC. `is_text` says
/// whether `instant` is the replica's own text, which the slicing builders
/// read, or any SQLite time value.
fn utc_temporal_value(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    instant: Expr,
    is_text: bool,
) -> Expr {
    use crate::impls::{
        datetime_helpers::{
            build_strftime_call, local_time_of, local_timestamp_text, local_timetz_of,
            round_instant, round_time_of_instant,
        },
        function_helpers::simple_function_expr,
        temporal_literals::TemporalLiteralKind,
    };
    match (kind, kind.rounding_precision()) {
        (TemporalLiteralKind::Date, _) => simple_function_expr("date", vec![instant], None),
        (TemporalLiteralKind::Time { zoned: true, .. }, _) if is_text => {
            round_column_text(kind, local_timetz_of(instant))
        }
        (TemporalLiteralKind::Time { zoned: false, .. }, _) if is_text => {
            round_column_text(kind, local_time_of(instant))
        }
        (TemporalLiteralKind::Timestamp { .. }, _) if is_text => {
            round_column_text(kind, local_timestamp_text(instant, None))
        }
        (TemporalLiteralKind::Time { zoned, .. }, Some(precision)) => {
            round_time_of_instant(&instant, precision, zoned)
        }
        (TemporalLiteralKind::Timestamp { .. }, Some(precision)) => {
            round_instant(&instant, precision)
        }
        (TemporalLiteralKind::Time { zoned: true, .. }, None) => {
            build_strftime_call("%H:%M:%S+00:00", instant)
        }
        (TemporalLiteralKind::Time { zoned: false, .. }, None) => {
            simple_function_expr("time", vec![instant], None)
        }
        (TemporalLiteralKind::Timestamp { .. }, None) => {
            simple_function_expr("datetime", vec![instant], None)
        }
    }
}

/// [`convert_temporal_value`] of an instant, read from the wall clock of the
/// request's zone `clock`. `is_text` says whether `instant` is the replica's
/// own text, which the slicing builders read, or any SQLite time value.
///
/// # Errors
///
/// Refuses an operand the wall clock reads twice that cannot be replayed.
fn zoned_temporal_value<DB: sql_traits::traits::DatabaseLike>(
    kind: crate::impls::temporal_literals::TemporalLiteralKind,
    instant: Expr,
    is_text: bool,
    clock: crate::impls::zone_clock::ZoneClock<'_>,
    written: Option<&Expr>,
    operation: Option<&str>,
    options: Option<&crate::options::TranslationContext<'_, DB>>,
) -> Result<Expr, Error> {
    use crate::impls::{
        datetime_helpers::{round_instant, round_time_of_instant, time_of_day},
        expr_helpers::concat,
        function_helpers::{simple_function_expr, string_literal},
        replay::{is_replayable, reject_duplicated_operand},
        temporal_literals::TemporalLiteralKind,
        zone_clock::{OffsetForm, ZoneClock, ZonedWallClock, offset_text},
    };
    // A form naming the operand more than once refuses one it cannot replay.
    // The replica's own text was checked before it got here.
    let replay_guard = || -> Result<(), Error> {
        if !is_text
            && let (Some(written), Some(options)) = (written, options)
            && !is_replayable(written, options)
        {
            return Err(reject_duplicated_operand(operation.unwrap_or("a temporal read"), written));
        }
        Ok(())
    };
    // A zone's function parses `now` only once SQLite computes it.
    let base = if is_text {
        instant.clone()
    } else {
        simple_function_expr("datetime", vec![instant.clone()], None)
    };
    let local = clock.local(base.clone());
    let precision = kind.rounding_precision();
    Ok(match (kind, precision, clock) {
        (TemporalLiteralKind::Date, _, ZoneClock::Offset(offset)) if !is_text => {
            shifted("date", vec![instant], offset)
        }
        (TemporalLiteralKind::Date, _, _) => simple_function_expr("date", vec![local], None),
        (TemporalLiteralKind::Timestamp { .. }, _, _) if is_text => round_column_text(kind, local),
        (TemporalLiteralKind::Timestamp { .. }, Some(precision), _) => {
            replay_guard()?;
            round_instant(&local, precision)
        }
        (TemporalLiteralKind::Timestamp { .. }, None, _) => {
            if clock.reads_twice() {
                replay_guard()?;
            }
            local
        }
        (TemporalLiteralKind::Time { zoned: false, .. }, None, ZoneClock::Offset(offset))
            if !is_text =>
        {
            shifted("time", vec![instant], offset)
        }
        (TemporalLiteralKind::Time { zoned: true, .. }, None, ZoneClock::Offset(offset))
            if !is_text =>
        {
            concat(
                shifted("strftime", vec![string_literal("%H:%M:%S"), instant], offset),
                string_literal(&offset_text(offset, OffsetForm::Stored)),
            )
        }
        (TemporalLiteralKind::Time { zoned, .. }, precision, _) => {
            let time = match precision {
                Some(precision) if !is_text => {
                    replay_guard()?;
                    round_time_of_instant(&local, precision, false)
                }
                _ => time_of_day(local.clone()),
            };
            let time = if zoned {
                if matches!(clock, ZoneClock::Registered(_)) {
                    replay_guard()?;
                }
                concat(time, ZonedWallClock::Zone(clock).offset(local, base, OffsetForm::Stored))
            } else {
                time
            };
            if is_text { round_column_text(kind, time) } else { time }
        }
    })
}

/// A date function over an SQLite time value, shifted onto the clock `offset`
/// seconds east of UTC.
fn shifted(function: &str, mut args: Vec<Expr>, offset: i32) -> Expr {
    use crate::impls::{
        function_helpers::{simple_function_expr, string_literal},
        zone_clock::shift_modifier,
    };
    args.extend(shift_modifier(offset).map(|modifier| string_literal(&modifier)));
    simple_function_expr(function, args, None)
}

/// What a column of this type stores, for the translation manifest.
///
/// Only the read direction needs it: a caller binds and writes what
/// PostgreSQL takes and the emitted SQL converts, so this describes what
/// comes back out rather than what goes in. A type a reader can decode from
/// the emitted SQLite type alone answers `Direct`.
///
/// # Errors
///
/// Returns an error when a `NUMERIC` column's precision and scale cannot be
/// read, which is the same refusal its translation gives.
pub(crate) fn column_storage<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<crate::manifest::ColumnStorage, Error> {
    use crate::manifest::{ColumnStorage, VectorElement};

    if let Some(scaled) =
        crate::impls::translator_impls::data_type::scaled_numeric(data_type, schema)
    {
        let (_, scale) = scaled?;
        return Ok(ColumnStorage::MinorUnits { scale });
    }
    if crate::impls::translator_impls::uuid::is_uuid_data_type(data_type, schema) {
        return Ok(match options.get_uuid_representation() {
            Some(crate::traits::UuidRepresentation::Blob) => ColumnStorage::UuidBlob,
            Some(crate::traits::UuidRepresentation::Text) => ColumnStorage::UuidText,
            // A UUID column with no representation does not translate, so
            // there is no storage to describe.
            None => ColumnStorage::Direct,
        });
    }
    if let Some(vector) = stored_vector(data_type, schema)? {
        return Ok(ColumnStorage::Vector {
            dimensions: vector.dimensions(),
            element: VectorElement::Float32,
        });
    }
    if matches!(TypeKind::of(data_type, schema), TypeKind::Array(_))
        && crate::impls::translator_impls::array::is_json_array_representation(options)
    {
        return Ok(ColumnStorage::JsonArray);
    }
    Ok(ColumnStorage::Direct)
}

/// Whether a literal written into a column of this type has to be read
/// before it is emitted.
///
/// The three cases are a float special SQLite cannot hold, a bit string in
/// one of PostgreSQL's own spellings, and a temporal literal to validate and
/// normalise. An array column joins them because PostgreSQL array text lands
/// in a column holding JSON.
#[must_use]
pub(crate) fn literal_checks_apply<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> bool {
    matches!(
        TypeKind::of(data_type, schema),
        TypeKind::Float(_)
            | TypeKind::Array(_)
            | TypeKind::Interval
            | TypeKind::Json
            | TypeKind::Jsonb
            | TypeKind::Bytea
            | TypeKind::Bit { .. }
            | TypeKind::VarBit { .. }
            | TypeKind::Date
            | TypeKind::Time { .. }
            | TypeKind::Timestamp { .. }
    )
}

/// The value a non-finite float literal stands for in the replica, or `None`
/// when the position holds anything else.
///
/// The infinities become SQLite's REAL infinity. `NaN` is refused, since
/// `CAST('NaN' AS REAL)` is `0.0`, which silently matches `WHERE col = 0`.
pub(crate) fn float_special_value<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
    expr: &Expr,
) -> Option<Result<Expr, Error>> {
    if !matches!(TypeKind::of(data_type, schema), TypeKind::Float(_)) {
        return None;
    }
    let text = crate::impls::function_helpers::single_quoted_literal(expr)?;
    if !is_float_special(text) {
        return None;
    }
    let lowered = text.trim().to_ascii_lowercase();
    if lowered == "nan" {
        return Some(Err(Error::forward_refusal(format!(
            "SQLite cannot hold {text}: CAST('{text}' AS REAL) stores 0.0, which silently matches \
             WHERE col = 0. Store as TEXT and handle in the application, or exclude this column."
        ))));
    }
    Some(Ok(crate::impls::idioms::numeric_infinity(lowered.starts_with('-'))))
}

/// Whether `text` is one of the non-finite floats PostgreSQL reads.
#[must_use]
pub(crate) fn is_float_special(text: &str) -> bool {
    matches!(
        text.to_ascii_lowercase().as_str(),
        "nan" | "infinity" | "-infinity" | "+infinity" | "inf" | "-inf" | "+inf"
    )
}

/// The refusal a string literal in an array position earns.
///
/// The replica stores an array as JSON, so PostgreSQL's own array text lands
/// in a column every later `json_extract` reads, and each one fails with
/// `malformed JSON`.
pub(crate) fn array_text_literal_refusal(data_type: &impl core::fmt::Display) -> Error {
    Error::forward_refusal(format!(
        "a string literal cannot be written into {data_type}: the replica stores arrays as JSON \
         and has no way to parse PostgreSQL array syntax. Use an ARRAY[...] constructor instead."
    ))
}

/// The refusal an `ARRAY[...]` of untyped literals earns where PostgreSQL
/// assigns it to `column` of type `data_type`, or `None` when it is accepted.
///
/// PostgreSQL resolves string literals and `NULL` to `text`, so the
/// constructor is `text[]`, which is assigned only to an array of a character
/// type. `ARRAY['2024-01-01']` into a `date[]` column answers `expression is of
/// type text[]`. A custom element type may be a domain over `text`, which takes
/// it, so it is left alone.
pub(crate) fn untyped_array_refusal<DB: sql_traits::traits::DatabaseLike>(
    column: &str,
    data_type: &DB::DataType,
    value: &Expr,
    schema: &DB,
) -> Option<Error> {
    let element = crate::impls::translator_impls::data_type::array_element_type(data_type, schema)?;
    if matches!(
        TypeKind::of(element, schema),
        TypeKind::Text
            | TypeKind::VarChar { .. }
            | TypeKind::Char { .. }
            | TypeKind::ForeignText
            | TypeKind::Named(_)
            | TypeKind::Enum
            | TypeKind::Vector(_)
    ) || !is_untyped_array(value)
    {
        return None;
    }
    let data_type = data_type.spelled(schema);
    let element = element.spelled(schema);
    Some(Error::forward_refusal(format!(
        "column {column} is {data_type}, and PostgreSQL reads an ARRAY[...] of untyped literals as \
         text[], which it does not assign to {data_type}, so it refuses the value. Type the \
         elements, as in ARRAY['...'::{element}], or cast the array, as in \
         ARRAY[...]::{data_type}."
    )))
}

/// True for a non-empty `ARRAY[...]` holding only string literals, `NULL`,
/// and arrays of the same, which PostgreSQL types as `text[]`.
#[cfg_attr(feature = "std", recursive::recursive)]
fn is_untyped_array(expr: &Expr) -> bool {
    let peeled = unnest(expr);
    let Expr::Array(array) = peeled else { return false };
    !array.elem.is_empty()
        && array.elem.iter().all(|element| {
            let element = unnest(element);
            match element {
                Expr::Value(ValueWithSpan { value, .. }) => {
                    matches!(
                        value,
                        Value::Null
                            | Value::SingleQuotedString(_)
                            | Value::EscapedStringLiteral(_)
                            | Value::UnicodeStringLiteral(_)
                            | Value::DollarQuotedString(_)
                    )
                }
                Expr::Array(_) => is_untyped_array(element),
                _ => false,
            }
        })
}

/// Rewrites a bit-string literal into the digit text a bit column stores.
///
/// A bit column becomes `TEXT` holding the digits, so PostgreSQL's own
/// spellings have to be brought to that form: `B'010'` is a syntax error in
/// SQLite, and `X'1A'` is a blob there while PostgreSQL reads it as the eight
/// bits `00011010`, four per hex digit. A plain string literal is validated,
/// since PostgreSQL answers `"2" is not a valid binary digit` for `'012'`.
pub(crate) fn convert_bit_literal(expr: Expr) -> Result<Expr, Error> {
    let Expr::Value(ValueWithSpan { value, span }) = &expr else { return Ok(expr) };
    let digits = match value {
        Value::SingleQuotedByteStringLiteral(bits)
        | Value::DoubleQuotedByteStringLiteral(bits)
        | Value::SingleQuotedString(bits) => {
            if let Some(invalid) = bits.chars().find(|c| *c != '0' && *c != '1') {
                return Err(Error::forward_refusal(format!(
                    "\"{invalid}\" is not a valid binary digit: a bit column is stored as its \
                     digit text, so '{bits}' would be held where PostgreSQL refuses it. Write a \
                     string of 0 and 1, a B'...' literal, or an X'...' literal."
                )));
            }
            bits.clone()
        }
        Value::HexStringLiteral(hex) => expand_hex_to_bits(hex)?,
        _ => return Ok(expr),
    };
    Ok(Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(digits), span: *span }))
}

/// The bits `X'...'` stands for, four per hex digit, most significant first.
///
/// The refusal is a guard rather than a path: the tokenizer only reads an
/// `X'...'` literal made of hexadecimal digits, so nothing that parses
/// reaches it.
fn expand_hex_to_bits(hex: &str) -> Result<String, Error> {
    let mut bits = String::with_capacity(hex.len() * 4);
    for digit in hex.chars() {
        let value = digit.to_digit(16).ok_or_else(|| {
            Error::forward_refusal(format!(
                "\"{digit}\" is not a valid hexadecimal digit: X'{hex}' cannot be read as a bit \
                 string."
            ))
        })?;
        for shift in (0..4).rev() {
            bits.push(if value >> shift & 1 == 1 { '1' } else { '0' });
        }
    }
    Ok(bits)
}

/// How the text PostgreSQL prints for a `NUMERIC` expression is written, where
/// SQLite's own text of the held value differs.
#[derive(Clone, Copy)]
pub(crate) enum NumericText {
    /// Minor units at their scale, see [`render_minor_units_as_text`].
    MinorUnits(u32),
    /// A plain decimal SQLite holds as a float, whose every value prints at
    /// this one display scale, as `abs(1.50)` prints `1.50` where SQLite
    /// prints `1.5`.
    Decimal(u32),
}

impl NumericText {
    /// The text form of `expr`, or `None` where SQLite's text already reads
    /// as PostgreSQL's or the display scale is not one value.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        expr: &Expr,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Option<Self> {
        if let Some(scale) = scale_of(expr, schema, options).filter(|scale| *scale > 0) {
            return Some(Self::MinorUnits(scale));
        }
        let evaluation =
            crate::impls::scope_context::expression_evaluation(expr, schema, options).ok()?;
        // SQLite prints an infinite float as `Inf`, PostgreSQL as `Infinity`.
        if evaluation.may_be_infinite() {
            return None;
        }
        match *evaluation.numeric_scale_range() {
            sqlparser_expr_eval::Interval {
                low: core::ops::Bound::Included(low),
                high: core::ops::Bound::Included(high),
            } if low == high && low > 0 => Some(Self::Decimal(low)),
            _ => None,
        }
    }

    /// The text of `value`, the translated expression, which is written
    /// twice, so a caller checks it is replayable first.
    #[must_use]
    pub(crate) fn render(self, value: &Expr) -> Expr {
        use crate::impls::{
            expr_helpers::case_when,
            function_helpers::{simple_function_expr, string_literal},
        };

        match self {
            Self::MinorUnits(scale) => render_minor_units_as_text(value, scale),
            // `printf` answers a NULL as `0.00`, so the `CASE` keeps it.
            Self::Decimal(scale) => {
                case_when(
                    is_null(value.clone()),
                    Expr::Value(Value::Null.with_empty_span()),
                    Some(simple_function_expr(
                        "printf",
                        vec![string_literal(&format!("%.{scale}f")), value.clone()],
                        None,
                    )),
                )
            }
        }
    }
}

/// The text PostgreSQL prints for a value held as minor units.
///
/// `printf('%s%d.%0<s>d', sign, whole, fraction)` over integer arithmetic
/// rather than a float division, which is inexact past 2^53: a
/// `NUMERIC(18,2)` holding `9999999999999999.99` rendered as
/// `10000000000000000.00` through `printf('%.2f', v / 100.0)`. The outer
/// `CASE` keeps SQL NULL, which `printf` would answer as `0.00`, and the sign
/// is carried separately because a truncating division of `-50` by `100` is
/// `0` and would lose it.
///
/// `value` is written into four positions, so a caller checks it is
/// replayable first.
#[must_use]
pub(crate) fn render_minor_units_as_text(value: &Expr, scale: u32) -> Expr {
    use crate::impls::{
        expr_helpers::case_when,
        function_helpers::{number_literal, simple_function_expr, string_literal},
    };

    let factor = 10_i128.pow(scale).to_string();
    let absolute = || simple_function_expr("abs", vec![value.clone()], None);
    let sign = case_when(
        Expr::BinaryOp {
            left: Box::new(value.clone()),
            op: BinaryOperator::Lt,
            right: Box::new(number_literal("0")),
        },
        string_literal("-"),
        Some(string_literal("")),
    );
    let whole = Expr::BinaryOp {
        left: Box::new(absolute()),
        op: BinaryOperator::Divide,
        right: Box::new(number_literal(&factor)),
    };
    let fraction = Expr::BinaryOp {
        left: Box::new(absolute()),
        op: BinaryOperator::Modulo,
        right: Box::new(number_literal(&factor)),
    };
    let rendered = simple_function_expr(
        "printf",
        vec![string_literal(&format!("%s%d.%0{scale}d")), sign, whole, fraction],
        None,
    );
    case_when(
        is_null(value.clone()),
        Expr::Value(ValueWithSpan {
            value: Value::Null,
            span: sqlparser::tokenizer::Span::empty(),
        }),
        Some(rendered),
    )
}

/// Rewrites a literal written into `column` as minor units, in place.
///
/// Non-literals pass through: an expression the translator already scaled must
/// not be scaled again.  CASE arms receive the same treatment as bare literals
/// when the expression translator could not infer the scale from the arms
/// alone. Only decimal literals are scaled inside a CASE: an integer arm was
/// already placed at minor-unit scale by the expression translator.
pub(crate) fn scale_literal_for_column(
    value: &mut Expr,
    column: &str,
    scales: &[(String, u32)],
) -> Result<(), Error> {
    let Some((_, scale)) = scales.iter().find(|(name, _)| name.eq_ignore_ascii_case(column)) else {
        return Ok(());
    };
    let scale = *scale;
    if let Expr::Case { conditions, else_result, .. } = value {
        for arm in conditions.iter_mut() {
            if is_decimal_number_literal(&arm.result)
                && let Some(scaled) = scale_decimal_literal(&arm.result, scale)?
            {
                arm.result = scaled;
            }
        }
        if let Some(arm) = else_result.as_deref_mut()
            && is_decimal_number_literal(arm)
            && let Some(scaled) = scale_decimal_literal(arm, scale)?
        {
            *arm = scaled;
        }
        return Ok(());
    }
    if let Some(scaled) = scale_decimal_literal(value, scale)? {
        *value = scaled;
    }
    Ok(())
}

/// True when `expr` is a number literal with a decimal point.
#[cfg_attr(feature = "std", recursive::recursive)]
fn is_decimal_number_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(ValueWithSpan { value: Value::Number(digits, _), .. }) => digits.contains('.'),
        Expr::UnaryOp { expr: inner, .. } => is_decimal_number_literal(inner),
        _ => false,
    }
}

enum AssignmentValue<'source> {
    Column(&'source Ident, &'source Expr),
    Tuple(Vec<&'source Ident>, &'source [Expr]),
    Subquery(Vec<&'source Ident>, &'source Query),
}

#[expect(clippy::large_enum_variant, reason = "keep the scope-local expression on the stack")]
enum TranslatedAssignmentValue<'source> {
    Column(&'source Ident, Expr),
    Tuple(Vec<&'source Ident>, Vec<Expr>),
    Subquery(Vec<&'source Ident>, Box<Query>),
}

impl<'source> AssignmentValue<'source> {
    fn new(target: &'source AssignmentTarget, value: &'source Expr) -> Result<Self, Error> {
        fn column(name: &ObjectName) -> Result<&Ident, Error> {
            last_ident(name).ok_or_else(|| {
                Error::forward_refusal("An assignment target requires a column name.".to_string())
            })
        }
        match target {
            AssignmentTarget::ColumnName(name) => Ok(Self::Column(column(name)?, value)),
            AssignmentTarget::Tuple(names) => {
                let columns = names.iter().map(column).collect::<Result<Vec<_>, _>>()?;
                match value {
                    Expr::Tuple(values) if values.len() == columns.len() => {
                        Ok(Self::Tuple(columns, values))
                    }
                    Expr::Subquery(query) => Ok(Self::Subquery(columns, query)),
                    _ => {
                        Err(Error::forward_refusal(
                            "A tuple assignment requires a matching row or a subquery.".to_string(),
                        ))
                    }
                }
            }
        }
    }

    fn translated(self, value: Expr) -> Result<TranslatedAssignmentValue<'source>, Error> {
        match (self, value) {
            (Self::Column(column, _), value) => {
                Ok(TranslatedAssignmentValue::Column(column, value))
            }
            (Self::Tuple(columns, _), Expr::Tuple(values)) if columns.len() == values.len() => {
                Ok(TranslatedAssignmentValue::Tuple(columns, values))
            }
            (Self::Subquery(columns, _), Expr::Subquery(query)) => {
                Ok(TranslatedAssignmentValue::Subquery(columns, query))
            }
            _ => {
                Err(Error::forward_refusal(
                    "Translation changed the row shape of a tuple assignment.".to_string(),
                ))
            }
        }
    }
}

/// Translates a validated assignment into the columns `rewrites` describes.
fn translate_column_assignment<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    target: &AssignmentTarget,
    source: &Expr,
    schema: &DB,
    options: &D::Options<'_>,
    rewrites: &ColumnRewrites<DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Assignment, Error> {
    let assignment = AssignmentValue::new(target, source)?;
    rewrites.reject_untyped_array_assignment(target, source, schema)?;
    let context = D::forward_context(options);
    let finish = |column: &Ident, value| {
        rewrites.finish_value(
            &column.value,
            value,
            schema,
            D::config(options),
            context.map(|options| ZoneSite { schema, options }),
        )
    };
    let cast = match context {
        Some(context) => {
            let scope = match &assignment {
                AssignmentValue::Subquery(_, query) => {
                    ColumnScope::from_query(
                        query,
                        context.written_schema().unwrap_or(schema),
                        sql_traits::structs::IdentifierCase::AsWritten,
                    )
                    .ok()
                }
                _ => None,
            };
            let scoped = scope.as_ref().map(|scope| context.with_scope(scope));
            let context = scoped.as_ref().unwrap_or(context);
            let mut changed = false;
            let mut convert = |column: &&Ident, value: Expr| {
                let cast = rewrites.column_cast(&column.value, &value, schema, context)?;
                changed |= cast.is_some();
                Ok(cast.unwrap_or(value))
            };
            match &assignment {
                AssignmentValue::Column(column, value) => {
                    rewrites.column_cast(&column.value, value, schema, context)?
                }
                AssignmentValue::Tuple(columns, values) => {
                    let values = columns
                        .iter()
                        .zip(*values)
                        .map(|(column, value)| convert(column, value.clone()))
                        .collect::<Result<Vec<_>, Error>>()?;
                    changed.then_some(Expr::Tuple(values))
                }
                AssignmentValue::Subquery(columns, source) => {
                    let mut query = (*source).clone();
                    crate::impls::translator_impls::insert::for_each_insert_position(
                        query.body.as_mut(),
                        columns,
                        &mut convert,
                    )?;
                    changed.then_some(Expr::Subquery(Box::new(query)))
                }
            }
        }
        None => None,
    };
    let value = D::translate_expr(cast.as_ref().unwrap_or(source), schema, options, emit)?;
    let value = match assignment.translated(value)? {
        TranslatedAssignmentValue::Column(column, value) => finish(column, value)?,
        TranslatedAssignmentValue::Tuple(columns, values) => {
            Expr::Tuple(
                columns
                    .into_iter()
                    .zip(values)
                    .map(|(column, value)| finish(column, value))
                    .collect::<Result<Vec<_>, Error>>()?,
            )
        }
        TranslatedAssignmentValue::Subquery(columns, mut query) => {
            crate::impls::translator_impls::insert::for_each_insert_position(
                query.body.as_mut(),
                &columns,
                &mut |column, value| finish(column, value),
            )?;
            Expr::Subquery(query)
        }
    };
    Ok(Assignment { target: target.clone(), value })
}

/// Translates the assignments and `WHERE` of a conflict update.
pub(crate) fn translate_on_conflict_do_update<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    do_update: &sqlparser::ast::DoUpdate,
    schema: &DB,
    options: &D::Options<'_>,
    rewrites: &ColumnRewrites<DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::DoUpdate, Error> {
    let assignments = do_update
        .assignments
        .iter()
        .map(|a| {
            translate_column_assignment::<D, DB>(
                &a.target, &a.value, schema, options, rewrites, emit,
            )
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let selection = do_update
        .selection
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;
    Ok(sqlparser::ast::DoUpdate { assignments, selection })
}

/// Translates the `WHERE` predicate of a column conflict target, which picks
/// a partial unique index as the arbiter in both dialects. The predicate
/// translates without subqueries, since SQLite compares it structurally
/// against the partial index's own predicate, which carries the inline key
/// the DDL emits.
pub(crate) fn translate_conflict_predicate<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    conflict_target: &mut Option<sqlparser::ast::ConflictTarget>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(), Error> {
    if let Some(sqlparser::ast::ConflictTarget::Columns { predicate: Some(predicate), .. }) =
        conflict_target
    {
        if D::IS_FORWARD {
            let ctx = required_forward_context::<D, DB>(options);
            let without = ctx.without_subqueries();
            *predicate = <sqlparser::ast::Expr as crate::traits::translator::TranslatorWithContext>::translate_with_warnings(
                predicate,
                schema,
                &without,
                emit,
            )?;
        } else {
            *predicate = D::translate_expr(predicate, schema, options, emit)?;
        }
    }
    Ok(())
}

/// True when `expr` is the bare `DEFAULT` keyword.
///
/// `sqlparser` has no `Expr` variant for it: `DEFAULT` is not reserved in
/// expression position, so it arrives as a plain identifier, which is why this
/// is a name comparison rather than a pattern match. A column genuinely called
/// `default` has to be quoted to be referenced, and a quoted identifier is not
/// matched here.
#[must_use]
pub(crate) fn is_default_keyword(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Identifier(ident)
            if ident.quote_style.is_none() && ident.value.eq_ignore_ascii_case("default")
    )
}

/// True when `expr` carries the `DEFAULT` keyword, directly or as a tuple
/// element.
#[must_use]
pub(crate) fn carries_default_keyword(expr: &Expr) -> bool {
    match expr {
        Expr::Tuple(items) => items.iter().any(is_default_keyword),
        other => is_default_keyword(other),
    }
}

/// Substitutes the declared default for a `DEFAULT` keyword an assignment
/// writes, or answers `None` when there is nothing to substitute.
///
/// PostgreSQL accepts the keyword in an UPDATE assignment and in a DO UPDATE
/// list, storing the declared default, NULL when none is declared, measured
/// on PostgreSQL 16. The substituted expression is the raw PostgreSQL default,
/// so the caller's ordinary translate and finish pipeline scales and wraps it
/// like any written value. The tuple spelling substitutes per position.
pub(crate) fn substituted_assignment_default<DB: sql_traits::traits::DatabaseLike>(
    target: &AssignmentTarget,
    value: &Expr,
    table: &<DB as DatabaseLike>::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, Error> {
    let mut default_for = |name: &ObjectName| -> Result<Expr, Error> {
        match last_ident(name) {
            Some(column) => {
                crate::impls::translator_impls::insert::default_expr_for_column(
                    table,
                    &column.value,
                    schema,
                    options,
                    emit,
                )
            }
            None => Err(default_outside_an_insert_error()),
        }
    };

    match target {
        AssignmentTarget::ColumnName(name) => {
            if is_default_keyword(value) {
                default_for(name).map(Some)
            } else {
                Ok(None)
            }
        }
        AssignmentTarget::Tuple(names) => {
            let Expr::Tuple(items) = value else { return Ok(None) };
            if items.len() != names.len() || !items.iter().any(is_default_keyword) {
                return Ok(None);
            }
            names
                .iter()
                .zip(items)
                .map(
                    |(name, item)| {
                        if is_default_keyword(item) { default_for(name) } else { Ok(item.clone()) }
                    },
                )
                .collect::<Result<Vec<_>, Error>>()
                .map(|items| Some(Expr::Tuple(items)))
        }
    }
}

/// Whether `name` is a column of `table` computed from a generation
/// expression.
///
/// # Errors
///
/// Returns an error when the schema cannot look the column up.
pub(crate) fn is_generated_expression_column<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    table: &<DB as DatabaseLike>::Table,
    schema: &DB,
) -> Result<bool, Error> {
    let Some(column) = last_ident(name) else { return Ok(false) };
    Ok(table
        .column(&column.value, schema, COLUMN_LOOKUP_CASE)?
        .is_some_and(|column| column.generation_expression().is_some()))
}

/// `assignments` without each `DEFAULT` written for a generated column of
/// `table`, borrowed when there is none.
///
/// PostgreSQL accepts the keyword there and keeps computing the column from
/// its expression, where SQLite refuses any assignment to a generated column.
/// Leaving the assignment out keeps the column to its expression in both. A
/// tuple assignment loses the positions such a `DEFAULT` holds.
///
/// # Errors
///
/// Returns an error when the schema cannot look a column up, or when every
/// assignment is such a `DEFAULT`, which leaves SQLite nothing to assign.
pub(crate) fn without_generated_defaults<'a, DB: sql_traits::traits::DatabaseLike>(
    assignments: &'a [Assignment],
    table: &<DB as DatabaseLike>::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Cow<'a, [Assignment]>, Error> {
    let generated_default = |name: &ObjectName, value: &Expr| -> Result<bool, Error> {
        Ok(is_default_keyword(value) && is_generated_expression_column(name, table, schema)?)
    };
    let mut drops_any = false;
    for assignment in assignments {
        drops_any = match (&assignment.target, &assignment.value) {
            (AssignmentTarget::ColumnName(name), value) => generated_default(name, value)?,
            (AssignmentTarget::Tuple(names), Expr::Tuple(items)) if names.len() == items.len() => {
                let mut any = false;
                for (name, item) in names.iter().zip(items) {
                    any |= generated_default(name, item)?;
                }
                any
            }
            (AssignmentTarget::Tuple(_), _) => false,
        };
        if drops_any {
            break;
        }
    }
    if !drops_any {
        return Ok(Cow::Borrowed(assignments));
    }

    let mut kept = Vec::with_capacity(assignments.len());
    for assignment in assignments {
        match (&assignment.target, &assignment.value) {
            (AssignmentTarget::ColumnName(name), value) if generated_default(name, value)? => {}
            (AssignmentTarget::Tuple(names), Expr::Tuple(items)) if names.len() == items.len() => {
                let mut names_kept = Vec::with_capacity(names.len());
                let mut items_kept = Vec::with_capacity(items.len());
                for (name, item) in names.iter().zip(items) {
                    if !generated_default(name, item)? {
                        names_kept.push(name.clone());
                        items_kept.push(item.clone());
                    }
                }
                match (names_kept.pop(), items_kept.pop()) {
                    (Some(name), Some(value)) if names_kept.is_empty() => {
                        kept.push(Assignment { target: AssignmentTarget::ColumnName(name), value });
                    }
                    (Some(name), Some(value)) => {
                        names_kept.push(name);
                        items_kept.push(value);
                        kept.push(Assignment {
                            target: AssignmentTarget::Tuple(names_kept),
                            value: Expr::Tuple(items_kept),
                        });
                    }
                    _ => {}
                }
            }
            _ => kept.push(assignment.clone()),
        }
    }
    if kept.is_empty() {
        return Err(Error::forward_refusal(
            "every assignment of this UPDATE writes DEFAULT into a generated column, which \
             PostgreSQL accepts and keeps computing from its expression, but SQLite refuses an \
             assignment to a generated column and an UPDATE assigning nothing. Assign another \
             column of the row to itself alongside it.",
        ));
    }
    crate::impls::translator_impls::generated_update::check_dropped_defaults(
        assignments,
        &kept,
        table,
        schema,
        options,
    )?;
    Ok(Cow::Owned(kept))
}

/// Whether the column options declare an identity column, which asks the
/// database to supply the column's values.
///
/// `GENERATED ALWAYS AS (expr) STORED` carries the same AST variant with a
/// generation expression and is a computed column, not one of these.
pub(crate) fn declares_identity(options: &[sqlparser::ast::ColumnOptionDef]) -> bool {
    options.iter().any(|option| {
        matches!(option.option, ColumnOption::Generated { generation_expr: None, .. })
    })
}

/// Whether the column declares `GENERATED ALWAYS AS IDENTITY`, the
/// spelling PostgreSQL lets no statement write a value into.
pub(crate) fn declares_always_identity<DB: sql_traits::traits::DatabaseLike>(
    column: &<DB as DatabaseLike>::Column,
    schema: &DB,
) -> bool {
    column.identity_generation(schema) == Some(IdentityGeneration::Always)
}

/// Refuses a common table expression whose body writes rows.
///
/// PostgreSQL runs `WITH x AS (INSERT ... RETURNING ...) SELECT ... FROM x`
/// and answers the rows the insert returned. SQLite has no data-modifying
/// common table expression at all: the same text answers `near "INSERT":
/// syntax error` when the script runs, which is what the emitted statement
/// did, so nothing was translated and nothing said so.
fn reject_data_modifying_cte(name: &sqlparser::ast::Ident, body: &SetExpr) -> Result<(), Error> {
    let statement = match body {
        SetExpr::Insert(_) => "INSERT",
        SetExpr::Update(_) => "UPDATE",
        SetExpr::Delete(_) => "DELETE",
        SetExpr::Merge(_) => "MERGE",
        _ => return Ok(()),
    };
    Err(Error::forward_refusal(format!(
        "the common table expression {name} is a {statement}, which SQLite has no form of: a \
         common table expression there may only read, so the statement would answer `near \
         \"{statement}\": syntax error` when the script runs. Write the {statement} as its own \
         statement and read the rows back afterwards, using RETURNING if the values are needed."
    )))
}

/// Refuses an `UPDATE` or upsert `DO UPDATE` assignment that writes a key the
/// database generates.
///
/// Two statements PostgreSQL and SQLite answer differently, both measured on
/// PostgreSQL 17 and SQLite 3.46. `SET id = 5` on a `GENERATED ALWAYS AS
/// IDENTITY` column is answered `column "id" can only be updated to DEFAULT`,
/// where a plain assignment to the rowid alias would have succeeded. `SET id
/// = DEFAULT` takes the next sequence value, which SQLite has nothing to
/// stand for in an `UPDATE`: the declared default of a generated key is
/// nothing, so the assignment became `id = NULL` and SQLite answers
/// `datatype mismatch` on a rowid alias. A key the caller may write,
/// `SERIAL` or `GENERATED BY DEFAULT AS IDENTITY`, still takes a value.
pub(crate) fn reject_generated_key_assignment<DB: sql_traits::traits::DatabaseLike>(
    target: &AssignmentTarget,
    value: &Expr,
    table: &<DB as DatabaseLike>::Table,
    schema: &DB,
) -> Result<(), Error> {
    let check = |name: &ObjectName, value: &Expr| -> Result<(), Error> {
        let Some(column) = last_ident(name) else { return Ok(()) };
        let Some(column) = table.column(&column.value, schema, COLUMN_LOOKUP_CASE)? else {
            return Ok(());
        };
        let generated_always = declares_always_identity(column, schema);
        // The stored node spells a serial out as an integer drawing from its
        // sequence.
        let generates_its_own =
            column.identity_generation(schema).is_some() || column.is_serial(schema);
        if is_default_keyword(value) {
            if !generates_its_own {
                return Ok(());
            }
            return Err(Error::forward_refusal(format!(
                "UPDATE ... SET {} = DEFAULT takes the next value of the column's sequence in \
                 PostgreSQL, and SQLite has no such value to reach for in an UPDATE: its \
                 generated key is the rowid, which is assigned on insert only. Write the value \
                 the row is to carry, or delete the row and insert it again.",
                column.column_name()
            )));
        }
        if !generated_always {
            return Ok(());
        }
        Err(Error::forward_refusal(format!(
            "column {} is GENERATED ALWAYS AS IDENTITY and PostgreSQL answers that it can only \
             be updated to DEFAULT, while SQLite would take the assignment. Leave the column \
             out of the UPDATE, or declare it GENERATED BY DEFAULT AS IDENTITY.",
            column.column_name()
        )))
    };

    match target {
        AssignmentTarget::ColumnName(name) => check(name, value),
        AssignmentTarget::Tuple(names) => {
            match value {
                Expr::Tuple(items) if items.len() == names.len() => {
                    names.iter().zip(items).try_for_each(|(name, item)| check(name, item))
                }
                // A query supplies the values, so no position can be shown to
                // be a DEFAULT. PostgreSQL refuses one for a GENERATED ALWAYS
                // column either way.
                other => names.iter().try_for_each(|name| check(name, other)),
            }
        }
    }
}

/// Returns the error for a `DEFAULT` with no column to read a default from.
///
/// A VALUES row of an INSERT and an UPDATE assignment both tie the keyword to
/// a column and substitute the declared default before translation. Anything
/// reaching here is in a position with no column, which PostgreSQL rejects
/// too, or names a table the schema does not hold.
#[must_use]
pub(crate) fn default_outside_an_insert_error() -> Error {
    Error::forward_refusal(
        "DEFAULT stands for a column's declared default, and only a VALUES row of an INSERT or \
     an UPDATE assignment on a declared table ties it to a column. PostgreSQL rejects it in \
     other positions too, and SQLite has no form of it at all."
            .to_string(),
    )
}

/// Extracts a stable-ish variant name from debug output.
#[must_use]
pub(crate) fn debug_variant_name(value: &impl core::fmt::Debug) -> String {
    let debug = format!("{value:?}");
    debug.split(['(', '{', ' ']).next().unwrap_or("Unknown").to_string()
}

/// Translates `expr` using direction `D`, delegating structural recursion to
/// [`crate::impls::expr_helpers::try_map_expr_children`]. Callers should handle
/// direction-specific semantic transforms before falling through.
pub(crate) fn translate_expr_recursive<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    expr: &Expr,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let emit = core::cell::RefCell::new(emit);
    crate::impls::expr_helpers::try_map_expr_children(
        expr,
        &mut |e| D::translate_expr(e, schema, options, &mut **emit.borrow_mut()),
        &mut |q| D::translate_query(q, schema, options, &mut **emit.borrow_mut()),
    )
}

/// Translate the core fields shared by forward and reverse `Delete`
/// translation: `selection`, `from`, `returning`, `order_by`, and `limit`.
#[allow(clippy::type_complexity)]
pub(crate) fn translate_delete_core<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    delete: &sqlparser::ast::Delete,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Option<Expr>, FromTable, Option<Vec<SelectItem>>, Vec<OrderByExpr>, Option<Expr>), Error>
{
    let selection = delete
        .selection
        .as_ref()
        .map(|e| D::translate_expr(e, schema, options, emit))
        .transpose()?;
    let from = map_from_table(&delete.from, |table| {
        translate_table_with_joins::<D, DB>(table, schema, options, emit)
    })?;
    let target = (delete_target(&delete.from).and_then(aliased_target), "DELETE");
    let (rows, returning) = (ReturningRows::delete(delete), delete.returning.as_deref());
    let returning =
        translate_target_returning::<D, DB>(&rows, returning, target, schema, options, emit)?;
    let order_by = delete
        .order_by
        .iter()
        .map(|expr| translate_order_by_expr::<D, DB>(expr, None, schema, options, emit))
        .collect::<Result<Vec<_>, _>>()?;
    let limit = delete
        .limit
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;
    Ok((selection, from, returning, order_by, limit))
}

/// Returns the expression for argument variants that carry one.
#[must_use]
pub(crate) fn function_arg_expr(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
        | FunctionArg::Named { arg: FunctionArgExpr::Expr(expr), .. }
        | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(expr), .. } => Some(expr),
        _ => None,
    }
}

/// Collects expression payloads from function arguments.
#[must_use]
pub(crate) fn function_argument_exprs(args: &FunctionArguments) -> Vec<&Expr> {
    match args {
        FunctionArguments::List(list) => list.args.iter().filter_map(function_arg_expr).collect(),
        _ => Vec::new(),
    }
}

/// Translates all function arguments, recursively translating any expression or
/// subquery payloads.
pub(crate) fn translate_function_arguments<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    args: &FunctionArguments,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<FunctionArguments, Error> {
    translate_function_arguments_with::<D, DB>(args, schema, options, emit, &|expression, emit| {
        D::translate_expr(expression, schema, options, emit)
    })
}

/// Translates argument payloads with `translate`, leaving clauses to `D`.
pub(crate) fn translate_function_arguments_with<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    args: &FunctionArguments,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
    translate: &impl Fn(&Expr, crate::warnings::WarningSink<'_>) -> Result<Expr, Error>,
) -> Result<FunctionArguments, Error> {
    match args {
        FunctionArguments::None => Ok(FunctionArguments::None),
        FunctionArguments::Subquery(query) => {
            Ok(FunctionArguments::Subquery(Box::new(D::translate_query(
                query, schema, options, emit,
            )?)))
        }
        FunctionArguments::List(list) => {
            let translated = list
                .args
                .iter()
                .map(|arg| {
                    translate_function_arg_with::<D, DB>(arg, schema, options, emit, translate)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: list.duplicate_treatment,
                args: translated,
                clauses: translate_function_argument_clauses::<D, DB>(
                    &list.clauses,
                    schema,
                    options,
                    emit,
                )?,
            }))
        }
    }
}

fn translate_function_arg_expr(
    arg: &FunctionArgExpr,
    emit: crate::warnings::WarningSink<'_>,
    translate: &impl Fn(&Expr, crate::warnings::WarningSink<'_>) -> Result<Expr, Error>,
) -> Result<FunctionArgExpr, Error> {
    Ok(match arg {
        FunctionArgExpr::Expr(expr) => FunctionArgExpr::Expr(translate(expr, emit)?),
        FunctionArgExpr::QualifiedWildcard(name) => {
            FunctionArgExpr::QualifiedWildcard(name.clone())
        }
        FunctionArgExpr::Wildcard => FunctionArgExpr::Wildcard,
        FunctionArgExpr::WildcardWithOptions(opts) => {
            FunctionArgExpr::WildcardWithOptions(opts.clone())
        }
    })
}

fn translate_function_arg<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    arg: &FunctionArg,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<FunctionArg, Error> {
    translate_function_arg_with::<D, DB>(arg, schema, options, emit, &|expression, emit| {
        D::translate_expr(expression, schema, options, emit)
    })
}

fn translate_function_arg_with<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    arg: &FunctionArg,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
    translate: &impl Fn(&Expr, crate::warnings::WarningSink<'_>) -> Result<Expr, Error>,
) -> Result<FunctionArg, Error> {
    Ok(match arg {
        FunctionArg::Named { name, arg, operator } => {
            FunctionArg::Named {
                name: name.clone(),
                arg: translate_function_arg_expr(arg, emit, translate)?,
                operator: operator.clone(),
            }
        }
        FunctionArg::ExprNamed { name, arg, operator } => {
            FunctionArg::ExprNamed {
                name: D::translate_expr(name, schema, options, emit)?,
                arg: translate_function_arg_expr(arg, emit, translate)?,
                operator: operator.clone(),
            }
        }
        FunctionArg::Unnamed(arg) => {
            FunctionArg::Unnamed(translate_function_arg_expr(arg, emit, translate)?)
        }
    })
}

pub(crate) fn translate_setting<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    setting: &Setting,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Setting, Error> {
    Ok(Setting {
        key: setting.key.clone(),
        value: D::translate_expr(&setting.value, schema, options, emit)?,
    })
}

fn translate_table_function_args<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    args: &TableFunctionArgs,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableFunctionArgs, Error> {
    Ok(TableFunctionArgs {
        args: args
            .args
            .iter()
            .map(|arg| translate_function_arg::<D, DB>(arg, schema, options, emit))
            .collect::<Result<Vec<_>, _>>()?,
        settings: translate_query_settings::<D, DB>(args.settings.as_ref(), schema, options, emit)?,
    })
}

fn translate_table_version<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    version: &TableVersion,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableVersion, Error> {
    Ok(match version {
        TableVersion::ForSystemTimeAsOf(expr) => {
            TableVersion::ForSystemTimeAsOf(D::translate_expr(expr, schema, options, emit)?)
        }
        TableVersion::TimestampAsOf(expr) => {
            TableVersion::TimestampAsOf(D::translate_expr(expr, schema, options, emit)?)
        }
        TableVersion::VersionAsOf(expr) => {
            TableVersion::VersionAsOf(D::translate_expr(expr, schema, options, emit)?)
        }
        TableVersion::Function(expr) => {
            TableVersion::Function(D::translate_expr(expr, schema, options, emit)?)
        }
        TableVersion::Changes { changes, at, end } => {
            TableVersion::Changes {
                changes: D::translate_expr(changes, schema, options, emit)?,
                at: D::translate_expr(at, schema, options, emit)?,
                end: end
                    .as_ref()
                    .map(|e| D::translate_expr(e, schema, options, emit))
                    .transpose()?,
            }
        }
    })
}

fn translate_table_sample_quantity<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    quantity: &TableSampleQuantity,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableSampleQuantity, Error> {
    Ok(TableSampleQuantity {
        parenthesized: quantity.parenthesized,
        value: D::translate_expr(&quantity.value, schema, options, emit)?,
        unit: quantity.unit,
    })
}

fn translate_table_sample_bucket<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    bucket: &TableSampleBucket,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableSampleBucket, Error> {
    Ok(TableSampleBucket {
        bucket: bucket.bucket.clone(),
        total: bucket.total.clone(),
        on: bucket
            .on
            .as_ref()
            .map(|expr| D::translate_expr(expr, schema, options, emit))
            .transpose()?,
    })
}

fn translate_table_sample<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    sample: &TableSample,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableSample, Error> {
    Ok(TableSample {
        modifier: sample.modifier,
        name: sample.name,
        quantity: sample
            .quantity
            .as_ref()
            .map(|quantity| {
                translate_table_sample_quantity::<D, DB>(quantity, schema, options, emit)
            })
            .transpose()?,
        seed: sample.seed.clone(),
        bucket: sample
            .bucket
            .as_ref()
            .map(|bucket| translate_table_sample_bucket::<D, DB>(bucket, schema, options, emit))
            .transpose()?,
        offset: sample
            .offset
            .as_ref()
            .map(|expr| D::translate_expr(expr, schema, options, emit))
            .transpose()?,
    })
}

fn translate_table_sample_kind<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    sample: &TableSampleKind,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableSampleKind, Error> {
    Ok(match sample {
        TableSampleKind::BeforeTableAlias(sample) => {
            TableSampleKind::BeforeTableAlias(Box::new(translate_table_sample::<D, DB>(
                sample, schema, options, emit,
            )?))
        }
        TableSampleKind::AfterTableAlias(sample) => {
            TableSampleKind::AfterTableAlias(Box::new(translate_table_sample::<D, DB>(
                sample, schema, options, emit,
            )?))
        }
    })
}

fn translate_with_fill<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    with_fill: &WithFill,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<WithFill, Error> {
    Ok(WithFill {
        from: with_fill
            .from
            .as_ref()
            .map(|expr| D::translate_expr(expr, schema, options, emit))
            .transpose()?,
        to: with_fill
            .to
            .as_ref()
            .map(|expr| D::translate_expr(expr, schema, options, emit))
            .transpose()?,
        step: with_fill
            .step
            .as_ref()
            .map(|expr| D::translate_expr(expr, schema, options, emit))
            .transpose()?,
    })
}

pub(crate) fn translate_order_by_expr<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    order_by_expr: &OrderByExpr,
    projection: Option<&[sqlparser::ast::SelectItem]>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<OrderByExpr, Error> {
    let options_out = if D::IS_FORWARD {
        // The two databases default oppositely, PostgreSQL ASC NULLS LAST and
        // DESC NULLS FIRST against SQLite's reverse, so an absent clause is
        // filled in rather than left out. An absent direction is ASC.
        let descending =
            matches!(order_by_expr.options.sort, Some(sqlparser::ast::OrderBySort::Desc));
        sqlparser::ast::OrderByOptions {
            sort: order_by_expr.options.sort.clone(),
            nulls_first: Some(order_by_expr.options.nulls_first.unwrap_or(descending)),
        }
    } else {
        order_by_expr.options.clone()
    };

    let key = D::forward_context(options)
        .map(|ctx| {
            crate::impls::interval::keys::position_key(
                &order_by_expr.expr,
                projection,
                false,
                schema,
                ctx,
                emit,
            )
        })
        .transpose()?;
    Ok(OrderByExpr {
        expr: match key {
            Some(key) => key,
            None => D::translate_expr(&order_by_expr.expr, schema, options, emit)?,
        },
        options: options_out,
        with_fill: order_by_expr
            .with_fill
            .as_ref()
            .map(|with_fill| translate_with_fill::<D, DB>(with_fill, schema, options, emit))
            .transpose()?,
    })
}

fn translate_expr_with_alias<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    expr_with_alias: &ExprWithAlias,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<ExprWithAlias, Error> {
    Ok(ExprWithAlias {
        expr: D::translate_expr(&expr_with_alias.expr, schema, options, emit)?,
        alias: expr_with_alias.alias.clone(),
    })
}

fn translate_pivot_value_source<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    value_source: &PivotValueSource,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<PivotValueSource, Error> {
    Ok(match value_source {
        PivotValueSource::List(values) => {
            PivotValueSource::List(
                values
                    .iter()
                    .map(|value| translate_expr_with_alias::<D, DB>(value, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            )
        }
        PivotValueSource::Any(order_by) => {
            PivotValueSource::Any(
                order_by
                    .iter()
                    .map(|order_by_expr| {
                        translate_order_by_expr::<D, DB>(order_by_expr, None, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        }
        PivotValueSource::Subquery(query) => {
            PivotValueSource::Subquery(Box::new(D::translate_query(query, schema, options, emit)?))
        }
    })
}

fn translate_expr_with_alias_and_order_by<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    expr_with_alias_and_order_by: &ExprWithAliasAndOrderBy,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<ExprWithAliasAndOrderBy, Error> {
    Ok(ExprWithAliasAndOrderBy {
        expr: translate_expr_with_alias::<D, DB>(
            &expr_with_alias_and_order_by.expr,
            schema,
            options,
            emit,
        )?,
        order_by: expr_with_alias_and_order_by.order_by.clone(),
    })
}

fn translate_assignment<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    assignment: &Assignment,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Assignment, Error> {
    Ok(Assignment {
        target: assignment.target.clone(),
        value: D::translate_expr(&assignment.value, schema, options, emit)?,
    })
}

#[allow(clippy::too_many_lines)]
fn translate_pipe_operator<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    pipe_operator: &PipeOperator,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<PipeOperator, Error> {
    Ok(match pipe_operator {
        PipeOperator::Limit { expr, offset } => {
            PipeOperator::Limit {
                expr: D::translate_expr(expr, schema, options, emit)?,
                offset: offset
                    .as_ref()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .transpose()?,
            }
        }
        PipeOperator::Where { expr } => {
            PipeOperator::Where { expr: D::translate_expr(expr, schema, options, emit)? }
        }
        PipeOperator::OrderBy { exprs } => {
            PipeOperator::OrderBy {
                exprs: exprs
                    .iter()
                    .map(|expr| translate_order_by_expr::<D, DB>(expr, None, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Select { exprs } => {
            PipeOperator::Select {
                exprs: exprs
                    .iter()
                    .map(|expr| translate_select_item::<D, DB>(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Extend { exprs } => {
            PipeOperator::Extend {
                exprs: exprs
                    .iter()
                    .map(|expr| translate_select_item::<D, DB>(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Set { assignments } => {
            PipeOperator::Set {
                assignments: assignments
                    .iter()
                    .map(|assignment| {
                        translate_assignment::<D, DB>(assignment, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Drop { columns } => PipeOperator::Drop { columns: columns.clone() },
        PipeOperator::As { alias } => PipeOperator::As { alias: alias.clone() },
        PipeOperator::Aggregate { full_table_exprs, group_by_expr } => {
            PipeOperator::Aggregate {
                full_table_exprs: full_table_exprs
                    .iter()
                    .map(|expr| {
                        translate_expr_with_alias_and_order_by::<D, DB>(expr, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                group_by_expr: group_by_expr
                    .iter()
                    .map(|expr| {
                        translate_expr_with_alias_and_order_by::<D, DB>(expr, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::TableSample { sample } => {
            PipeOperator::TableSample {
                sample: Box::new(translate_table_sample::<D, DB>(
                    sample.as_ref(),
                    schema,
                    options,
                    emit,
                )?),
            }
        }
        PipeOperator::Rename { mappings } => PipeOperator::Rename { mappings: mappings.clone() },
        PipeOperator::Union { set_quantifier, queries } => {
            PipeOperator::Union {
                set_quantifier: *set_quantifier,
                queries: queries
                    .iter()
                    .map(|query| D::translate_query(query, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Intersect { set_quantifier, queries } => {
            if D::IS_FORWARD && matches!(set_quantifier, SetQuantifier::All) {
                return Err(Error::forward_refusal(
                    "INTERSECT ALL is not supported in SQLite. \
                             SQLite INTERSECT always deduplicates. \
                             Use INTERSECT without ALL for the deduplicating form."
                        .to_string(),
                ));
            }
            PipeOperator::Intersect {
                set_quantifier: *set_quantifier,
                queries: queries
                    .iter()
                    .map(|query| D::translate_query(query, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Except { set_quantifier, queries } => {
            if D::IS_FORWARD && matches!(set_quantifier, SetQuantifier::All) {
                return Err(Error::forward_refusal(
                    "EXCEPT ALL is not supported in SQLite. \
                             SQLite EXCEPT always deduplicates. \
                             Use EXCEPT without ALL for the deduplicating form."
                        .to_string(),
                ));
            }
            PipeOperator::Except {
                set_quantifier: *set_quantifier,
                queries: queries
                    .iter()
                    .map(|query| D::translate_query(query, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            }
        }
        PipeOperator::Call { function, alias } => {
            let translated_expr =
                D::translate_expr(&Expr::Function(function.clone()), schema, options, emit)?;
            let Expr::Function(translated_function) = translated_expr else {
                return Err(semantic_refusal_for::<D, DB>(format!(
                    "Pipe CALL translation expected function expression, got {}",
                    debug_variant_name(&translated_expr)
                )));
            };
            PipeOperator::Call { function: translated_function, alias: alias.clone() }
        }
        PipeOperator::Pivot { aggregate_functions, value_column, value_source, alias } => {
            PipeOperator::Pivot {
                aggregate_functions: aggregate_functions
                    .iter()
                    .map(|expr| translate_expr_with_alias::<D, DB>(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                value_column: value_column.clone(),
                value_source: translate_pivot_value_source::<D, DB>(
                    value_source,
                    schema,
                    options,
                    emit,
                )?,
                alias: alias.clone(),
            }
        }
        PipeOperator::Unpivot { value_column, name_column, unpivot_columns, alias } => {
            PipeOperator::Unpivot {
                value_column: value_column.clone(),
                name_column: name_column.clone(),
                unpivot_columns: unpivot_columns.clone(),
                alias: alias.clone(),
            }
        }
        PipeOperator::Join(join) => {
            PipeOperator::Join(translate_join::<D, DB>(join, schema, options, emit)?)
        }
    })
}

pub(crate) fn translate_query_settings<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    settings: Option<&Vec<Setting>>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Vec<Setting>>, Error> {
    settings
        .map(|settings| {
            settings
                .iter()
                .map(|setting| translate_setting::<D, DB>(setting, schema, options, emit))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
}

pub(crate) fn translate_with_clause<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    with: Option<&With>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<With>, Error> {
    with.map(|w| {
        let cte_tables = w
            .cte_tables
            .iter()
            .map(|cte| {
                reject_data_modifying_cte(&cte.alias.name, cte.query.body.as_ref())?;
                Ok(sqlparser::ast::Cte {
                    alias: cte.alias.clone(),
                    query: Box::new(D::translate_query(&cte.query, schema, options, emit)?),
                    from: cte.from.clone(),
                    materialized: cte.materialized,
                    closing_paren_token: cte.closing_paren_token.clone(),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(With { with_token: w.with_token.clone(), recursive: w.recursive, cte_tables })
    })
    .transpose()
}

pub(crate) fn translate_order_by_clause<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    order_by: Option<&OrderBy>,
    projection: Option<&[sqlparser::ast::SelectItem]>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<OrderBy>, Error> {
    order_by
        .map(|ob| -> Result<OrderBy, Error> {
            let kind = match &ob.kind {
                OrderByKind::Expressions(exprs) => {
                    OrderByKind::Expressions(
                        exprs
                            .iter()
                            .map(|expr| {
                                translate_order_by_expr::<D, DB>(
                                    expr, projection, schema, options, emit,
                                )
                            })
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                }
                OrderByKind::All(all) => OrderByKind::All(all.clone()),
            };
            Ok(OrderBy { kind, interpolate: ob.interpolate.clone(), siblings: ob.siblings })
        })
        .transpose()
}

/// SQLite treats negative LIMIT as "no limit"; PostgreSQL rejects it.
fn is_negative_integer_limit(expr: &Expr) -> bool {
    match expr {
        Expr::UnaryOp { op: UnaryOperator::Minus, expr: inner } => {
            matches!(
                inner.as_ref(),
                Expr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) if !n.contains('.')
            )
        }
        Expr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => {
            n.starts_with('-') && !n.contains('.')
        }
        _ => false,
    }
}

pub(crate) fn translate_limit_clause<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    limit_clause: Option<&LimitClause>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<LimitClause>, Error> {
    limit_clause
        .map(|lc| {
            Ok(match lc {
                LimitClause::LimitOffset { limit, offset, limit_by } => {
                    LimitClause::LimitOffset {
                        limit: {
                            let translated = limit
                                .as_ref()
                                .map(|value| D::translate_expr(value, schema, options, emit))
                                .transpose()?;
                            if D::IS_FORWARD {
                                translated
                            } else {
                                translated.filter(|value| !is_negative_integer_limit(value))
                            }
                        },
                        offset: offset
                            .as_ref()
                            .map(|o| {
                                Ok::<_, Error>(sqlparser::ast::Offset {
                                    value: D::translate_expr(&o.value, schema, options, emit)?,
                                    rows: o.rows,
                                })
                            })
                            .transpose()?,
                        limit_by: limit_by
                            .iter()
                            .map(|e| D::translate_expr(e, schema, options, emit))
                            .collect::<Result<Vec<_>, _>>()?,
                    }
                }
                // PostgreSQL has no comma form. The spelling puts the offset
                // first, so `LIMIT 5, 10` is offset 5 and limit 10.
                LimitClause::OffsetCommaLimit { offset, limit } if !D::IS_FORWARD => {
                    LimitClause::LimitOffset {
                        limit: Some(D::translate_expr(limit, schema, options, emit)?),
                        offset: Some(sqlparser::ast::Offset {
                            value: D::translate_expr(offset, schema, options, emit)?,
                            rows: sqlparser::ast::OffsetRows::None,
                        }),
                        limit_by: Vec::new(),
                    }
                }
                LimitClause::OffsetCommaLimit { offset, limit } => {
                    LimitClause::OffsetCommaLimit {
                        offset: D::translate_expr(offset, schema, options, emit)?,
                        limit: D::translate_expr(limit, schema, options, emit)?,
                    }
                }
            })
        })
        .transpose()
}

pub(crate) fn translate_fetch_clause<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    fetch: Option<&Fetch>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Fetch>, Error> {
    fetch
        .map(|f| {
            Ok(Fetch {
                with_ties: f.with_ties,
                percent: f.percent,
                quantity: f
                    .quantity
                    .as_ref()
                    .map(|e| D::translate_expr(e, schema, options, emit))
                    .transpose()?,
            })
        })
        .transpose()
}

pub(crate) fn translate_group_by_expr<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    group_by: &GroupByExpr,
    projection: Option<&[sqlparser::ast::SelectItem]>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<GroupByExpr, Error> {
    Ok(match group_by {
        GroupByExpr::Expressions(exprs, modifiers) => {
            GroupByExpr::Expressions(
                exprs
                    .iter()
                    .map(|e| {
                        let key = D::forward_context(options)
                            .map(|ctx| {
                                crate::impls::interval::keys::position_key(
                                    e, projection, true, schema, ctx, emit,
                                )
                            })
                            .transpose()?;
                        Ok::<Expr, Error>(match key {
                            Some(key) => key,
                            None => D::translate_expr(e, schema, options, emit)?,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                modifiers.clone(),
            )
        }
        GroupByExpr::All(all) => GroupByExpr::All(all.clone()),
    })
}

/// The `PARTITION BY` expression of a window: the position key over an
/// interval operand, or the plain translation.
///
/// # Errors
///
/// Propagates the key's refusal or the plain translation's.
fn window_partition_expr<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    e: &Expr,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let Some(ctx) = D::forward_context(options) else {
        return D::translate_expr(e, schema, options, emit);
    };
    crate::impls::interval::keys::position_key(e, None, false, schema, ctx, emit)
}

pub(crate) fn translate_window_spec<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    spec: &WindowSpec,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<WindowSpec, Error> {
    Ok(WindowSpec {
        window_name: spec.window_name.clone(),
        partition_by: spec
            .partition_by
            .iter()
            .map(|e| window_partition_expr::<D, DB>(e, schema, options, emit))
            .collect::<Result<Vec<_>, _>>()?,
        order_by: spec
            .order_by
            .iter()
            .map(|e| translate_order_by_expr::<D, DB>(e, None, schema, options, emit))
            .collect::<Result<Vec<_>, _>>()?,
        window_frame: spec
            .window_frame
            .as_ref()
            .map(|frame| {
                translate_window_frame::<D, DB>(frame, schema, options, emit, &spec.order_by)
            })
            .transpose()?,
    })
}

pub(crate) fn translate_window_type<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    over: Option<&WindowType>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<WindowType>, Error> {
    match over {
        None => Ok(None),
        Some(WindowType::NamedWindow(name)) => Ok(Some(WindowType::NamedWindow(name.clone()))),
        Some(WindowType::WindowSpec(spec)) => {
            Ok(Some(WindowType::WindowSpec(translate_window_spec::<D, DB>(
                spec, schema, options, emit,
            )?)))
        }
    }
}

/// Translates one bound expression, scaling it to minor units when the
/// enclosing RANGE frame's ORDER BY key is a NUMERIC column.
///
/// A RANGE offset of 1 over NUMERIC(10,2) means "within 1.00 unit" = 100
/// minor units. Non-literal bounds are refused; they may already be in
/// minor-unit scale and double-scaling would silently corrupt results.
fn translate_window_frame_bound<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    bound: &WindowFrameBound,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
    range_numeric_scale: Option<u32>,
) -> Result<WindowFrameBound, Error> {
    // `scale` does not capture `emit`; only `Copy` values are captured so
    // calling it after moving `emit` into `translate_expr` is safe.
    let scale =
        |translated: Expr| -> Result<Expr, Error> {
            let Some(s) = range_numeric_scale else { return Ok(translated) };
            match scale_decimal_literal(&translated, s)? {
                Some(scaled) => Ok(scaled),
                None => Err(Error::forward_refusal(
                    "a RANGE frame bound over a NUMERIC ORDER BY key must be a numeric literal; \
                 write the offset at the column's natural scale (e.g. 1.00 not 1)"
                        .to_string(),
                )),
            }
        };
    Ok(match bound {
        WindowFrameBound::Preceding(Some(e)) => {
            let t = D::translate_expr(e, schema, options, emit)?;
            WindowFrameBound::Preceding(Some(Box::new(scale(t)?)))
        }
        WindowFrameBound::Following(Some(e)) => {
            let t = D::translate_expr(e, schema, options, emit)?;
            WindowFrameBound::Following(Some(Box::new(scale(t)?)))
        }
        other => other.clone(),
    })
}

fn translate_window_frame<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    frame: &WindowFrame,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
    order_by: &[OrderByExpr],
) -> Result<WindowFrame, Error> {
    // For RANGE frames, a literal offset is a value distance, not a row count;
    // when the ORDER BY key is NUMERIC(p,s) the distance must be in minor
    // units.
    let range_numeric_scale = if frame.units == WindowFrameUnits::Range {
        D::forward_context(options).and_then(|ctx| {
            order_by.first().and_then(|ob| {
                let s = scale_of(&ob.expr, schema, ctx)?;
                (s > 0).then_some(s)
            })
        })
    } else {
        None
    };
    Ok(WindowFrame {
        units: frame.units,
        start_bound: translate_window_frame_bound::<D, DB>(
            &frame.start_bound,
            schema,
            options,
            emit,
            range_numeric_scale,
        )?,
        end_bound: frame
            .end_bound
            .as_ref()
            .map(|b| {
                translate_window_frame_bound::<D, DB>(b, schema, options, emit, range_numeric_scale)
            })
            .transpose()?,
        exclusion: frame.exclusion,
    })
}

/// Translate all [`FunctionArgumentClause`] items, recursively translating
/// any [`Expr`] payloads they contain.
pub(crate) fn translate_function_argument_clauses<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    clauses: &[FunctionArgumentClause],
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<FunctionArgumentClause>, Error> {
    clauses
        .iter()
        .map(|clause| translate_function_argument_clause::<D, DB>(clause, schema, options, emit))
        .collect()
}

fn translate_function_argument_clause<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    clause: &FunctionArgumentClause,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<FunctionArgumentClause, Error> {
    Ok(match clause {
        FunctionArgumentClause::OrderBy(order_by_exprs) => {
            FunctionArgumentClause::OrderBy(
                order_by_exprs
                    .iter()
                    .map(|e| translate_order_by_expr::<D, DB>(e, None, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            )
        }
        FunctionArgumentClause::Limit(e) => {
            FunctionArgumentClause::Limit(D::translate_expr(e, schema, options, emit)?)
        }
        FunctionArgumentClause::Having(HavingBound(kind, e)) => {
            FunctionArgumentClause::Having(HavingBound(
                *kind,
                D::translate_expr(e, schema, options, emit)?,
            ))
        }
        FunctionArgumentClause::OnOverflow(ListAggOnOverflow::Truncate { filler, with_count }) => {
            FunctionArgumentClause::OnOverflow(ListAggOnOverflow::Truncate {
                filler: filler
                    .as_ref()
                    .map(|e| D::translate_expr(e, schema, options, emit).map(Box::new))
                    .transpose()?,
                with_count: *with_count,
            })
        }
        other => other.clone(),
    })
}

pub(crate) fn translate_named_windows<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    named_windows: &[NamedWindowDefinition],
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<NamedWindowDefinition>, Error> {
    named_windows
        .iter()
        .map(|nwd| {
            let translated_expr = match &nwd.1 {
                NamedWindowExpr::NamedWindow(ident) => NamedWindowExpr::NamedWindow(ident.clone()),
                NamedWindowExpr::WindowSpec(spec) => {
                    NamedWindowExpr::WindowSpec(translate_window_spec::<D, DB>(
                        spec, schema, options, emit,
                    )?)
                }
            };
            Ok(NamedWindowDefinition(nwd.0.clone(), translated_expr))
        })
        .collect()
}

pub(crate) fn translate_values_rows<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    values: &Values,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Values, Error> {
    Ok(Values {
        explicit_row: values.explicit_row,
        rows: values
            .rows
            .iter()
            .map(|row| -> Result<sqlparser::ast::Parens<Vec<Expr>>, Error> {
                let translated = row
                    .content
                    .iter()
                    .map(|expr| {
                        if D::IS_FORWARD && is_default_keyword(expr) {
                            return Err(default_outside_an_insert_error());
                        }
                        D::translate_expr(expr, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(sqlparser::ast::Parens {
                    opening_token: row.opening_token.clone(),
                    content: translated,
                    closing_token: row.closing_token.clone(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        value_keyword: values.value_keyword,
    })
}

/// Maps all tables in a [`FromTable`] using a caller-provided mapper.
pub(crate) fn map_from_table<E, F>(from: &FromTable, mut mapper: F) -> Result<FromTable, E>
where
    F: FnMut(&TableWithJoins) -> Result<TableWithJoins, E>,
{
    match from {
        FromTable::WithFromKeyword(tables) => {
            Ok(FromTable::WithFromKeyword(
                tables.iter().map(&mut mapper).collect::<Result<Vec<_>, _>>()?,
            ))
        }
        FromTable::WithoutKeyword(tables) => {
            Ok(FromTable::WithoutKeyword(
                tables.iter().map(&mut mapper).collect::<Result<Vec<_>, _>>()?,
            ))
        }
    }
}

/// Maps all table lists in an [`UpdateTableFromKind`] using a caller-provided
/// mapper.
pub(crate) fn map_update_table_from_kind<E, F>(
    from: &UpdateTableFromKind,
    mut mapper: F,
) -> Result<UpdateTableFromKind, E>
where
    F: FnMut(&TableWithJoins) -> Result<TableWithJoins, E>,
{
    match from {
        UpdateTableFromKind::BeforeSet(tables) => {
            Ok(UpdateTableFromKind::BeforeSet(
                tables.iter().map(&mut mapper).collect::<Result<Vec<_>, _>>()?,
            ))
        }
        UpdateTableFromKind::AfterSet(tables) => {
            Ok(UpdateTableFromKind::AfterSet(
                tables.iter().map(&mut mapper).collect::<Result<Vec<_>, _>>()?,
            ))
        }
    }
}

/// The column rewrites of an `UPDATE` target and its table, when the target
/// resolves to one.
///
/// Best-effort: falls back to passthrough for unknown tables (CTEs, etc.).
/// Forward-only. Reverse receives an already-rewritten input, and it never
/// unwraps or unscales, so rewriting there would put the two directions out
/// of step rather than into it.
fn update_target<'schema, D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    update: &sqlparser::ast::Update,
    schema: &'schema DB,
    options: &D::Options<'_>,
) -> Result<(ColumnRewrites<DB>, Option<&'schema <DB as DatabaseLike>::Table>), Error> {
    if !D::IS_FORWARD {
        return Ok((ColumnRewrites::default(), None));
    }
    Ok(match &update.table.relation {
        TableFactor::Table { name, .. } => {
            match resolve_translation_table(schema, name) {
                Ok(Some(table)) => {
                    (ColumnRewrites::of_table(table, schema, D::config(options))?, Some(table))
                }
                _ => (ColumnRewrites::default(), None),
            }
        }
        _ => (ColumnRewrites::default(), None),
    })
}

/// Shared UPDATE translation. Forward rejects joins on the target table.
pub(crate) fn translate_update<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    update: &sqlparser::ast::Update,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::Update, Error> {
    if D::IS_FORWARD && !update.table.joins.is_empty() {
        return Err(Error::forward_refusal(
            "UPDATE with joins on the target table is not supported in SQLite. Use UPDATE ... FROM ... instead."
                .to_string(),
        ));
    }

    let (rewrites, target_table) = update_target::<D, DB>(update, schema, options)?;

    let written = match target_table {
        Some(table) => {
            let context = required_forward_context::<D, DB>(options);
            without_generated_defaults(&update.assignments, table, schema, context)?
        }
        None => Cow::Borrowed(update.assignments.as_slice()),
    };
    let assignments = written
        .iter()
        .map(|a| {
            if D::IS_FORWARD
                && let Some(table) = target_table
            {
                reject_generated_key_assignment(&a.target, &a.value, table, schema)?;
            }
            // PostgreSQL stores the declared default for `SET col = DEFAULT`,
            // so the keyword is substituted before translation, while the
            // default is still the raw PostgreSQL expression.
            let substituted = match target_table {
                Some(table) => {
                    substituted_assignment_default(
                        &a.target,
                        &a.value,
                        table,
                        schema,
                        required_forward_context::<D, DB>(options),
                        emit,
                    )?
                }
                None => None,
            };
            if D::IS_FORWARD && substituted.is_none() && carries_default_keyword(&a.value) {
                return Err(default_outside_an_insert_error());
            }
            let source = substituted.as_ref().unwrap_or(&a.value);
            translate_column_assignment::<D, DB>(
                &a.target, source, schema, options, &rewrites, emit,
            )
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let selection = update
        .selection
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;

    let from = update
        .from
        .as_ref()
        .map(|f| {
            map_update_table_from_kind(f, |table| {
                translate_table_with_joins::<D, DB>(table, schema, options, emit)
            })
        })
        .transpose()?;

    let target = (aliased_target(&update.table.relation), "UPDATE");
    let (rows, returning) = (ReturningRows::update(update), update.returning.as_deref());
    let returning =
        translate_target_returning::<D, DB>(&rows, returning, target, schema, options, emit)?;
    let limit = update
        .limit
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;

    let translated = sqlparser::ast::Update {
        update_token: update.update_token.clone(),
        optimizer_hints: update.optimizer_hints.clone(),
        table: translate_table_with_joins::<D, DB>(&update.table, schema, options, emit)?,
        assignments,
        from,
        selection,
        returning,
        output: update.output.clone(),
        or: update.or,
        order_by: update.order_by.clone(),
        limit,
        on_cluster: update.on_cluster.clone(),
        settings: update.settings.clone(),
    };

    // Route ST_* WHERE predicates through the rtree shadow via IN-subquery.
    // Single-target-table only. UPDATE ... FROM and joined targets pass
    // through.
    if D::IS_FORWARD
        && let Some(rewritten) = crate::impls::translator_impls::postgis::try_rewrite_spatial_update(
            &translated,
            required_forward_context::<D, DB>(options),
        )
    {
        return Ok(rewritten);
    }
    Ok(translated)
}

/// Shared DISTINCT translation. Forward rejects `DISTINCT ON` because SQLite
/// does not support it. Reverse translates `DISTINCT ON` expressions.
pub(crate) fn translate_distinct_shared<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    distinct: Option<&sqlparser::ast::Distinct>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<sqlparser::ast::Distinct>, Error> {
    distinct
        .map(|d| {
            Ok(match d {
                sqlparser::ast::Distinct::On(exprs) => {
                    if D::IS_FORWARD {
                        return Err(Error::forward_refusal(
                            "DISTINCT ON is not supported in SQLite".to_string(),
                        ));
                    }
                    sqlparser::ast::Distinct::On(
                        exprs
                            .iter()
                            .map(|e| D::translate_expr(e, schema, options, emit))
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                }
                sqlparser::ast::Distinct::Distinct => sqlparser::ast::Distinct::Distinct,
                sqlparser::ast::Distinct::All => sqlparser::ast::Distinct::All,
            })
        })
        .transpose()
}

/// Shared TOP translation. Forward clones as-is. Reverse translates quantity.
pub(crate) fn translate_top_shared<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    top: Option<&sqlparser::ast::Top>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<sqlparser::ast::Top>, Error> {
    top.map(|t| {
        if D::IS_FORWARD {
            return Ok(t.clone());
        }
        let quantity = t
            .quantity
            .as_ref()
            .map(|q| -> Result<sqlparser::ast::TopQuantity, Error> {
                match q {
                    sqlparser::ast::TopQuantity::Expr(expr) => {
                        Ok(sqlparser::ast::TopQuantity::Expr(D::translate_expr(
                            expr, schema, options, emit,
                        )?))
                    }
                    sqlparser::ast::TopQuantity::Constant(c) => {
                        Ok(sqlparser::ast::TopQuantity::Constant(*c))
                    }
                }
            })
            .transpose()?;
        Ok(sqlparser::ast::Top { with_ties: t.with_ties, percent: t.percent, quantity })
    })
    .transpose()
}

/// Refuses the SELECT clauses that exist in neither PostgreSQL nor SQLite.
///
/// sqlparser's visitor accepts these dialect extensions on the way in, and
/// every one of them used to translate through into SQL SQLite refuses with a
/// syntax error, measured while fixing R122. Each message names the clause and
/// its home dialect. The empty fields in the rebuilt `Select` below are this
/// guard's postcondition.
fn reject_foreign_select_clauses<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    select: &sqlparser::ast::Select,
) -> Result<(), Error> {
    if !select.lateral_views.is_empty() {
        return Err(unsupported_source_syntax_for::<D, DB>(
            "LATERAL VIEW is HiveQL, and neither PostgreSQL nor SQLite has the clause. \
         PostgreSQL spells lateral iteration as a FROM item, `FROM t, LATERAL (...)`."
                .to_string(),
        ));
    }
    if !select.cluster_by.is_empty() {
        return Err(unsupported_source_syntax_for::<D, DB>(
            "CLUSTER BY is HiveQL, and neither PostgreSQL nor SQLite has the clause. \
         Use ORDER BY."
                .to_string(),
        ));
    }
    if !select.distribute_by.is_empty() {
        return Err(unsupported_source_syntax_for::<D, DB>(
            "DISTRIBUTE BY is HiveQL, and neither PostgreSQL nor SQLite has the clause."
                .to_string(),
        ));
    }
    if !select.sort_by.is_empty() {
        return Err(unsupported_source_syntax_for::<D, DB>(
            "SORT BY is HiveQL, and neither PostgreSQL nor SQLite has the clause. \
         Use ORDER BY."
                .to_string(),
        ));
    }
    if select.qualify.is_some() {
        return Err(unsupported_source_syntax_for::<D, DB>(
            "QUALIFY is Snowflake and Teradata grammar, and neither PostgreSQL nor SQLite has \
         the clause. Filter window function results in an outer query's WHERE."
                .to_string(),
        ));
    }
    if !select.connect_by.is_empty() {
        return Err(unsupported_source_syntax_for::<D, DB>(
            "CONNECT BY is Oracle grammar, and neither PostgreSQL nor SQLite has the clause. \
         Use a recursive CTE, WITH RECURSIVE, for hierarchical queries."
                .to_string(),
        ));
    }
    Ok(())
}

/// Shared SELECT translation used by both forward and reverse paths.
pub(crate) fn translate_select_shared<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    select: &sqlparser::ast::Select,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::Select, Error> {
    if !D::IS_FORWARD
        && let Some(rows) = crate::impls::reverse_translator_impls::json_each_rows::presented_rows(
            select,
            schema,
            D::config(options),
        )
    {
        let rows = rows?;
        let mut rewritten = select.clone();
        rows.rewrite(&mut rewritten)?;
        return translate_select_with_from::<D, DB>(
            &rewritten,
            schema,
            options,
            emit,
            rows.into_relation(),
        );
    }
    let from = select
        .from
        .iter()
        .map(|twj| translate_table_with_joins::<D, DB>(twj, schema, options, emit))
        .collect::<Result<Vec<_>, _>>()?;
    translate_select_with_from::<D, DB>(select, schema, options, emit, from)
}

pub(crate) fn translate_select_forward<DB: sql_traits::traits::DatabaseLike>(
    select: &sqlparser::ast::Select,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::Select, Error> {
    use crate::impls::translator_impls::Forward;

    crate::impls::translator_impls::check_lateral_calls(&select.from, schema, options)?;
    let from = select
        .from
        .iter()
        .map(|twj| translate_table_with_joins::<Forward, DB>(twj, schema, options, emit))
        .collect::<Result<Vec<_>, _>>()?;
    let scope_query = scope_query_after_factor_rewrites(
        select,
        &from,
        options.cte_clause(),
        &options.helper_functions(),
    );
    if let Some(scope_query) = scope_query {
        let scope = sql_traits::structs::ColumnScope::from_query(
            &scope_query,
            schema,
            sql_traits::structs::IdentifierCase::AsWritten,
        )?;
        let whole_rows =
            crate::impls::translator_impls::array::WholeRow::of_relations(&select.from);
        let scoped = options.with_select_scope(&scope, &whole_rows);
        return translate_select_with_from::<Forward, DB>(select, schema, &scoped, emit, from);
    }
    translate_select_with_from::<Forward, DB>(select, schema, options, emit, from)
}

fn translate_select_with_from<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    select: &sqlparser::ast::Select,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
    from: Vec<sqlparser::ast::TableWithJoins>,
) -> Result<sqlparser::ast::Select, Error> {
    reject_foreign_select_clauses::<D, DB>(select)?;
    if D::IS_FORWARD && select.projection.is_empty() {
        return Err(Error::forward_refusal(
            "SQLite queries require at least one output column".to_string(),
        ));
    }
    // PostgreSQL's SELECT ... INTO creates a table; SQLite has no SELECT
    // INTO of its own, and SQLiteDialect parses it only by leniency.
    if let Some(into) = &select.into {
        let targets = into.targets.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        return Err(unsupported_source_syntax_for::<D, DB>(format!(
            "SELECT ... INTO {targets} is PostgreSQL's CREATE TABLE AS shorthand, and SQLite \
             has no SELECT INTO. Write CREATE TABLE {targets} AS SELECT ... instead."
        )));
    }
    let selection = select
        .selection
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;
    let having = select
        .having
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;
    let projection = select
        .projection
        .iter()
        .map(|item| translate_select_item::<D, DB>(item, schema, options, emit))
        .collect::<Result<Vec<_>, _>>()?;
    let prewhere = select
        .prewhere
        .as_ref()
        .map(|expr| D::translate_expr(expr, schema, options, emit))
        .transpose()?;

    let translated = sqlparser::ast::Select {
        select_token: select.select_token.clone(),
        distinct: translate_distinct_shared::<D, DB>(
            select.distinct.as_ref(),
            schema,
            options,
            emit,
        )?,
        top: translate_top_shared::<D, DB>(select.top.as_ref(), schema, options, emit)?,
        top_before_distinct: select.top_before_distinct,
        projection,
        into: None,
        from,
        lateral_views: Vec::new(),
        prewhere,
        selection,
        group_by: translate_group_by_expr::<D, DB>(
            &select.group_by,
            Some(&select.projection),
            schema,
            options,
            emit,
        )?,
        cluster_by: Vec::new(),
        distribute_by: Vec::new(),
        sort_by: Vec::new(),
        having,
        named_window: translate_named_windows::<D, DB>(
            &select.named_window,
            schema,
            options,
            emit,
        )?,
        qualify: None,
        window_before_qualify: select.window_before_qualify,
        value_table_mode: select.value_table_mode,
        connect_by: Vec::new(),
        flavor: select.flavor,
        exclude: select.exclude.clone(),
        optimizer_hints: select.optimizer_hints.clone(),
        select_modifiers: select.select_modifiers.clone(),
    };

    if D::IS_FORWARD
        && let Some(rewritten) = crate::impls::interval::keys::distinct_select(
            select,
            &translated,
            schema,
            required_forward_context::<D, DB>(options),
        )?
    {
        return Ok(rewritten);
    }
    // Hooked here so DISTINCT ON and GROUPING SETS rewrites that call this
    // helper directly also receive spatial rewriting.
    if D::IS_FORWARD
        && let Some(rewritten) = crate::impls::translator_impls::postgis::try_rewrite_spatial_select(
            &translated,
            required_forward_context::<D, DB>(options),
        )
    {
        return Ok(rewritten);
    }
    Ok(translated)
}

/// Removes the parentheses PostgreSQL allows around an operand of a set
/// operation, which SQLite has no form of.
///
/// `(SELECT a FROM t) UNION (SELECT a FROM t)` was emitted as written and
/// answered `near "(": syntax error`, where PostgreSQL answers 1, 2. A bare
/// parenthesised branch loses nothing when the parentheses go: the operand is
/// the query inside. A branch carrying its own ordering or limit, which
/// PostgreSQL also allows and which SQLite cannot take as an operand either,
/// becomes a select over it as a derived table, so `(SELECT a FROM t ORDER BY
/// a LIMIT 1) UNION (SELECT b FROM t ORDER BY b DESC LIMIT 1)` keeps
/// answering 1, 30.
#[cfg_attr(feature = "std", recursive::recursive)]
fn unparenthesize_compound_operand(operand: sqlparser::ast::SetExpr) -> sqlparser::ast::SetExpr {
    use sqlparser::ast::SetExpr;

    let SetExpr::Query(query) = operand else { return operand };
    let carries_its_own_clauses = query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || query.fetch.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || query.for_clause.is_some()
        || !query.locks.is_empty()
        || !query.pipe_operators.is_empty();
    if !carries_its_own_clauses {
        return unparenthesize_compound_operand(*query.body);
    }
    select_over(query)
}

/// `SELECT * FROM (<query>)`, one operand however compound `query` is.
pub(crate) fn select_over(query: Box<sqlparser::ast::Query>) -> sqlparser::ast::SetExpr {
    sqlparser::ast::SetExpr::Select(Box::new(crate::impls::query_builder::make_simple_select(
        vec![sqlparser::ast::SelectItem::Wildcard(
            sqlparser::ast::WildcardAdditionalOptions::default(),
        )],
        crate::impls::query_builder::from_relation(sqlparser::ast::TableFactor::Derived {
            lateral: false,
            subquery: query,
            alias: None,
            sample: None,
        }),
        None,
    )))
}

/// `right`, the right operand of `op` and `quantifier`, as SQLite reads it
/// in that place once printed without parentheses.
///
/// SQLite reads a chain of set operations left to right, so a compound on
/// the right would take the operation before it as its own left operand.
/// A chain of unions under a union keeps its rows written with the outer
/// operator throughout, `x UNION (a UNION ALL b)` keeping what `x UNION a
/// UNION b` keeps, which also leaves the step of a recursive `WITH` at the
/// level SQLite requires of it. Any other compound becomes a select over it,
/// so `SELECT 1 UNION SELECT 2 INTERSECT SELECT 2` keeps answering 1, 2.
fn grouped_right_operand(
    op: SetOperator,
    quantifier: SetQuantifier,
    mut right: sqlparser::ast::SetExpr,
) -> sqlparser::ast::SetExpr {
    use sqlparser::ast::SetExpr;

    if !matches!(right, SetExpr::SetOperation { .. }) {
        return right;
    }
    let all = matches!(quantifier, SetQuantifier::All);
    if op == SetOperator::Union
        && matches!(quantifier, SetQuantifier::All | SetQuantifier::Distinct | SetQuantifier::None)
        && union_chain(&right, all)
    {
        relabel_union_chain(&mut right, quantifier);
        return right;
    }
    select_over(Box::new(crate::impls::query_builder::make_query(None, right)))
}

/// Whether `expr` prints as a chain of unions only, each `UNION ALL` where
/// `all`.
fn union_chain(expr: &sqlparser::ast::SetExpr, all: bool) -> bool {
    match expr {
        sqlparser::ast::SetExpr::SetOperation { op, set_quantifier, left, right } => {
            *op == SetOperator::Union
                && (matches!(set_quantifier, SetQuantifier::All)
                    || (!all
                        && matches!(set_quantifier, SetQuantifier::Distinct | SetQuantifier::None)))
                && union_chain(left, all)
                && union_chain(right, all)
        }
        _ => true,
    }
}

/// Writes every union of the chain `expr` with `quantifier`.
fn relabel_union_chain(expr: &mut sqlparser::ast::SetExpr, quantifier: SetQuantifier) {
    if let sqlparser::ast::SetExpr::SetOperation { set_quantifier, left, right, .. } = expr {
        *set_quantifier = quantifier;
        relabel_union_chain(left, quantifier);
        relabel_union_chain(right, quantifier);
    }
}

/// Shared `SetExpr` translation. Forward errors on `Table` and `Merge`.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn translate_set_expr_shared<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    set_expr: &sqlparser::ast::SetExpr,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::SetExpr, Error> {
    use sqlparser::ast::SetExpr;
    Ok(match set_expr {
        SetExpr::Select(select) if select.from.is_empty() => {
            SetExpr::Select(Box::new(translate_select_shared::<D, DB>(
                select, schema, options, emit,
            )?))
        }
        SetExpr::Select(select) => {
            // Each SELECT resolves against its own FROM, so nested subqueries
            // stay uncopied.
            let mut scope_query = relations_scope_query(select.from.clone());
            scope_query.with = D::cte_clause(options).cloned();
            let scope_substitute = scope_query_for(&scope_query);
            let scope = sql_traits::structs::ColumnScope::from_query(
                scope_substitute.as_ref().unwrap_or(&scope_query),
                schema,
                sql_traits::structs::IdentifierCase::AsWritten,
            )?;
            let scoped = D::with_scope(options, &scope);
            let translated = match D::forward_context(&scoped) {
                Some(context) => translate_select_forward(select, schema, context, emit)?,
                None => translate_select_shared::<D, DB>(select, schema, &scoped, emit)?,
            };
            SetExpr::Select(Box::new(translated))
        }
        SetExpr::Query(query) => {
            SetExpr::Query(Box::new(D::translate_query(query, schema, options, emit)?))
        }
        SetExpr::SetOperation { op, set_quantifier, left, right } => {
            if D::IS_FORWARD
                && matches!(set_quantifier, SetQuantifier::All)
                && matches!(op, SetOperator::Except | SetOperator::Intersect)
            {
                return Err(Error::forward_refusal(format!(
                    "{op} ALL is not supported in SQLite. SQLite {op} always deduplicates. \
                             Use {op} without the ALL quantifier for the deduplicating form."
                )));
            }
            if D::IS_FORWARD
                && !matches!(set_quantifier, SetQuantifier::All | SetQuantifier::AllByName)
            {
                refuse_set_operation_over_interval::<D, DB>(*op, left, right, schema, options)?;
            }
            let mut translated_left =
                translate_set_expr_shared::<D, DB>(left, schema, options, emit)?;
            let mut translated_right =
                translate_set_expr_shared::<D, DB>(right, schema, options, emit)?;
            if D::IS_FORWARD {
                translated_left = unparenthesize_compound_operand(translated_left);
                translated_right = grouped_right_operand(
                    *op,
                    *set_quantifier,
                    unparenthesize_compound_operand(translated_right),
                );
            }
            SetExpr::SetOperation {
                op: *op,
                set_quantifier: *set_quantifier,
                left: Box::new(translated_left),
                right: Box::new(translated_right),
            }
        }
        SetExpr::Values(values) => {
            SetExpr::Values(translate_values_rows::<D, DB>(values, schema, options, emit)?)
        }
        SetExpr::Insert(Statement::Insert(ins)) => {
            SetExpr::Insert(Statement::Insert(D::translate_insert(ins, schema, options, emit)?))
        }
        SetExpr::Update(Statement::Update(upd)) => {
            SetExpr::Update(Statement::Update(D::translate_update(upd, schema, options, emit)?))
        }
        SetExpr::Delete(Statement::Delete(del)) => {
            SetExpr::Delete(Statement::Delete(D::translate_delete(del, schema, options, emit)?))
        }
        SetExpr::Table(_) | SetExpr::Merge(_) => {
            if D::IS_FORWARD {
                return Err(Error::forward_refusal(
                    "TABLE and MERGE expressions are not supported in SQLite".to_string(),
                ));
            }
            set_expr.clone()
        }
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) => set_expr.clone(),
    })
}

/// The refusal a deduplicating set operation over an interval column
/// answers: the deduplication would run on the stored text, where equivalent
/// spellings of one interval are not one row.
///
/// # Errors
///
/// Propagates the refusal a scope that cannot be built answers.
fn refuse_set_operation_over_interval<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    op: SetOperator,
    left: &SetExpr,
    right: &SetExpr,
    schema: &DB,
    options: &D::Options<'_>,
) -> Result<(), Error> {
    let options = required_forward_context::<D, DB>(options);
    for branch in [left, right] {
        if set_branch_output_carries_interval(branch, schema, options)? {
            return Err(Error::forward_refusal(format!(
                "{op} over an interval column cannot be translated: the deduplication would run \
                 on the stored text, where equivalent spellings of one interval are not one row, \
                 and the key that settles interval equality is a scalar subquery SQLite does not \
                 allow in a set operation. Run the set operation in the application."
            )));
        }
    }
    Ok(())
}

/// Whether a select projects a column of its single `VALUES` relation that
/// any row settles to the `interval` type. PostgreSQL settles the column on
/// the type of any row, and the scope leaves a `VALUES` column opaque, so
/// `query_output_carries` cannot read the type off the relation.
fn values_relation_carries_interval<DB: sql_traits::traits::DatabaseLike>(
    select: &Select,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    let [TableWithJoins { relation, joins }] = select.from.as_slice() else {
        return false;
    };
    if !joins.is_empty() {
        return false;
    }
    let TableFactor::Derived { subquery, alias, .. } = relation else {
        return false;
    };
    let Some((values, first)) = (match subquery.body.as_ref() {
        SetExpr::Values(values) => values.rows.first().map(|first| (values, first)),
        _ => None,
    }) else {
        return false;
    };
    let names: Vec<String> = (0..first.len())
        .map(|position| {
            alias
                .as_ref()
                .and_then(|alias| alias.columns.get(position))
                .map_or_else(|| format!("column{}", position + 1), |name| name.name.value.clone())
        })
        .collect();
    let settled: Vec<bool> = names
        .iter()
        .enumerate()
        .map(|(position, _)| {
            values.rows.iter().any(|row| {
                row.content.get(position).is_some_and(|expr| {
                    crate::impls::expression_type::is_interval_typed(expr, schema, options)
                })
            })
        })
        .collect();
    let relation_name = alias.as_ref().map(|alias| &alias.name.value);
    let matches = |written: &Ident, stored: &str| {
        if written.quote_style.is_none() {
            stored.eq_ignore_ascii_case(&written.value)
        } else {
            stored == written.value
        }
    };
    select.projection.iter().any(|item| {
        let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item else {
            return false;
        };
        let position = match unnest(expr) {
            Expr::Identifier(ident) => {
                if options.is_variable(&ident.value) {
                    return false;
                }
                names.iter().position(|name| matches(ident, name))
            }
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                let Some(relation_name) = relation_name else {
                    return false;
                };
                if !matches(&parts[0], relation_name) {
                    return false;
                }
                names.iter().position(|name| matches(&parts[1], name))
            }
            _ => None,
        };
        position.is_some_and(|position| settled[position])
    })
}

/// Whether a set-operation branch's output carries an interval column,
/// following a parenthesized query or a nested set operation down to the
/// branch that names its outputs.
///
/// # Errors
///
/// Propagates the refusal a scope that cannot be built answers.
pub(crate) fn set_branch_output_carries_interval<DB: sql_traits::traits::DatabaseLike>(
    branch: &SetExpr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    match branch {
        SetExpr::SetOperation { left, right, .. } => {
            Ok(set_branch_output_carries_interval(left, schema, options)?
                || set_branch_output_carries_interval(right, schema, options)?)
        }
        SetExpr::Query(query) => {
            set_branch_output_carries_interval(query.body.as_ref(), schema, options)
        }
        SetExpr::Select(select) => {
            // The outputs read only the projection and the relations, so the
            // conditions, which may hold whole helper sets, stay uncopied.
            let mut outputs = crate::impls::query_builder::make_simple_select(
                select.projection.clone(),
                select.from.clone(),
                None,
            );
            outputs.named_window.clone_from(&select.named_window);
            let query =
                crate::impls::query_builder::make_query(None, SetExpr::Select(Box::new(outputs)));
            Ok(query_output_carries(
                &query,
                schema,
                options,
                |column| {
                    crate::impls::interval::is_interval_data_type(column.data_type(), schema)
                        .then_some(())
                },
                |expr, schema, options| {
                    Ok(crate::impls::expression_type::is_interval_typed(expr, schema, options)
                        .then_some(()))
                },
            )? || values_relation_carries_interval(select.as_ref(), schema, options))
        }
        SetExpr::Values(values) => {
            Ok(values.rows.iter().any(|row| {
                row.content.iter().any(|expr| {
                    crate::impls::expression_type::is_interval_typed(expr, schema, options)
                })
            }))
        }
        _ => Ok(false),
    }
}

/// Shared `Query` translation. Forward strips row locks and `for_clause`.
/// Callers may apply DISTINCT ON and GROUPING SETS rewrites first.
pub(crate) fn translate_query_shared<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    query: &Query,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Query, Error> {
    let projection = match query.body.as_ref() {
        sqlparser::ast::SetExpr::Select(select) => Some(select.projection.as_slice()),
        _ => None,
    };
    let order_by = translate_order_by_clause::<D, DB>(
        query.order_by.as_ref(),
        projection,
        schema,
        options,
        emit,
    )?;
    let settings =
        translate_query_settings::<D, DB>(query.settings.as_ref(), schema, options, emit)?;
    let pipe_operators =
        translate_pipe_operators::<D, DB>(&query.pipe_operators, schema, options, emit)?;
    let with = translate_with_clause::<D, DB>(query.with.as_ref(), schema, options, emit)?;
    let limit_clause =
        translate_limit_clause::<D, DB>(query.limit_clause.as_ref(), schema, options, emit)?;
    let fetch = translate_fetch_clause::<D, DB>(query.fetch.as_ref(), schema, options, emit)?;

    Ok(Query {
        with,
        body: Box::new(translate_set_expr_shared::<D, DB>(&query.body, schema, options, emit)?),
        order_by,
        limit_clause,
        fetch,
        // Forward: strip row-level locks (SQLite has no FOR UPDATE/SHARE).
        // Reverse: preserve as-is.
        locks: if D::IS_FORWARD { vec![] } else { query.locks.clone() },
        for_clause: if D::IS_FORWARD { None } else { query.for_clause.clone() },
        settings,
        format_clause: query.format_clause.clone(),
        pipe_operators,
    })
}

pub(crate) fn translate_pipe_operators<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    pipe_operators: &[PipeOperator],
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<PipeOperator>, Error> {
    pipe_operators
        .iter()
        .map(|pipe_operator| translate_pipe_operator::<D, DB>(pipe_operator, schema, options, emit))
        .collect::<Result<Vec<_>, _>>()
}

fn translate_measure<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    measure: &Measure,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Measure, Error> {
    Ok(Measure {
        expr: D::translate_expr(&measure.expr, schema, options, emit)?,
        alias: measure.alias.clone(),
    })
}

fn translate_symbol_definition<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    symbol: &SymbolDefinition,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<SymbolDefinition, Error> {
    Ok(SymbolDefinition {
        symbol: symbol.symbol.clone(),
        definition: D::translate_expr(&symbol.definition, schema, options, emit)?,
    })
}

#[allow(clippy::only_used_in_recursion)]
fn translate_json_table_column<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    column: &sqlparser::ast::JsonTableColumn,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::JsonTableColumn, Error> {
    Ok(match column {
        sqlparser::ast::JsonTableColumn::Named(named) => {
            sqlparser::ast::JsonTableColumn::Named(named.clone())
        }
        sqlparser::ast::JsonTableColumn::ForOrdinality(ident) => {
            sqlparser::ast::JsonTableColumn::ForOrdinality(ident.clone())
        }
        sqlparser::ast::JsonTableColumn::Nested(nested) => {
            sqlparser::ast::JsonTableColumn::Nested(sqlparser::ast::JsonTableNestedColumn {
                path: nested.path.clone(),
                columns: nested
                    .columns
                    .iter()
                    .map(|column| {
                        translate_json_table_column::<D, DB>(column, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            })
        }
    })
}

fn translate_xml_passing_argument<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    argument: &XmlPassingArgument,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<XmlPassingArgument, Error> {
    Ok(XmlPassingArgument {
        expr: D::translate_expr(&argument.expr, schema, options, emit)?,
        alias: argument.alias.clone(),
        by_value: argument.by_value,
    })
}

fn translate_xml_passing_clause<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    passing: &XmlPassingClause,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<XmlPassingClause, Error> {
    Ok(XmlPassingClause {
        arguments: passing
            .arguments
            .iter()
            .map(|argument| {
                translate_xml_passing_argument::<D, DB>(argument, schema, options, emit)
            })
            .collect::<Result<Vec<_>, _>>()?,
    })
}

fn translate_xml_table_column_option<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    option: &XmlTableColumnOption,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<XmlTableColumnOption, Error> {
    Ok(match option {
        XmlTableColumnOption::NamedInfo { r#type, path, default, nullable } => {
            XmlTableColumnOption::NamedInfo {
                r#type: r#type.clone(),
                path: path
                    .as_ref()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .transpose()?,
                default: default
                    .as_ref()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .transpose()?,
                nullable: *nullable,
            }
        }
        XmlTableColumnOption::ForOrdinality => XmlTableColumnOption::ForOrdinality,
    })
}

fn translate_xml_table_column<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    column: &XmlTableColumn,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<XmlTableColumn, Error> {
    Ok(XmlTableColumn {
        name: column.name.clone(),
        option: translate_xml_table_column_option::<D, DB>(&column.option, schema, options, emit)?,
    })
}

fn translate_xml_namespace_definition<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    namespace: &XmlNamespaceDefinition,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<XmlNamespaceDefinition, Error> {
    Ok(XmlNamespaceDefinition {
        uri: D::translate_expr(&namespace.uri, schema, options, emit)?,
        name: namespace.name.clone(),
    })
}

pub(crate) fn translate_table_with_joins<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    table_with_joins: &TableWithJoins,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableWithJoins, Error> {
    let mut translated_joins = Vec::with_capacity(table_with_joins.joins.len());
    for join in &table_with_joins.joins {
        translated_joins.push(translate_join::<D, DB>(join, schema, options, emit)?);
    }

    Ok(TableWithJoins {
        relation: translate_table_factor::<D, DB>(
            &table_with_joins.relation,
            schema,
            options,
            emit,
        )?,
        joins: translated_joins,
    })
}

pub(crate) fn translate_join<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    join: &Join,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Join, Error> {
    Ok(Join {
        relation: translate_table_factor::<D, DB>(&join.relation, schema, options, emit)?,
        global: join.global,
        join_operator: translate_join_operator::<D, DB>(
            &join.join_operator,
            schema,
            options,
            emit,
        )?,
    })
}

/// Map a [`JoinOperator`] by applying `f_constraint` to each constraint and
/// `f_expr` to the `AsOf::match_condition`.  Replaces 16+-arm match blocks
/// in `rls.rs`, `plpgsql/translator.rs`, and this module.
pub(crate) fn map_join_operator<E>(
    op: &JoinOperator,
    f_constraint: &impl Fn(&JoinConstraint) -> Result<JoinConstraint, E>,
    f_expr: &impl Fn(&Expr) -> Result<Expr, E>,
) -> Result<JoinOperator, E> {
    Ok(match op {
        JoinOperator::Join(c) => JoinOperator::Join(f_constraint(c)?),
        JoinOperator::Inner(c) => JoinOperator::Inner(f_constraint(c)?),
        JoinOperator::Left(c) => JoinOperator::Left(f_constraint(c)?),
        JoinOperator::LeftOuter(c) => JoinOperator::LeftOuter(f_constraint(c)?),
        JoinOperator::Right(c) => JoinOperator::Right(f_constraint(c)?),
        JoinOperator::RightOuter(c) => JoinOperator::RightOuter(f_constraint(c)?),
        JoinOperator::FullOuter(c) => JoinOperator::FullOuter(f_constraint(c)?),
        JoinOperator::CrossJoin(c) => JoinOperator::CrossJoin(f_constraint(c)?),
        JoinOperator::Semi(c) => JoinOperator::Semi(f_constraint(c)?),
        JoinOperator::LeftSemi(c) => JoinOperator::LeftSemi(f_constraint(c)?),
        JoinOperator::RightSemi(c) => JoinOperator::RightSemi(f_constraint(c)?),
        JoinOperator::Anti(c) => JoinOperator::Anti(f_constraint(c)?),
        JoinOperator::LeftAnti(c) => JoinOperator::LeftAnti(f_constraint(c)?),
        JoinOperator::RightAnti(c) => JoinOperator::RightAnti(f_constraint(c)?),
        JoinOperator::StraightJoin(c) => JoinOperator::StraightJoin(f_constraint(c)?),
        JoinOperator::AsOf { constraint, match_condition } => {
            JoinOperator::AsOf {
                constraint: f_constraint(constraint)?,
                match_condition: f_expr(match_condition)?,
            }
        }
        JoinOperator::CrossApply
        | JoinOperator::OuterApply
        | JoinOperator::ArrayJoin
        | JoinOperator::LeftArrayJoin
        | JoinOperator::InnerArrayJoin => op.clone(),
    })
}

/// The [`JoinConstraint`] arms, written once for both borrow kinds.
///
/// A macro because stable Rust cannot abstract over the mutability of a
/// reference, and there are 21 variants to classify: match ergonomics carry
/// the borrow kind through the shared patterns, so a variant added upstream
/// has to be placed here exactly once instead of in two lists that can
/// disagree without a compile error.
macro_rules! join_constraint_arms {
    ($op:expr) => {
        match $op {
            JoinOperator::Join(c)
            | JoinOperator::Inner(c)
            | JoinOperator::Left(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::Right(c)
            | JoinOperator::RightOuter(c)
            | JoinOperator::FullOuter(c)
            | JoinOperator::CrossJoin(c)
            | JoinOperator::Semi(c)
            | JoinOperator::LeftSemi(c)
            | JoinOperator::RightSemi(c)
            | JoinOperator::Anti(c)
            | JoinOperator::LeftAnti(c)
            | JoinOperator::RightAnti(c)
            | JoinOperator::StraightJoin(c)
            | JoinOperator::AsOf { constraint: c, .. } => Some(c),
            JoinOperator::CrossApply
            | JoinOperator::OuterApply
            | JoinOperator::ArrayJoin
            | JoinOperator::LeftArrayJoin
            | JoinOperator::InnerArrayJoin => None,
        }
    };
}

/// Immutable reference to the [`JoinConstraint`] inside any variant that
/// carries one. Returns `None` for `CrossApply` / `OuterApply`.
#[must_use]
pub(crate) fn join_constraint_ref(op: &JoinOperator) -> Option<&JoinConstraint> {
    join_constraint_arms!(op)
}

/// Mutable reference to the [`JoinConstraint`] inside any variant that
/// carries one. Returns `None` for `CrossApply` / `OuterApply`.
pub(crate) fn join_constraint_mut(op: &mut JoinOperator) -> Option<&mut JoinConstraint> {
    join_constraint_arms!(op)
}

pub(crate) fn translate_join_operator<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    join_operator: &JoinOperator,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<JoinOperator, Error> {
    let emit = core::cell::RefCell::new(emit);
    map_join_operator(
        join_operator,
        &|c| translate_join_constraint::<D, DB>(c, schema, options, &mut **emit.borrow_mut()),
        &|e| D::translate_expr(e, schema, options, &mut **emit.borrow_mut()),
    )
}

pub(crate) fn translate_join_constraint<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    constraint: &JoinConstraint,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<JoinConstraint, Error> {
    Ok(match constraint {
        JoinConstraint::On(expr) => {
            JoinConstraint::On(D::translate_expr(expr, schema, options, emit)?)
        }
        JoinConstraint::Using(idents) => JoinConstraint::Using(idents.clone()),
        JoinConstraint::Natural => JoinConstraint::Natural,
        JoinConstraint::None => JoinConstraint::None,
        JoinConstraint::UsingAlias(columns, alias) => {
            let clause = format!(
                "USING ({}) AS {alias}",
                columns.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
            );
            return Err(if D::IS_FORWARD {
                Error::forward_refusal(format!(
                    "the join alias in {clause} names the merged join columns, and SQLite's \
                     USING takes no alias. Drop AS {alias} and write a merged column by its bare \
                     name, or as coalesce over both joined tables' columns where the bare name is \
                     ambiguous. Either table's column alone reads NULL on an outer join's \
                     unmatched rows."
                ))
            } else {
                Error::reverse_unsupported_source_syntax(format!(
                    "{clause} is PostgreSQL grammar that SQLite rejects, so the input is not \
                     SQLite. Drop AS {alias}."
                ))
            });
        }
    })
}

/// Returns `true` when a derived subquery contains no FROM clause and no
/// column references, making it safe to drop a LATERAL keyword.
///
/// SQLite has no LATERAL join. A correlated lateral cannot be expressed and
/// a derived table referencing an outer column would fail at runtime with
/// "no such column". We only drop LATERAL when the subquery is trivially
/// self-contained: its body is a plain SELECT with an empty FROM list and
/// there are no Identifier or CompoundIdentifier nodes anywhere inside it.
///
/// The pattern follows `array.rs::references_a_column`, which uses the same
/// `visit_expressions` walk to detect column references in UNNEST operands.
fn subquery_is_trivially_uncorrelated(query: &Query) -> bool {
    let from_is_empty = match query.body.as_ref() {
        SetExpr::Select(sel) => sel.from.is_empty(),
        _ => false,
    };
    if !from_is_empty {
        return false;
    }
    !walk_expressions(query, |expr| {
        if matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

#[allow(clippy::too_many_lines)]
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn translate_table_factor<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    table_factor: &TableFactor,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableFactor, Error> {
    Ok(match table_factor {
        TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_directives,
            // No descendant exists, since INHERITS and PARTITION OF are
            // refused, so ONLY and `*` both name just this table.
            inheritance: _,
        } => {
            // generate_series with args parses as TableFactor::Table (not
            // Function).
            if D::IS_FORWARD && args.is_some() && is_generate_series_object_name(name) {
                return Err(generate_series_not_supported_error());
            }
            if D::IS_FORWARD && sample.is_some() {
                return Err(Error::forward_refusal(
                    "TABLESAMPLE is not supported in SQLite. \
                             Use ORDER BY random() LIMIT n as an approximation."
                        .to_string(),
                ));
            }
            if D::IS_FORWARD && *with_ordinality {
                return Err(with_ordinality_not_supported_error());
            }
            // A function used where a table goes parses as `Table` carrying
            // args, not as `Function`, which is why the generate_series guard
            // above is duplicated in both arms. Anything with arguments here is
            // therefore a set-returning function rather than a relation.
            if D::IS_FORWARD
                && let Some(args) = args.as_ref()
            {
                return crate::impls::translator_impls::array::translate_set_returning_factor(
                    name,
                    &args.args,
                    alias.as_ref(),
                    schema,
                    required_forward_context::<D, DB>(options),
                    emit,
                );
            }

            // Coming back, a call in the row-source position is a set-returning
            // function, and the ones SQLite alone has answer rows PostgreSQL
            // cannot: `json_each` differs in both its columns and what it
            // accepts, and `json_tree` does not exist there. The expression
            // classifier never sees this position, so the reason it carries is
            // read here.
            if !D::IS_FORWARD
                && args.is_some()
                && let Some(reason) =
                    crate::impls::reverse_translator_impls::function::sqlite_only_reason(
                        &crate::impls::session_variable::function_name_lower(name),
                    )
            {
                return Err(Error::reverse_refusal(reason));
            }

            if let Some(context) = D::forward_context(options)
                && context.locks(table_factor)
                && let Some(locked) = crate::impls::translator_impls::locking::locked_factor(
                    table_factor,
                    schema,
                    context,
                    emit,
                )?
            {
                return Ok(locked);
            }
            // SQLite accepts no column list on a table alias, the same
            // limitation that forces the derived shape in
            // translate_unnest_factor, so the rename happens in a projection
            // over the relation (R105).
            if D::IS_FORWARD
                && let Some(alias) = alias.as_ref().filter(|alias| !alias.columns.is_empty())
            {
                let relation = plain_table_factor(D::translate_object_name(name, schema, options)?);
                let written = D::forward_context(options)
                    .and_then(crate::options::TranslationContext::written_schema)
                    .unwrap_or(schema);
                return renamed_relation_factor(name, alias, relation, written);
            }
            TableFactor::Table {
                name: D::translate_object_name(name, schema, options)?,
                alias: alias.clone(),
                args: args
                    .as_ref()
                    .map(|args| translate_table_function_args::<D, DB>(args, schema, options, emit))
                    .transpose()?,
                with_hints: with_hints
                    .iter()
                    .map(|hint| D::translate_expr(hint, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                version: version
                    .as_ref()
                    .map(|version| translate_table_version::<D, DB>(version, schema, options, emit))
                    .transpose()?,
                with_ordinality: *with_ordinality,
                partitions: partitions.clone(),
                json_path: json_path.clone(),
                sample: sample
                    .as_ref()
                    .map(|sample| {
                        translate_table_sample_kind::<D, DB>(sample, schema, options, emit)
                    })
                    .transpose()?,
                index_directives: index_directives.clone(),
                inheritance: None,
            }
        }
        TableFactor::Derived { subquery, lateral, alias, sample } => {
            if D::IS_FORWARD {
                // SQLite has no LATERAL join. Drop the keyword only when the
                // subquery is trivially uncorrelated (no FROM clause, no column
                // references). Any other case would fail at runtime with
                // "no such column" because the outer scope is invisible.
                if *lateral && !subquery_is_trivially_uncorrelated(subquery) {
                    return Err(Error::forward_refusal("LATERAL on a correlated subquery is not supported in SQLite. SQLite \
                                     has no LATERAL join. A correlated lateral cannot be expressed and a \
                                     derived table would fail at runtime with no such column."
                        .to_string()));
                }
                if sample.is_some() {
                    return Err(Error::forward_refusal(
                        "TABLESAMPLE is not supported in SQLite. \
                                     Use ORDER BY random() LIMIT n as an approximation."
                            .to_string(),
                    ));
                }
            }
            // Forward translation refuses a LATERAL body that reads a column
            // and SQLite has no LATERAL, so every body here takes the scope of
            // a non-LATERAL one.
            let body_options = D::derived_table_body(options, table_factor);
            let body_options = &body_options;
            if D::IS_FORWARD
                && let Some(alias) = alias.as_ref().filter(|alias| !alias.columns.is_empty())
            {
                return renamed_derived_factor::<D, DB>(
                    subquery,
                    alias,
                    None,
                    schema,
                    body_options,
                    emit,
                );
            }
            TableFactor::Derived {
                subquery: Box::new(D::translate_query(subquery, schema, body_options, emit)?),
                // Drop LATERAL; uncorrelated subqueries are safe without it and
                // correlated ones are rejected above.
                lateral: false,
                alias: alias.clone(),
                sample: sample
                    .as_ref()
                    .map(|sample| {
                        translate_table_sample_kind::<D, DB>(sample, schema, options, emit)
                    })
                    .transpose()?,
            }
        }
        TableFactor::TableFunction { expr, alias } => {
            TableFactor::TableFunction {
                expr: D::translate_expr(expr, schema, options, emit)?,
                alias: alias.clone(),
            }
        }
        TableFactor::Function { lateral, name, args, with_ordinality, alias } => {
            if D::IS_FORWARD && is_generate_series_object_name(name) {
                return Err(generate_series_not_supported_error());
            }
            if D::IS_FORWARD && *with_ordinality {
                return Err(with_ordinality_not_supported_error());
            }
            if D::IS_FORWARD {
                return crate::impls::translator_impls::array::translate_set_returning_factor(
                    name,
                    args,
                    alias.as_ref(),
                    schema,
                    required_forward_context::<D, DB>(options),
                    emit,
                );
            }
            TableFactor::Function {
                lateral: *lateral,
                name: name.clone(),
                args: args
                    .iter()
                    .map(|arg| translate_function_arg::<D, DB>(arg, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                with_ordinality: *with_ordinality,
                alias: alias.clone(),
            }
        }
        TableFactor::UNNEST {
            alias,
            array_exprs,
            with_offset,
            with_offset_alias,
            with_ordinality,
        } => {
            // SQLite has no UNNEST; forward translation lowers it onto
            // `json_each`. Reverse translation leaves it alone.
            if D::IS_FORWARD {
                return crate::impls::translator_impls::array::translate_unnest_factor(
                    array_exprs,
                    alias.as_ref(),
                    *with_offset,
                    *with_ordinality,
                    schema,
                    required_forward_context::<D, DB>(options),
                    emit,
                );
            }
            TableFactor::UNNEST {
                alias: alias.clone(),
                array_exprs: array_exprs
                    .iter()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                with_offset: *with_offset,
                with_offset_alias: with_offset_alias.clone(),
                with_ordinality: *with_ordinality,
            }
        }
        TableFactor::JsonTable { json_expr, json_path, columns, alias } => {
            TableFactor::JsonTable {
                json_expr: D::translate_expr(json_expr, schema, options, emit)?,
                json_path: json_path.clone(),
                columns: columns
                    .iter()
                    .map(|column| {
                        translate_json_table_column::<D, DB>(column, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                alias: alias.clone(),
            }
        }
        TableFactor::OpenJsonTable { json_expr, json_path, columns, alias } => {
            TableFactor::OpenJsonTable {
                json_expr: D::translate_expr(json_expr, schema, options, emit)?,
                json_path: json_path.clone(),
                columns: columns.clone(),
                alias: alias.clone(),
            }
        }
        TableFactor::NestedJoin { table_with_joins, alias } => {
            TableFactor::NestedJoin {
                table_with_joins: Box::new(translate_table_with_joins::<D, DB>(
                    table_with_joins,
                    schema,
                    options,
                    emit,
                )?),
                alias: alias.clone(),
            }
        }
        TableFactor::Pivot {
            table,
            aggregate_functions,
            value_column,
            value_source,
            default_on_null,
            alias,
        } => {
            TableFactor::Pivot {
                table: Box::new(translate_table_factor::<D, DB>(table, schema, options, emit)?),
                aggregate_functions: aggregate_functions
                    .iter()
                    .map(|expr_with_alias| {
                        translate_expr_with_alias::<D, DB>(expr_with_alias, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                value_column: value_column
                    .iter()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                value_source: translate_pivot_value_source::<D, DB>(
                    value_source,
                    schema,
                    options,
                    emit,
                )?,
                default_on_null: default_on_null
                    .as_ref()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .transpose()?,
                alias: alias.clone(),
            }
        }
        TableFactor::Unpivot { table, value, name, columns, null_inclusion, alias } => {
            TableFactor::Unpivot {
                table: Box::new(translate_table_factor::<D, DB>(table, schema, options, emit)?),
                value: D::translate_expr(value, schema, options, emit)?,
                name: name.clone(),
                columns: columns
                    .iter()
                    .map(|expr_with_alias| {
                        translate_expr_with_alias::<D, DB>(expr_with_alias, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                null_inclusion: null_inclusion.clone(),
                alias: alias.clone(),
            }
        }
        TableFactor::UnpivotExpr { .. } => {
            return Err(unsupported_source_syntax_for::<D, DB>(
                "UNPIVOT over an expression (Redshift object unpivoting) is not supported. \
                     Neither PostgreSQL nor SQLite has this construct. Unpivot a JSON document \
                     with json_each instead."
                    .to_string(),
            ));
        }
        TableFactor::MatchRecognize {
            table,
            partition_by,
            order_by,
            measures,
            rows_per_match,
            after_match_skip,
            pattern,
            symbols,
            alias,
        } => {
            TableFactor::MatchRecognize {
                table: Box::new(translate_table_factor::<D, DB>(table, schema, options, emit)?),
                partition_by: partition_by
                    .iter()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                order_by: order_by
                    .iter()
                    .map(|order_by_expr| {
                        translate_order_by_expr::<D, DB>(order_by_expr, None, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                measures: measures
                    .iter()
                    .map(|measure| translate_measure::<D, DB>(measure, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                rows_per_match: rows_per_match.clone(),
                after_match_skip: after_match_skip.clone(),
                pattern: pattern.clone(),
                symbols: symbols
                    .iter()
                    .map(|symbol| {
                        translate_symbol_definition::<D, DB>(symbol, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                alias: alias.clone(),
            }
        }
        TableFactor::XmlTable { namespaces, row_expression, passing, columns, alias } => {
            TableFactor::XmlTable {
                namespaces: namespaces
                    .iter()
                    .map(|namespace| {
                        translate_xml_namespace_definition::<D, DB>(
                            namespace, schema, options, emit,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                row_expression: D::translate_expr(row_expression, schema, options, emit)?,
                passing: translate_xml_passing_clause::<D, DB>(passing, schema, options, emit)?,
                columns: columns
                    .iter()
                    .map(|column| {
                        translate_xml_table_column::<D, DB>(column, schema, options, emit)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                alias: alias.clone(),
            }
        }
        TableFactor::SemanticView { name, dimensions, metrics, facts, where_clause, alias } => {
            TableFactor::SemanticView {
                name: name.clone(),
                dimensions: dimensions
                    .iter()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                metrics: metrics
                    .iter()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                facts: facts
                    .iter()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
                where_clause: where_clause
                    .as_ref()
                    .map(|expr| D::translate_expr(expr, schema, options, emit))
                    .transpose()?,
                alias: alias.clone(),
            }
        }
    })
}

/// Refuses a data type in `alias`'s column list, which PostgreSQL accepts
/// only on a function returning `record`.
fn refuse_typed_alias_columns(
    relation: impl core::fmt::Display,
    alias: &TableAlias,
) -> Result<(), Error> {
    match alias.columns.iter().find(|column| column.data_type.is_some()) {
        Some(typed) => {
            Err(Error::forward_refusal(format!(
                "FROM {relation} AS {} ({} ...) carries a data type in the column alias list. \
                 PostgreSQL only accepts one on a function returning record, so a file carrying \
                 it on a table or a subquery is not the input this crate translates. Name the \
                 columns alone.",
                alias.name, typed.name
            )))
        }
        None => Ok(()),
    }
}

/// Rewrites `(subquery) AS x (a, b)` into
/// `(WITH c (a, b) AS (subquery) SELECT * FROM c) AS x`, with `c` carrying
/// `materialized`.
///
/// A CTE column list renames by position, since SQLite names translated
/// outputs differently from PostgreSQL (`count(*)` against `count`). Outputs
/// past the list keep PostgreSQL's names, and `c` is a name the subquery does
/// not read, which SQLite would take as a reference to the CTE itself.
pub(crate) fn renamed_derived_factor<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    subquery: &Query,
    alias: &TableAlias,
    materialized: Option<CteAsMaterialized>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableFactor, Error> {
    refuse_typed_alias_columns("(...)", alias)?;

    let outputs =
        with_output_scope(subquery, schema, required_forward_context::<D, DB>(options), |scope| {
            Ok(scope.and_then(|scope| {
                scope
                    .outputs()
                    .map(|output| {
                        match output {
                            QueryOutput::Column { name, .. } => {
                                Some(name.map(|(name, quoted)| {
                                    crate::impls::object_name::written_ident(name, quoted)
                                }))
                            }
                            QueryOutput::Unexpanded { .. } => None,
                        }
                    })
                    .collect::<Option<Vec<_>>>()
            }))
        })?;
    let Some(outputs) = outputs else {
        return Err(Error::forward_refusal(format!(
            "FROM (...) AS {} (...) renames the outputs of a subquery whose columns the \
             translation cannot enumerate, such as a wildcard over a relation the translation \
             schema does not declare, so which outputs the list renames is unknown. Name the \
             subquery's columns in its own select list.",
            alias.name
        )));
    };

    if alias.columns.len() > outputs.len() {
        return Err(Error::forward_refusal(format!(
            "FROM (...) AS {} (...) names {} columns for a subquery that answers only {}. \
             PostgreSQL refuses the longer list too. Name at most the subquery's column count.",
            alias.name,
            alias.columns.len(),
            outputs.len()
        )));
    }

    let mut columns = alias.columns.clone();
    for (position, output) in outputs.into_iter().enumerate().skip(columns.len()) {
        let Some(name) = output else {
            return Err(Error::forward_refusal(format!(
                "FROM (...) AS {} (...) keeps output {} of the subquery under the name PostgreSQL \
                 gives it, which the translation does not model. Extend the alias list to name \
                 every output, or alias that output in the subquery.",
                alias.name,
                position + 1
            )));
        };
        columns.push(TableAliasColumnDef { name, data_type: None });
    }

    let translated = D::translate_query(subquery, schema, options, emit)?;
    let name = Ident::new(unused_cte_name(&translated));
    let body = make_simple_select(
        vec![SelectItem::Wildcard(WildcardAdditionalOptions::default())],
        vec![plain_table_with_joins(ObjectName::from(vec![name.clone()]))],
        None,
    );
    let with = With {
        with_token: AttachedToken::empty(),
        recursive: false,
        cte_tables: vec![Cte {
            alias: TableAlias { explicit: false, name, columns, at: None },
            query: Box::new(translated),
            from: None,
            materialized,
            closing_paren_token: AttachedToken::empty(),
        }],
    };

    Ok(TableFactor::Derived {
        lateral: false,
        subquery: Box::new(make_query(Some(with), SetExpr::Select(Box::new(body)))),
        alias: Some(TableAlias {
            explicit: true,
            name: alias.name.clone(),
            columns: Vec::new(),
            at: None,
        }),
        sample: None,
    })
}

/// Rewrites `FROM t AS x (a, b)` into
/// `(SELECT id AS a, s AS b, rest AS rest FROM t) AS x`, reading `relation`
/// in place of `t` and listing the columns of `t` in `written`, the schema
/// the statement was written against.
///
/// PostgreSQL renames the table's leading columns positionally and keeps the
/// rest under their declared names, and it refuses a list longer than the
/// table or one carrying data types, which belong to a function returning
/// `record`. SQLite accepts no column list on a table alias, so the rename
/// happens in a projection, the shape `translate_unnest_factor` already uses
/// for the same reason. Every column carries its alias, so a view keeps its
/// names when SQLite rewrites a renamed column inside it. The declared idents
/// are rebuilt with their quoting so a quoted column name stays quoted in the
/// projection.
pub(crate) fn renamed_relation_factor<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    alias: &TableAlias,
    relation: TableFactor,
    written: &DB,
) -> Result<TableFactor, Error> {
    refuse_typed_alias_columns(name, alias)?;

    let Some(table) = resolve_translation_table(written, name)? else {
        return Err(Error::forward_refusal(format!(
            "FROM {name} AS {} (...) renames the columns of a relation the translation schema \
             does not declare, so the declared column list the rewrite needs is unknown. \
             Include the relation's definition in the same translation batch.",
            alias.name
        )));
    };

    let declared: Vec<Ident> = table
        .columns(written)?
        .map(|column| crate::impls::object_name::declared_column_ident(&column))
        .collect();

    if alias.columns.len() > declared.len() {
        return Err(Error::forward_refusal(format!(
            "FROM {name} AS {} (...) names {} columns for a table that declares only {}. \
             PostgreSQL refuses the longer list too. Name at most the table's column count.",
            alias.name,
            alias.columns.len(),
            declared.len()
        )));
    }

    let projection = declared
        .into_iter()
        .enumerate()
        .map(|(position, column)| {
            let alias = alias
                .columns
                .get(position)
                .map_or_else(|| column.clone(), |renamed| renamed.name.clone());
            SelectItem::ExprWithAlias { expr: Expr::Identifier(column), alias }
        })
        .collect();
    Ok(TableFactor::Derived {
        lateral: false,
        subquery: Box::new(make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                projection,
                from_relation(relation),
                None,
            ))),
        )),
        alias: Some(TableAlias {
            explicit: true,
            name: alias.name.clone(),
            columns: Vec::new(),
            at: None,
        }),
        sample: None,
    })
}

pub(crate) fn translate_select_item<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    item: &SelectItem,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<SelectItem, Error> {
    Ok(match item {
        // A whole-row reference becomes a qualified column, which SQLite would
        // name after the column. PostgreSQL names the output after the alias.
        SelectItem::UnnamedExpr(expr @ Expr::Identifier(name))
            if D::forward_context(options)
                .is_some_and(|context| context.whole_row(expr).is_some()) =>
        {
            SelectItem::ExprWithAlias {
                expr: D::translate_expr(expr, schema, options, emit)?,
                alias: name.clone(),
            }
        }
        SelectItem::UnnamedExpr(expr) => {
            SelectItem::UnnamedExpr(D::translate_expr(expr, schema, options, emit)?)
        }
        SelectItem::ExprWithAlias { expr, alias } => {
            SelectItem::ExprWithAlias {
                expr: D::translate_expr(expr, schema, options, emit)?,
                alias: alias.clone(),
            }
        }
        other => other.clone(),
    })
}

pub(crate) fn translate_returning<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    returning: Option<&[SelectItem]>,
    schema: &DB,
    options: &D::Options<'_>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Vec<SelectItem>>, Error> {
    match returning {
        Some(items) => {
            let mut translated = Vec::with_capacity(items.len());
            for item in items {
                translated.push(translate_select_item::<D, DB>(item, schema, options, emit)?);
            }
            Ok(Some(translated))
        }
        None => Ok(None),
    }
}
fn semantic_refusal_for<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
    detail: impl Into<String>,
) -> Error {
    if D::IS_FORWARD { Error::forward_refusal(detail) } else { Error::reverse_refusal(detail) }
}

fn unsupported_source_syntax_for<
    D: TranslationDirection<DB>,
    DB: sql_traits::traits::DatabaseLike,
>(
    detail: impl Into<String>,
) -> Error {
    if D::IS_FORWARD {
        Error::unsupported_source_syntax(detail)
    } else {
        Error::reverse_unsupported_source_syntax(detail)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{
        ast::{
            Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgOperator,
            FunctionArgumentList, FunctionArguments, Ident, JoinConstraint, JoinOperator,
            ObjectName, ObjectNamePart, PivotValueSource, Query, SelectItem, SetExpr, TableFactor,
            ValueWithSpan,
        },
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    use super::{
        ColumnReferences, TranslationDirection, extract_columns_from_expr,
        extract_columns_from_function, query_output_carries, translate_join,
        translate_join_constraint, translate_join_operator, translate_pipe_operator,
        translate_pivot_value_source, translate_returning, translate_select_item,
        translate_table_factor, translate_table_with_joins, values_relation_carries_interval,
    };
    use crate::{
        errors::Error,
        impls::{
            test_fixtures::{empty_schema, parse_expr, parse_query},
            translator_impls::Forward,
        },
        prelude::Pg2SqliteOptions,
    };

    #[test]
    fn assignment_refuses_empty_column_names() {
        let value = parse_expr("1");
        for target in [
            sqlparser::ast::AssignmentTarget::ColumnName(ObjectName(Vec::new())),
            sqlparser::ast::AssignmentTarget::Tuple(vec![ObjectName(Vec::new())]),
        ] {
            let result = super::AssignmentValue::new(&target, &value);
            assert!(matches!(
                result,
                Err(error) if error.to_string().contains("requires a column name")
            ));
        }
    }

    #[test]
    fn assignment_refuses_mismatched_tuple_values() {
        let target = sqlparser::ast::AssignmentTarget::Tuple(vec![
            ObjectName(vec![ObjectNamePart::Identifier(Ident::new("first"))]),
            ObjectName(vec![ObjectNamePart::Identifier(Ident::new("second"))]),
        ]);
        for value in [parse_expr("1"), Expr::Tuple(vec![parse_expr("1")])] {
            let result = super::AssignmentValue::new(&target, &value);
            assert!(matches!(
                result,
                Err(error) if error.to_string().contains("requires a matching row or a subquery")
            ));
        }
    }

    #[test]
    fn assignment_refuses_changed_translated_row_shape() {
        let target = sqlparser::ast::AssignmentTarget::Tuple(vec![ObjectName(vec![
            ObjectNamePart::Identifier(Ident::new("value")),
        ])]);
        for value in
            [Expr::Tuple(vec![parse_expr("1")]), Expr::Subquery(Box::new(parse_query("SELECT 1")))]
        {
            let result = super::AssignmentValue::new(&target, &value)
                .and_then(|assignment| assignment.translated(parse_expr("1")));
            assert!(matches!(
                result,
                Err(error) if error.to_string().contains("changed the row shape")
            ));
        }
    }

    #[test]
    fn boolean_literals_follow_postgres_blanks() {
        for text in ["\ttrue", "\u{b}true", "\u{c}true"] {
            let expression = parse_expr(&format!("'{text}'"));
            assert_eq!(
                super::boolean_text_literal(&expression).expect("valid boolean"),
                Some(Expr::Value(sqlparser::ast::Value::Boolean(true).with_empty_span()))
            );
        }
        for text in ["\u{a0}true", "true\u{2003}"] {
            let expression = parse_expr(&format!("'{text}'"));
            assert!(super::boolean_text_literal(&expression).is_err(), "{text:?}");
        }
    }

    /// A `TranslationDirection` whose `translate_expr` either clones the
    /// expression or wraps it in `Expr::Nested`, chosen at compile time by
    /// `NESTS`.
    struct TestDirection<const NESTS: bool>;

    impl<const NESTS: bool> TranslationDirection<ParserDB> for TestDirection<NESTS> {
        type Options<'a> = Pg2SqliteOptions;

        fn with_scope<'scope>(
            options: &'scope Self::Options<'_>,
            _scope: &'scope sql_traits::structs::ColumnScope<'scope, 'scope, ParserDB>,
        ) -> Self::Options<'scope> {
            options.clone()
        }

        fn derived_table_body<'options>(
            options: &'options Self::Options<'_>,
            _item: &TableFactor,
        ) -> Self::Options<'options> {
            options.clone()
        }

        fn config<'options>(options: &'options Self::Options<'_>) -> &'options Pg2SqliteOptions {
            options
        }

        fn translate_expr(
            expr: &Expr,
            _schema: &ParserDB,
            _options: &Pg2SqliteOptions,
            _emit: crate::warnings::WarningSink<'_>,
        ) -> Result<Expr, Error> {
            if NESTS { Ok(Expr::Nested(Box::new(expr.clone()))) } else { Ok(expr.clone()) }
        }

        fn translate_query(
            query: &Query,
            _schema: &ParserDB,
            _options: &Pg2SqliteOptions,
            _emit: crate::warnings::WarningSink<'_>,
        ) -> Result<Query, Error> {
            Ok(query.clone())
        }

        fn translate_insert(
            insert: &sqlparser::ast::Insert,
            _schema: &ParserDB,
            _options: &Pg2SqliteOptions,
            _emit: crate::warnings::WarningSink<'_>,
        ) -> Result<sqlparser::ast::Insert, Error> {
            Ok(insert.clone())
        }

        fn translate_update(
            update: &sqlparser::ast::Update,
            _schema: &ParserDB,
            _options: &Pg2SqliteOptions,
            _emit: crate::warnings::WarningSink<'_>,
        ) -> Result<sqlparser::ast::Update, Error> {
            Ok(update.clone())
        }

        fn translate_delete(
            delete: &sqlparser::ast::Delete,
            _schema: &ParserDB,
            _options: &Pg2SqliteOptions,
            _emit: crate::warnings::WarningSink<'_>,
        ) -> Result<sqlparser::ast::Delete, Error> {
            Ok(delete.clone())
        }
    }

    /// The schema every position-key test resolves `iv` against.
    fn interval_schema() -> ParserDB {
        let stmts =
            Parser::parse_sql(&PostgreSqlDialect {}, "CREATE TABLE t (id int, iv interval)")
                .unwrap();
        ParserDB::from_statements(stmts, "test".to_string()).unwrap()
    }

    #[test]
    fn translates_join_structures_and_select_items() {
        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let query = parse_query(
            "SELECT t.a AS a1 FROM t INNER JOIN u ON t.id = u.id LEFT JOIN v ON u.id = v.uid",
        );
        let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else {
            panic!("expected select");
        };

        let translated = translate_table_with_joins::<TestDirection<false>, ParserDB>(
            select.from.first().unwrap(),
            &schema,
            &options,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(translated.joins.len(), 2);

        let unnamed = SelectItem::UnnamedExpr(Expr::Identifier(sqlparser::ast::Ident::new("a")));
        let named = SelectItem::ExprWithAlias {
            expr: Expr::Identifier(sqlparser::ast::Ident::new("b")),
            alias: sqlparser::ast::Ident::new("b1"),
        };
        assert!(matches!(
            translate_select_item::<TestDirection<false>, ParserDB>(
                &unnamed,
                &schema,
                &options,
                &mut |_| {},
            )
            .unwrap(),
            SelectItem::UnnamedExpr(_)
        ));
        assert!(matches!(
            translate_select_item::<TestDirection<false>, ParserDB>(
                &named,
                &schema,
                &options,
                &mut |_| {},
            )
            .unwrap(),
            SelectItem::ExprWithAlias { .. }
        ));
    }

    #[test]
    fn translates_all_join_operator_variants() {
        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let on = JoinConstraint::On(Expr::Value(ValueWithSpan::from(
            sqlparser::ast::Value::Boolean(true),
        )));

        let operators = vec![
            JoinOperator::Join(on.clone()),
            JoinOperator::Inner(on.clone()),
            JoinOperator::Left(on.clone()),
            JoinOperator::LeftOuter(on.clone()),
            JoinOperator::Right(on.clone()),
            JoinOperator::RightOuter(on.clone()),
            JoinOperator::FullOuter(on.clone()),
            JoinOperator::CrossJoin(on.clone()),
            JoinOperator::Semi(on.clone()),
            JoinOperator::LeftSemi(on.clone()),
            JoinOperator::RightSemi(on.clone()),
            JoinOperator::Anti(on.clone()),
            JoinOperator::LeftAnti(on.clone()),
            JoinOperator::RightAnti(on.clone()),
            JoinOperator::AsOf {
                constraint: on.clone(),
                match_condition: Expr::Value(ValueWithSpan::from(sqlparser::ast::Value::Number(
                    "1".to_string(),
                    false,
                ))),
            },
            JoinOperator::StraightJoin(on.clone()),
            JoinOperator::CrossApply,
            JoinOperator::OuterApply,
        ];

        for op in &operators {
            let _ = translate_join_operator::<TestDirection<false>, ParserDB>(
                op,
                &schema,
                &options,
                &mut |_| {},
            )
            .unwrap();
        }

        let _ = translate_join_constraint::<TestDirection<false>, ParserDB>(
            &on,
            &schema,
            &options,
            &mut |_| {},
        )
        .unwrap();
    }

    #[test]
    fn translates_table_factor_and_returning() {
        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let query = parse_query("SELECT * FROM (SELECT 1) AS q");
        let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else {
            panic!("expected select");
        };

        let derived = &select.from[0].relation;
        let _ = translate_table_factor::<TestDirection<false>, ParserDB>(
            derived,
            &schema,
            &options,
            &mut |_| {},
        )
        .unwrap();

        let nested_query = parse_query("SELECT * FROM (t JOIN u ON t.id = u.id) AS z");
        let sqlparser::ast::SetExpr::Select(nested_select) = nested_query.body.as_ref() else {
            panic!("expected select");
        };
        let nested_factor = &nested_select.from[0].relation;
        if let TableFactor::NestedJoin { .. } = nested_factor {
            let _ = translate_table_factor::<TestDirection<false>, ParserDB>(
                nested_factor,
                &schema,
                &options,
                &mut |_| {},
            )
            .unwrap();
        }

        let joined_query = parse_query("SELECT * FROM t INNER JOIN u ON t.id = u.id");
        let SetExpr::Select(joined_select) = joined_query.body.as_ref() else {
            panic!("expected select");
        };
        let manual_nested = TableFactor::NestedJoin {
            table_with_joins: Box::new(joined_select.from[0].clone()),
            alias: None,
        };
        let translated_manual = translate_table_factor::<TestDirection<false>, ParserDB>(
            &manual_nested,
            &schema,
            &options,
            &mut |_| {},
        )
        .unwrap();
        assert!(matches!(translated_manual, TableFactor::NestedJoin { .. }));

        let returning_items = vec![
            SelectItem::UnnamedExpr(Expr::Identifier(sqlparser::ast::Ident::new("id"))),
            SelectItem::ExprWithAlias {
                expr: Expr::Identifier(sqlparser::ast::Ident::new("name")),
                alias: sqlparser::ast::Ident::new("n"),
            },
        ];
        assert_eq!(
            translate_returning::<TestDirection<false>, ParserDB>(
                Some(&returning_items),
                &schema,
                &options,
                &mut |_| {},
            )
            .unwrap()
            .unwrap()
            .len(),
            2
        );
        assert!(
            translate_returning::<TestDirection<false>, ParserDB>(
                None,
                &schema,
                &options,
                &mut |_| {},
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn translate_join_preserves_global_flag() {
        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let query = parse_query("SELECT * FROM t INNER JOIN u ON t.id = u.id");
        let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else {
            panic!("expected select");
        };
        let mut join = select.from[0].joins[0].clone();
        join.global = true;
        let translated =
            translate_join::<TestDirection<false>, ParserDB>(&join, &schema, &options, &mut |_| {})
                .unwrap();
        assert!(translated.global);
    }

    #[test]
    fn asof_and_expr_alias_apply_expr_translation_direction() {
        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let as_of = JoinOperator::AsOf {
            constraint: JoinConstraint::On(parse_expr("t.id = u.id")),
            match_condition: parse_expr("t.id > u.id"),
        };
        let translated_as_of = translate_join_operator::<TestDirection<true>, ParserDB>(
            &as_of,
            &schema,
            &options,
            &mut |_| {},
        )
        .unwrap();
        let JoinOperator::AsOf { match_condition, .. } = translated_as_of else {
            panic!("expected AS OF join");
        };
        assert!(matches!(match_condition, Expr::Nested(_)));

        let alias_item = SelectItem::ExprWithAlias {
            expr: parse_expr("a"),
            alias: sqlparser::ast::Ident::new("a1"),
        };
        let translated_alias = translate_select_item::<TestDirection<true>, ParserDB>(
            &alias_item,
            &schema,
            &options,
            &mut |_| {},
        )
        .unwrap();
        let SelectItem::ExprWithAlias { expr, .. } = translated_alias else {
            panic!("expected alias expression");
        };
        assert!(matches!(expr, Expr::Nested(_)));
    }

    #[test]
    fn extract_helpers_cover_named_and_non_expr_argument_shapes() {
        let named_func = Function {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("f"))]),
            uses_odbc_syntax: false,
            keep: None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![
                    FunctionArg::Named {
                        name: Ident::new("x"),
                        arg: FunctionArgExpr::Expr(parse_expr("tbl.col")),
                        operator: FunctionArgOperator::RightArrow,
                    },
                    FunctionArg::Unnamed(FunctionArgExpr::Wildcard),
                ],
                clauses: vec![],
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: vec![],
            parameters: FunctionArguments::None,
        };
        let cols = extract_columns_from_function(&named_func);
        assert_eq!(cols, ColumnReferences::Complete(vec!["col".to_string()]));

        let none_args_func = Function { args: FunctionArguments::None, ..named_func.clone() };
        assert_eq!(
            extract_columns_from_function(&none_args_func),
            ColumnReferences::Complete(Vec::new())
        );

        assert_eq!(
            extract_columns_from_expr(&Expr::CompoundIdentifier(Vec::new())),
            ColumnReferences::Complete(Vec::new())
        );
        assert_eq!(
            extract_columns_from_expr(&Expr::Nested(Box::new(parse_expr("a + b")))),
            ColumnReferences::Complete(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(
            extract_columns_from_expr(&Expr::Cast {
                expr: Box::new(parse_expr("payload")),
                data_type: sqlparser::ast::DataType::Text,
                format: None,
                kind: sqlparser::ast::CastKind::Cast,
            }),
            ColumnReferences::Complete(vec!["payload".to_string()])
        );
        assert_eq!(
            extract_columns_from_expr(&parse_expr(
                "CASE WHEN enabled THEN -assigned_id ELSE fallback END"
            )),
            ColumnReferences::Complete(vec![
                "enabled".to_string(),
                "assigned_id".to_string(),
                "fallback".to_string()
            ])
        );
        assert_eq!(
            extract_columns_from_expr(&parse_expr("EXISTS (SELECT outer_id FROM nested)")),
            ColumnReferences::Unknown
        );
        assert_eq!(
            extract_columns_from_expr(&Expr::Function(named_func)),
            ColumnReferences::Complete(vec!["col".to_string()])
        );
    }
    /// A UUID column with no representation does not translate, so the
    /// manifest never sees one through `translation_manifest`. The storage
    /// answer is still defined, and this is the only way to ask for it.
    #[test]
    fn a_uuid_column_without_a_representation_has_nothing_to_describe() {
        assert_eq!(
            super::column_storage(
                &sqlparser::ast::DataType::Uuid,
                &empty_schema(),
                &crate::options::Pg2SqliteOptions::default(),
            )
            .expect("no numeric scale to read"),
            crate::manifest::ColumnStorage::Direct
        );
    }

    /// The forward shape an `ORDER BY` over an interval operand settles on:
    /// the position key for the expression and the ASC nulls-last default.
    fn expected_order_by_over_interval(
        order_by_expr: &sqlparser::ast::OrderByExpr,
        schema: &ParserDB,
        options: &crate::options::TranslationContext<'_, ParserDB>,
    ) -> sqlparser::ast::OrderByExpr {
        use crate::impls::interval::keys::position_key;

        let expr = position_key(&order_by_expr.expr, None, false, schema, options, &mut |_| {})
            .expect("the position key settles");
        sqlparser::ast::OrderByExpr {
            expr,
            options: sqlparser::ast::OrderByOptions { sort: None, nulls_first: Some(false) },
            with_fill: None,
        }
    }

    #[test]
    fn a_pipe_order_by_over_an_interval_reads_the_position_key() {
        let schema = interval_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let order_by_expr = sqlparser::ast::OrderByExpr {
            expr: parse_expr("iv"),
            options: sqlparser::ast::OrderByOptions::default(),
            with_fill: None,
        };
        let pipe = sqlparser::ast::PipeOperator::OrderBy { exprs: vec![order_by_expr.clone()] };
        let expected = expected_order_by_over_interval(&order_by_expr, &schema, &options);
        let translated =
            translate_pipe_operator::<Forward, ParserDB>(&pipe, &schema, &options, &mut |_| {})
                .expect("a pipe ORDER BY over an interval keeps the position key");
        assert_eq!(translated, sqlparser::ast::PipeOperator::OrderBy { exprs: vec![expected] });
    }

    #[test]
    fn a_match_recognize_order_by_over_an_interval_reads_the_position_key() {
        let schema = interval_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let order_by_expr = sqlparser::ast::OrderByExpr {
            expr: parse_expr("iv"),
            options: sqlparser::ast::OrderByOptions::default(),
            with_fill: None,
        };
        let inner_table = Box::new(TableFactor::Table {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("t"))]),
            alias: None,
            args: None,
            with_hints: vec![],
            version: None,
            with_ordinality: false,
            partitions: vec![],
            json_path: None,
            sample: None,
            index_directives: vec![],
            inheritance: None,
        });
        let table = TableFactor::MatchRecognize {
            table: inner_table.clone(),
            partition_by: vec![],
            order_by: vec![order_by_expr.clone()],
            measures: vec![],
            rows_per_match: None,
            after_match_skip: None,
            pattern: sqlparser::ast::MatchRecognizePattern::Concat(vec![]),
            symbols: vec![],
            alias: None,
        };
        let expected = expected_order_by_over_interval(&order_by_expr, &schema, &options);
        let translated =
            translate_table_factor::<Forward, ParserDB>(&table, &schema, &options, &mut |_| {})
                .expect("a MATCH_RECOGNIZE order by over an interval keeps the position key");
        assert_eq!(
            translated,
            TableFactor::MatchRecognize {
                table: inner_table.clone(),
                partition_by: vec![],
                order_by: vec![expected],
                measures: vec![],
                rows_per_match: None,
                after_match_skip: None,
                pattern: sqlparser::ast::MatchRecognizePattern::Concat(vec![]),
                symbols: vec![],
                alias: None,
            }
        );
    }

    #[test]
    fn a_values_column_named_as_a_variable_keeps_its_variable_translation() {
        let schema = interval_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let query = parse_query("SELECT x FROM (VALUES ('1 day'::interval)) v (x)");
        let select = query.body.as_ref().as_select().expect("the select body");
        assert!(values_relation_carries_interval(select, &schema, &options));
        let variables = vec![crate::options::BoundVariable::new(String::from("x"), None)];
        let scoped = options.with_variables(&variables);
        assert!(!values_relation_carries_interval(select, &schema, &scoped));
    }

    #[test]
    fn a_pivot_any_value_source_translates_its_order_by() {
        let s = empty_schema();
        let o = Pg2SqliteOptions::default();
        let ob = sqlparser::ast::OrderByExpr {
            expr: parse_expr("a"),
            options: sqlparser::ast::OrderByOptions::default(),
            with_fill: None,
        };
        let expected = ob.clone();
        let source = PivotValueSource::Any(vec![ob]);
        let got = translate_pivot_value_source::<TestDirection<false>, ParserDB>(
            &source,
            &s,
            &o,
            &mut |_| {},
        )
        .expect("a pivot ANY value source translates its order by");
        assert_eq!(got, PivotValueSource::Any(vec![expected]));
    }

    #[test]
    fn a_query_output_defined_by_an_interval_column_or_expression_carries() {
        let schema = interval_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        for sql in ["SELECT iv FROM t", "SELECT s FROM (SELECT '1 day'::interval AS s FROM t) y"] {
            let carries = query_output_carries(
                &parse_query(sql),
                &schema,
                &options,
                |column| {
                    crate::impls::interval::is_interval_data_type(column.data_type(), &schema)
                        .then_some(())
                },
                |expr, schema, options| {
                    Ok(crate::impls::expression_type::is_interval_typed(expr, schema, options)
                        .then_some(()))
                },
            )
            .expect("the output's scope settles");
            assert!(carries, "{sql}: the output answers the interval read");
        }
    }

    /// Answers `"column"` for every table column a definition reads.
    #[expect(clippy::unnecessary_wraps, reason = "the reader `evaluate_definition` takes")]
    fn read_column(_: &super::ColumnDeclaration<'_, ParserDB>) -> Option<&'static str> {
        Some("column")
    }

    /// Answers `"expression"` for every expression a definition reads.
    #[expect(clippy::unnecessary_wraps, reason = "the reader `evaluate_definition` takes")]
    fn read_expression(
        _: &Expr,
        _: &ParserDB,
        _: &crate::options::TranslationContext<'_, ParserDB>,
    ) -> Result<Option<&'static str>, crate::errors::Error> {
        Ok(Some("expression"))
    }

    /// The operands `expr` joins with binary operators, left to right.
    fn operands<'e>(expr: &'e Expr, found: &mut Vec<&'e Expr>) {
        match expr {
            Expr::BinaryOp { left, right, .. } => {
                operands(left, found);
                operands(right, found);
            }
            operand => found.push(operand),
        }
    }

    #[test]
    fn a_function_parameter_reads_as_opaque_unless_a_column_shadows_it() {
        use sql_traits::{
            structs::{ColumnDefinition, ExpressionContext, ExpressionScope, IdentifierCase},
            traits::DatabaseLike,
        };

        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE t (x INT8);
             CREATE FUNCTION f(x INT8) RETURNS INT8 LANGUAGE sql AS 'SELECT x';",
        )
        .unwrap();
        let function = schema.functions().next().unwrap();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());

        // `None` stands for an opaque definition.
        for (sql, expected) in [
            ("SELECT x", None),
            ("SELECT x FROM t", Some("column")),
            ("SELECT x FROM (SELECT 1 AS x) AS s", Some("expression")),
        ] {
            let body = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
            let context = ExpressionContext::for_statement(
                &body,
                &ExpressionScope::FunctionBody(function),
                &schema,
                IdentifierCase::AsWritten,
            )
            .unwrap();
            let sqlparser::ast::Statement::Query(query) = &body else { unreachable!() };
            let SetExpr::Select(select) = query.body.as_ref() else { unreachable!() };
            let SelectItem::UnnamedExpr(reference) = &select.projection[0] else { unreachable!() };
            let (definition, _) = context.reference(reference).unwrap().expect("x binds");
            let parameter = matches!(definition, ColumnDefinition::Parameter { ordinal: 0, .. });
            assert_eq!(parameter, expected.is_none(), "{sql}");

            let evaluated = match super::evaluate_definition(
                &definition,
                &schema,
                &options,
                &read_column,
                &read_expression,
                &super::equal_values,
            )
            .unwrap()
            {
                super::DefinitionValue::Known(value) => Some(value.expect("the reader answers")),
                super::DefinitionValue::Opaque => None,
            };
            assert_eq!(evaluated, expected, "{sql}");
            let found = super::definition_find(
                &definition,
                &schema,
                &options,
                &read_column,
                &read_expression,
            )
            .unwrap();
            assert_eq!(found, expected, "{sql}");
        }
    }

    /// PostgreSQL types a column of a `VALUES` list as it types the same rows
    /// joined by `UNION ALL`, one type across every row, so the two read
    /// alike. A column carries what every row agrees on, nothing where two
    /// rows disagree, and is opaque where a row is, while a search takes the
    /// first row that answers.
    #[test]
    fn a_values_column_reads_as_the_union_of_its_rows() {
        use sql_traits::{
            structs::{ColumnDefinition, ExpressionContext, ExpressionScope, IdentifierCase},
            traits::DatabaseLike,
        };

        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE t (x INT8);
             CREATE FUNCTION f(p INT8) RETURNS INT8 LANGUAGE sql AS 'SELECT p';",
        )
        .unwrap();
        let function = schema.functions().next().unwrap();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        // What `v.y` evaluates to, `None` when opaque, and what a search over
        // it finds.
        let read = |sql: &str, is_shape: fn(&ColumnDefinition<'_, '_, '_, ParserDB>) -> bool| {
            let body = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
            let context = ExpressionContext::for_statement(
                &body,
                &ExpressionScope::FunctionBody(function),
                &schema,
                IdentifierCase::AsWritten,
            )
            .unwrap();
            let sqlparser::ast::Statement::Query(query) = &body else { unreachable!() };
            let SetExpr::Select(select) = query.body.as_ref() else { unreachable!() };
            let SelectItem::UnnamedExpr(reference) = &select.projection[0] else { unreachable!() };
            let (definition, _) = context.reference(reference).unwrap().expect("v.y binds");
            assert!(is_shape(&definition), "{sql}");
            let value = match super::evaluate_definition(
                &definition,
                &schema,
                &options,
                &read_column,
                &read_expression,
                &super::equal_values,
            )
            .unwrap()
            {
                super::DefinitionValue::Known(value) => Some(value),
                super::DefinitionValue::Opaque => None,
            };
            let found = super::definition_find(
                &definition,
                &schema,
                &options,
                &read_column,
                &read_expression,
            )
            .unwrap();
            (value, found)
        };

        for (values, union, expected) in [
            (
                "SELECT v.y FROM t, LATERAL (VALUES (t.x), (t.x)) AS v(y)",
                "SELECT v.y FROM (SELECT t.x FROM t UNION ALL SELECT t.x FROM t) AS v(y)",
                (Some(Some("column")), Some("column")),
            ),
            (
                "SELECT v.y FROM t, LATERAL (VALUES (1), (t.x)) AS v(y)",
                "SELECT v.y FROM (SELECT 1 UNION ALL SELECT t.x FROM t) AS v(y)",
                (Some(None), Some("expression")),
            ),
            (
                "SELECT v.y FROM (VALUES (p), (1)) AS v(y)",
                "SELECT v.y FROM (SELECT p UNION ALL SELECT 1) AS v(y)",
                (None, Some("expression")),
            ),
            (
                "SELECT v.y FROM (VALUES (p), (p)) AS v(y)",
                "SELECT v.y FROM (SELECT p UNION ALL SELECT p) AS v(y)",
                (None, None),
            ),
        ] {
            let from_values =
                read(values, |definition| matches!(definition, ColumnDefinition::Values { .. }));
            let from_union = read(union, |definition| {
                matches!(definition, ColumnDefinition::SetOperation { .. })
            });
            assert_eq!(from_values, expected, "{values}");
            assert_eq!(from_union, expected, "{union}");
        }
    }

    /// A column of `unnest` reads as a column of the array's element type and
    /// the `WITH ORDINALITY` column as a `bigint`, while an array whose type is
    /// unknown, or is spelled as no array of an element, leaves its elements
    /// opaque.
    #[test]
    fn an_unnest_column_reads_as_its_element_type() {
        use sql_traits::{
            structs::{ColumnDefinition, ExpressionContext, ExpressionScope, IdentifierCase},
            traits::DatabaseLike,
        };
        use sqlparser::ast::DataType;

        /// Answers the type of every column a definition reads.
        #[expect(clippy::unnecessary_wraps, reason = "the reader `evaluate_definition` takes")]
        fn read_type(column: &super::ColumnDeclaration<'_, ParserDB>) -> Option<DataType> {
            Some(column.data_type().clone())
        }
        /// Answers no type for an expression, which no case here reads.
        #[expect(clippy::unnecessary_wraps, reason = "the reader `evaluate_definition` takes")]
        fn read_no_expression(
            _: &Expr,
            _: &ParserDB,
            _: &crate::options::TranslationContext<'_, ParserDB>,
        ) -> Result<Option<DataType>, crate::errors::Error> {
            Ok(None)
        }

        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE t (tags TEXT[]);
             CREATE FUNCTION f() RETURNS INT8 LANGUAGE sql AS 'SELECT 1';",
        )
        .unwrap();
        let function = schema.functions().next().unwrap();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        // `None` stands for an opaque definition.
        for (sql, ordinality, expected) in [
            ("SELECT u.x FROM t, unnest(t.tags) AS u(x)", false, Some(DataType::Text)),
            (
                "SELECT u.n FROM t, unnest(t.tags) WITH ORDINALITY AS u(x, n)",
                true,
                Some(DataType::BigInt(None)),
            ),
            ("SELECT u.x FROM t, unnest(ARRAY[t.tags[1]]) AS u(x)", false, None),
            ("SELECT u.x FROM unnest(NULL::_record) AS u(x)", false, None),
        ] {
            let body = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap().remove(0);
            let context = ExpressionContext::for_statement(
                &body,
                &ExpressionScope::FunctionBody(function),
                &schema,
                IdentifierCase::AsWritten,
            )
            .unwrap();
            let sqlparser::ast::Statement::Query(query) = &body else { unreachable!() };
            let SetExpr::Select(select) = query.body.as_ref() else { unreachable!() };
            let SelectItem::UnnamedExpr(reference) = &select.projection[0] else { unreachable!() };
            let (definition, _) = context.reference(reference).unwrap().expect("binds");
            assert_eq!(
                matches!(definition, ColumnDefinition::Ordinality),
                ordinality,
                "{sql}: {definition:?}"
            );
            assert!(
                ordinality || matches!(definition, ColumnDefinition::ArrayElement { .. }),
                "{sql}: {definition:?}"
            );
            let evaluated = match super::evaluate_definition(
                &definition,
                &schema,
                &options,
                &read_type,
                &read_no_expression,
                &super::equal_values,
            )
            .unwrap()
            {
                super::DefinitionValue::Known(value) => Some(value.expect("the reader answers")),
                super::DefinitionValue::Opaque => None,
            };
            assert_eq!(evaluated, expected, "{sql}");
            let found = super::definition_find(
                &definition,
                &schema,
                &options,
                &read_type,
                &read_no_expression,
            )
            .unwrap();
            assert_eq!(found, expected, "{sql}");
        }
    }

    /// A PL/pgSQL variable, and a field of a record variable, stand for values
    /// only the running body knows.
    #[test]
    fn a_plpgsql_variable_and_its_field_read_as_opaque() {
        use sql_traits::{
            structs::{ColumnDefinition, IdentifierCase, TargetName},
            traits::{DatabaseLike, FunctionLike},
        };

        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE t (name TEXT);
             CREATE FUNCTION f(p TEXT) RETURNS VOID LANGUAGE plpgsql AS $$
             DECLARE r t%ROWTYPE;
             BEGIN
                 SELECT * INTO r FROM t;
                 EXECUTE 'SELECT ' || p || r.name;
             END $$;",
        )
        .unwrap();
        let function = schema
            .function_by_target(TargetName::new("f", false), IdentifierCase::AsWritten)
            .unwrap()
            .expect("f is declared");
        let body = function.dynamic_execution_sites(&schema).unwrap();
        let sites = body.sites().unwrap();
        let [site] = sites.as_slice() else { panic!("one site") };
        let context = site.context(IdentifierCase::Folded).unwrap();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let mut found = Vec::new();
        operands(site.command(), &mut found);
        let mut bound = Vec::new();
        for operand in found {
            let Some((definition, _)) = context.reference(operand).unwrap() else { continue };
            assert!(
                matches!(
                    definition,
                    ColumnDefinition::Variable(_) | ColumnDefinition::VariableField(_)
                ),
                "{operand}"
            );
            let evaluated = super::evaluate_definition(
                &definition,
                &schema,
                &options,
                &read_column,
                &read_expression,
                &super::equal_values,
            )
            .unwrap();
            assert!(matches!(evaluated, super::DefinitionValue::Opaque), "{operand}");
            let searched = super::definition_find(
                &definition,
                &schema,
                &options,
                &read_column,
                &read_expression,
            )
            .unwrap();
            assert_eq!(searched, None, "{operand}");
            bound.push(operand.to_string());
        }
        assert_eq!(bound, ["p", "r.name"]);
    }
}
