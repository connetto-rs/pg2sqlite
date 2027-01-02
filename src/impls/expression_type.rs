//! The PostgreSQL type an expression has, read from what the statement writes.

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use core::{cell::RefCell, ops::ControlFlow};

use sql_traits::{
    structs::IdentifierCase,
    traits::DataTypeLike as _,
    utils::{normalize_sqlparser_type, walk::walk_expressions},
};
use sqlparser::{
    ast::{
        BinaryOperator, DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
        Ident, ObjectName, UnaryOperator, Value,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
};
use sqlparser_expr_eval::{
    ContextFreeDialect as _, literal_type,
    sql_values::postgres::{BuiltinType, number_literal_type},
    syntax::{boolean_by_construction, signed_number},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address,
        function_helpers::{positional_arity, relation_function, unnamed_arg},
        object_name::last_ident,
        shared_helpers::{
            ColumnDeclaration, Combination, combined_in_scope, function_arg_expr,
            function_argument_exprs, query_output,
        },
        translator_impls::postgis,
    },
};

/// PostgreSQL's name for the type of an untyped literal such as `NULL` or
/// `'abc'`, which the call it is passed to decides.
pub(crate) const UNKNOWN: &str = "unknown";

#[cfg(all(test, feature = "std"))]
std::thread_local! {
    pub(crate) static CALL_TYPINGS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// The PostgreSQL type name of `expr`, or [`None`] when nothing the statement
/// writes decides it.
///
/// # Errors
///
/// Propagates the unresolved reference the scope answers for a column no
/// relation in it declares, and a call whose name sql-traits cannot read.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn type_name<'e, DB: sql_traits::traits::DatabaseLike>(
    expr: &'e Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Cow<'e, str>>, Error> {
    // PostgreSQL folds the minuses into the constant, so
    // `-9223372036854775808` is a `bigint` whose digits alone are `numeric`.
    if let Expr::UnaryOp { op: UnaryOperator::Minus, .. } = expr
        && let Some((digits, negated)) = signed_number(expr, false)
    {
        return Ok(number_literal_type(digits, negated)
            .and_then(builtin_type_name)
            .map(Cow::Borrowed));
    }
    if answers_only_null(expr) {
        return Ok(Some(Cow::Borrowed(UNKNOWN)));
    }
    Ok(match expr {
        Expr::Nested(inner) => type_name(inner, schema, options)?,
        Expr::Cast { data_type, .. } => Some(normalize_sqlparser_type(data_type)),
        Expr::TypedString(typed) => Some(normalize_sqlparser_type(&typed.data_type)),
        Expr::Value(value) => {
            match options.parameter_type(&value.value) {
                Some(data_type) => {
                    Some(Cow::Owned(normalize_sqlparser_type(data_type).into_owned()))
                }
                None => literal_type_name(&value.value).map(Cow::Borrowed),
            }
        }
        Expr::Interval(_) => Some(Cow::Borrowed("interval")),
        Expr::Extract { .. } => Some(Cow::Borrowed("numeric")),
        Expr::Function(call) => call_type_name(call, schema, options)?.map(Cow::Owned),
        _ if boolean_by_construction(expr) => Some(Cow::Borrowed("BOOLEAN")),
        Expr::BinaryOp { left, op, right } => {
            if let Some(document) = json_operator_type(left, op, schema, options)? {
                return Ok(Some(Cow::Borrowed(document)));
            }
            crate::impls::translator_impls::blob_operator::result_type(
                left, op, right, schema, options,
            )?
            .map(|result| Cow::Owned(normalize_sqlparser_type(&result).into_owned()))
        }
        Expr::Array(array) => {
            common_type(&array.elem, schema, options)?
                .map(|element| Cow::Owned(format!("{element}[]")))
        }
        // A missing ELSE is NULL, which takes the type of the other branches.
        Expr::Case { conditions, else_result, .. } => {
            let results: Vec<&Expr> =
                conditions.iter().map(|when| &when.result).chain(else_result.as_deref()).collect();
            common_type(results, schema, options)?.map(Cow::Owned)
        }
        Expr::Subquery(query) => query_output_type_name(query, 0, schema, options)?.map(Cow::Owned),
        _ if let Some(call) = keyword_call(expr) => {
            call_type_name(&call, schema, options)?.map(Cow::Owned)
        }
        _ => {
            combined_in_scope(
                expr,
                schema,
                options,
                |column| Some(declared_type_name(column, schema)),
                owned_type_name,
                &arms_common_type(schema),
            )?
            .map(Cow::Owned)
        }
    })
}

/// Whether `expr` can answer nothing but an untyped `NULL`, as a `CASE` over a
/// field of the record a trigger's event lacks does once the field is read as
/// `NULL`. The values beside it then decide the type they share.
pub(crate) fn answers_only_null(expr: &Expr) -> bool {
    match expr {
        Expr::Value(value) => value.value == Value::Null,
        Expr::Nested(inner) => answers_only_null(inner),
        Expr::Case { conditions, else_result, .. } => {
            conditions
                .iter()
                .map(|when| &when.result)
                .chain(else_result.as_deref())
                .all(answers_only_null)
        }
        Expr::Function(call) => {
            let arguments = function_argument_exprs(&call.args);
            !arguments.is_empty()
                && last_ident(&call.name).is_some_and(|name| {
                    ["coalesce", "greatest", "least"]
                        .iter()
                        .any(|settling| name.value.eq_ignore_ascii_case(settling))
                })
                && arguments.into_iter().all(answers_only_null)
        }
        _ => false,
    }
}

/// The type a JSON path operator answers: `->>` and `#>>` answer `text`, `->`
/// and `#>` the type of their `json` or `jsonb` left operand, and `#-` over
/// `jsonb` answers `jsonb`. `-` and `||` are typed with the other arithmetic
/// operators, which read each operand once.
fn json_operator_type<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<&'static str>, Error> {
    let over_json = match op {
        BinaryOperator::LongArrow | BinaryOperator::HashLongArrow => return Ok(Some("text")),
        BinaryOperator::Arrow | BinaryOperator::HashArrow => Some("json"),
        BinaryOperator::HashMinus => None,
        _ => return Ok(None),
    };
    let Some(left_type) = type_name(left, schema, options)? else { return Ok(None) };
    Ok(if left_type.eq_ignore_ascii_case("jsonb") {
        Some("jsonb")
    } else if left_type.eq_ignore_ascii_case("json") {
        over_json
    } else {
        None
    })
}

/// The PostgreSQL type name of the column `query` answers at `position`, or
/// [`None`] when nothing the statement writes decides it.
///
/// # Errors
///
/// As [`type_name`].
pub(crate) fn query_output_type_name<DB: sql_traits::traits::DatabaseLike>(
    query: &sqlparser::ast::Query,
    position: usize,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    query_output(
        query,
        position,
        schema,
        options,
        |column| Some(declared_type_name(column, schema)),
        owned_type_name,
        &arms_common_type(schema),
    )
}

/// The type PostgreSQL's `select_common_type` settles the arms of a set
/// operation or the rows of a `VALUES` list on, an untyped literal taking the
/// type of the arms beside it.
pub(crate) fn arms_common_type<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
) -> impl Fn(Combination, Vec<Option<String>>) -> Option<String> + '_ {
    move |_combination, types| {
        let types: Vec<Option<&str>> = types.iter().map(Option::as_deref).collect();
        schema.common_type_name(&types).map(Cow::into_owned)
    }
}

/// Whether a type name, as [`type_name`] spells it, names an array type.
pub(crate) fn is_array_type_name(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    lowered.ends_with("[]") || lowered.starts_with("array")
}

/// Whether `expr` settles on the `interval` type: an `INTERVAL '…'`
/// literal, an interval column of any typmod, a cast to `interval`, or a
/// `coalesce`, `greatest`, `least`, `nullif`, `min`, `max` or `CASE` that
/// settles on an interval result, a negation or a `+`/`-` that settles on an
/// interval on both sides, a `*` with an interval on exactly one side, and a
/// `/` with an interval on the left only. `false` when nothing the statement
/// writes settles the type, a column it cannot resolve included, so a
/// position that only decides on the answer keeps its ordinary translation.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn is_interval_typed<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    match expr {
        Expr::Nested(inner) => is_interval_typed(inner, schema, options),
        Expr::Interval(_) => true,
        Expr::UnaryOp { op: UnaryOperator::Minus, expr: inner } => {
            is_interval_typed(inner, schema, options)
        }
        Expr::BinaryOp { op: BinaryOperator::Plus | BinaryOperator::Minus, left, right } => {
            is_interval_typed(left, schema, options) && is_interval_typed(right, schema, options)
        }
        Expr::BinaryOp { op: BinaryOperator::Multiply, left, right } => {
            is_interval_typed(left, schema, options) != is_interval_typed(right, schema, options)
        }
        Expr::BinaryOp { op: BinaryOperator::Divide, left, right } => {
            is_interval_typed(left, schema, options) && !is_interval_typed(right, schema, options)
        }
        _ => {
            type_name(expr, schema, options)
                .ok()
                .flatten()
                .is_some_and(|name| is_interval_type_name(&name.to_ascii_lowercase()))
        }
    }
}

/// Whether a type name is `interval`, with or without a field-list and
/// precision qualifier.
fn is_interval_type_name(lower: &str) -> bool {
    lower.split([' ', '(']).next().is_some_and(|first| first == "interval")
}

/// The type name of a column's declaration.
pub(crate) fn declared_type_name<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDeclaration<'_, DB>,
    schema: &DB,
) -> String {
    normalize_sqlparser_type(column.data_type().spelled(schema).as_ref()).into_owned()
}

/// [`type_name`] for an expression a relation in scope defines a column by.
pub(crate) fn owned_type_name<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    options.kept_answer(
        expr,
        schema,
        |answers| &answers.type_names,
        || Ok(type_name(expr, schema, options)?.map(Cow::into_owned)),
    )
}

/// The type PostgreSQL's `select_common_type` settles on for `values`, as
/// `ARRAY[...]` and `CASE` resolve their results.
pub(crate) fn common_type<'v, DB: sql_traits::traits::DatabaseLike>(
    values: impl IntoIterator<Item = &'v Expr>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    let types = values
        .into_iter()
        .map(|value| type_name(value, schema, options))
        .collect::<Result<Vec<_>, Error>>()?;
    let types: Vec<Option<&str>> = types.iter().map(Option::as_deref).collect();
    Ok(schema.common_type_name(&types).map(Cow::into_owned))
}

/// The [`DataType`] a type name answered by [`type_name`] spells.
#[must_use]
pub(crate) fn parse_type_name(name: &str) -> Option<DataType> {
    Parser::new(&PostgreSqlDialect {}).try_with_sql(name).ok()?.parse_data_type().ok()
}

/// The type PostgreSQL gives a literal, or [`None`] for one it does not
/// type on sight.
fn literal_type_name(value: &Value) -> Option<&'static str> {
    builtin_type_name(literal_type(value)?)
}

/// The name [`type_name`] spells a literal's type with, or [`None`] for a
/// type it does not name.
fn builtin_type_name(builtin: BuiltinType) -> Option<&'static str> {
    Some(match builtin {
        BuiltinType::Unknown => UNKNOWN,
        BuiltinType::Boolean => "BOOLEAN",
        BuiltinType::Integer => "INT",
        BuiltinType::Bigint => "BIGINT",
        BuiltinType::Numeric(_) => "NUMERIC",
        _ => return None,
    })
}

/// What the calls typed in one scope against one schema return, by the
/// address of each call.
pub(crate) struct CallTypes {
    /// The address of the schema, which outlives them.
    schema: usize,
    /// The addresses of the calls whose types are kept, those of the
    /// expressions being read, which outlive them. A call built and dropped
    /// while they are kept, as the evaluator builds one for `SUBSTRING(s
    /// FROM 2)`, is typed each time.
    kept: Rc<BTreeSet<usize>>,
    types: RefCell<BTreeMap<usize, Option<String>>>,
}

impl CallTypes {
    /// None yet, for the calls at `kept` typed against `schema`.
    pub(crate) fn new<DB>(schema: &DB, kept: Rc<BTreeSet<usize>>) -> Self {
        Self { schema: address(schema), kept, types: RefCell::default() }
    }

    /// Whether no call's type is kept.
    pub(crate) fn keeps_none(&self) -> bool {
        self.kept.is_empty()
    }

    /// The type `call` returns against `schema`, or the one `read` gives,
    /// kept unless it is an error or `schema` is another one.
    ///
    /// # Errors
    ///
    /// Returns the error `read` raises.
    fn kept<DB>(
        &self,
        call: &Function,
        schema: &DB,
        read: impl FnOnce() -> Result<Option<String>, Error>,
    ) -> Result<Option<String>, Error> {
        let at = address(call);
        if address(schema) != self.schema || !self.kept.contains(&at) {
            return read();
        }
        if let Some(kept) = self.types.borrow().get(&at) {
            return Ok(kept.clone());
        }
        // Typing it keeps the types of the calls in its arguments.
        let answer = read()?;
        self.types.borrow_mut().insert(at, answer.clone());
        Ok(answer)
    }
}

/// The addresses of the calls `roots` make.
pub(crate) fn call_addresses(roots: &[&Expr]) -> BTreeSet<usize> {
    let mut addresses = BTreeSet::new();
    for root in roots {
        let _: ControlFlow<()> = walk_expressions(*root, |expr| {
            if let Expr::Function(call) = expr {
                addresses.insert(address(call));
            }
            ControlFlow::Continue(())
        });
    }
    addresses
}

/// The type `call` returns, resolved by sql-traits against the schema and
/// PostgreSQL's builtins, then against the SQLiteGIS catalog when the call
/// passes through to it, once per call where `options` keeps call types.
pub(crate) fn call_type_name<DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    match options.call_types() {
        Some(call_types) => {
            call_types.kept(call, schema, || resolved_type_name(call, schema, options))
        }
        None => resolved_type_name(call, schema, options),
    }
}

/// [`call_type_name`] without the kept types.
#[cfg_attr(feature = "std", recursive::recursive)]
fn resolved_type_name<DB: sql_traits::traits::DatabaseLike>(
    call: &Function,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<String>, Error> {
    #[cfg(all(test, feature = "std"))]
    CALL_TYPINGS.set(CALL_TYPINGS.get() + 1);
    let argument_types =
        argument_type_names(call, |argument| type_name(argument, schema, options))?;
    let argument_types: Vec<Option<&str>> = argument_types.iter().map(Option::as_deref).collect();
    if let Some(result) =
        schema.call_result_type_name(call, &argument_types, IdentifierCase::AsWritten)?
    {
        return Ok(Some(result.into_owned()));
    }
    // greatest and least settle on the common type of their arguments, as
    // PostgreSQL's `select_common_type` does, which the catalog answer above
    // leaves open.
    if last_ident(&call.name).is_some_and(|name| {
        name.value.to_ascii_lowercase().as_str() == "greatest"
            || name.value.to_ascii_lowercase().as_str() == "least"
    }) {
        return Ok(schema.common_type_name(&argument_types).map(Cow::into_owned));
    }
    if !options.is_sqlitegis_enabled() {
        return Ok(None);
    }
    Ok(positional_arity(&call.args)
        .zip(last_ident(&call.name))
        .and_then(|(arity, name)| postgis::sqlitegis_result_type(&name.value, arity))
        .map(String::from))
}

/// The call PostgreSQL's grammar reads `expr` as when it is written with
/// keywords, such as `substring(s, 2)` for `SUBSTRING(s FROM 2)`.
fn keyword_call(expr: &Expr) -> Option<Function> {
    let Expr::Overlay { expr, overlay_what, overlay_from, overlay_for } = expr else {
        return PostgreSqlDialect {}.syntax_call(expr);
    };
    let arguments: Vec<FunctionArg> = [expr, overlay_what, overlay_from]
        .into_iter()
        .chain(overlay_for)
        .map(|argument| unnamed_arg(argument.as_ref().clone()))
        .collect();
    Some(relation_function(&ObjectName::from(vec![Ident::new("overlay")]), &arguments))
}

/// The types of the arguments written by `call`.
pub(crate) fn argument_type_names<'call>(
    call: &'call Function,
    mut type_of: impl FnMut(&'call Expr) -> Result<Option<Cow<'call, str>>, Error>,
) -> Result<Vec<Option<Cow<'call, str>>>, Error> {
    Ok(match &call.args {
        FunctionArguments::None => Vec::new(),
        FunctionArguments::Subquery(_) => vec![None],
        FunctionArguments::List(list)
            if matches!(
                list.args.as_slice(),
                [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)]
            ) =>
        {
            Vec::new()
        }
        FunctionArguments::List(list) => {
            list.args
                .iter()
                .map(|argument| function_arg_expr(argument).map_or(Ok(None), &mut type_of))
                .collect::<Result<Vec<_>, Error>>()?
        }
    })
}
