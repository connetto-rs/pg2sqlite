//! Shared AST construction helpers for building function calls, literals,
//! and argument extraction. Used by both forward and reverse function
//! translators to reduce boilerplate.

use sql_values::postgres::{CastValue, number_constant};
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments,
    GroupByExpr, Ident, ObjectName, ObjectNamePart, UnaryOperator, Value, ValueWithSpan,
    WindowType,
};
use sqlparser_expr_eval::syntax::{signed_number, unnest};

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Create an unnamed function argument from an expression.
#[must_use]
pub(crate) fn unnamed_arg(expr: Expr) -> FunctionArg {
    FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
}

/// Create a single-quoted string literal expression.
#[must_use]
pub(crate) fn string_literal(s: &str) -> Expr {
    Expr::Value(ValueWithSpan {
        value: Value::SingleQuotedString(s.to_string()),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// The text of `expr` when it is a single-quoted string literal.
///
/// The read next to [`string_literal`], which is the write. Borrows rather
/// than cloning, since several callers only compare the text.
///
/// Single quotes only. A double-quoted `"x"` is an identifier in PostgreSQL
/// and parses as one under both dialects this crate uses, so
/// `Value::DoubleQuotedString` never reaches a translator and an arm for it
/// would be dead.
#[must_use]
pub(crate) fn single_quoted_literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(text), .. }) => Some(text),
        _ => None,
    }
}

/// The text of a string literal in any of PostgreSQL's spellings, escapes
/// already resolved by the parser.
#[must_use]
pub(crate) fn string_literal_text(value: &Value) -> Option<&str> {
    match value {
        Value::SingleQuotedString(text)
        | Value::NationalStringLiteral(text)
        | Value::EscapedStringLiteral(text)
        | Value::UnicodeStringLiteral(text) => Some(text),
        Value::DollarQuotedString(quoted) => Some(&quoted.value),
        _ => None,
    }
}

/// Whether `function` calls `name`, compared without case.
#[must_use]
pub(crate) fn is_function_named(function: &sqlparser::ast::Function, name: &str) -> bool {
    crate::impls::object_name::last_ident(&function.name)
        .is_some_and(|ident| ident.value.eq_ignore_ascii_case(name))
}

/// The argument list of a call to the plain catalogue function `name`, or
/// `None` when the call is not that function or carries ODBC syntax,
/// parameters, a filter, a null treatment, a `KEEP`, a window or an argument
/// clause.
#[must_use]
pub(crate) fn plain_catalog_function_args<'a>(
    function: &'a Function,
    name: &str,
) -> Option<&'a FunctionArgumentList> {
    if crate::impls::object_name::postgres_catalog_function_name(&function.name)
        .is_none_or(|called| called != name)
        || function.uses_odbc_syntax
        || !matches!(function.parameters, FunctionArguments::None)
        || function.filter.is_some()
        || function.null_treatment.is_some()
        || function.keep.is_some()
        || function.over.is_some()
        || !function.within_group.is_empty()
    {
        return None;
    }
    let FunctionArguments::List(arguments) = &function.args else {
        return None;
    };
    if !arguments.clauses.is_empty() {
        return None;
    }
    Some(arguments)
}

/// The one expression `(SELECT <expr>)` projects, when the subquery reads
/// nothing and answers exactly that.
///
/// Lets a caller see the literal behind a subquery without guessing at what a
/// subquery over a relation would answer.
#[must_use]
pub(crate) fn scalar_subquery_projection(expr: &Expr) -> Option<&Expr> {
    let Expr::Subquery(query) = expr else { return None };
    query_projection(query)
}

/// Writes `expr`, when it is `(SELECT f(...) AS f)` with the output name
/// PostgreSQL prints for the call, as `(SELECT f(...))`, the same value.
pub(crate) fn drop_call_output_name(expr: &mut Expr) {
    if let Expr::Subquery(query) = expr
        && matches!(query_projection(query), Some(Expr::Function(_)))
        && let sqlparser::ast::SetExpr::Select(select) = query.body.as_mut()
        && let [item] = select.projection.as_mut_slice()
        && let sqlparser::ast::SelectItem::ExprWithAlias { expr: projected, .. } = item
    {
        let projected = core::mem::replace(projected, Expr::Value(Value::Null.into()));
        *item = sqlparser::ast::SelectItem::UnnamedExpr(projected);
    }
}

/// The one expression `SELECT <expr>` projects, when the query reads nothing
/// and answers exactly that.
#[must_use]
pub(crate) fn query_projection(query: &sqlparser::ast::Query) -> Option<&Expr> {
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || query.fetch.is_some()
    {
        return None;
    }
    let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else { return None };
    let grouped = !matches!(
        &select.group_by,
        GroupByExpr::Expressions(keys, modifiers) if keys.is_empty() && modifiers.is_empty()
    );
    if !select.from.is_empty() || select.selection.is_some() || select.having.is_some() || grouped {
        return None;
    }
    match select.projection.as_slice() {
        [sqlparser::ast::SelectItem::UnnamedExpr(projected)] => Some(projected),
        [
            sqlparser::ast::SelectItem::ExprWithAlias {
                expr: projected @ Expr::Function(function),
                alias,
            },
        ] if crate::impls::object_name::last_ident(&function.name)
            .is_some_and(|name| crate::impls::object_name::same_identifier(name, alias)) =>
        {
            Some(projected)
        }
        _ => None,
    }
}

/// The subquery of PostgreSQL's array constructor `ARRAY(<subquery>)`.
///
/// sqlparser reads the constructor as a call named `array` whose argument is
/// the subquery itself, a shape no ordinary call takes, since PostgreSQL wants
/// `f((SELECT ...))` for a subquery argument.
#[must_use]
pub(crate) fn array_constructor_subquery(expr: &Expr) -> Option<&sqlparser::ast::Query> {
    match expr {
        Expr::Function(function @ Function { args: FunctionArguments::Subquery(query), .. })
            if is_function_named(function, "array") =>
        {
            Some(query)
        }
        _ => None,
    }
}

/// Create a numeric literal expression from a string representation.
#[must_use]
pub(crate) fn number_literal(n: &str) -> Expr {
    Expr::Value(ValueWithSpan {
        value: Value::Number(n.to_string(), false),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// Create a SQLite-compatible integer literal expression.
#[must_use]
pub(crate) fn integer_literal(value: i64) -> Expr {
    Expr::Value(ValueWithSpan {
        value: Value::Number(value.to_string(), false),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// The value of `expr` when it is an integer literal, with an optional sign.
///
/// The read next to [`integer_literal`], which is the write. Callers that need
/// a narrower type convert at the call site, so the range a caller accepts is
/// stated where that caller decides it rather than here.
#[must_use]
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn integer_literal_value(expr: &Expr) -> Option<i64> {
    match unnest(expr) {
        Expr::UnaryOp { op: UnaryOperator::Plus, expr: inner } => integer_literal_value(inner),
        Expr::UnaryOp { op: UnaryOperator::Minus, expr: inner }
            if signed_number(inner, true).is_none() =>
        {
            integer_literal_value(inner)?.checked_neg()
        }
        literal => {
            let (digits, negated) = signed_number(literal, false)?;
            let constant = if negated {
                number_constant(&format!("-{digits}"))
            } else {
                number_constant(digits)
            };
            match constant.ok()? {
                CastValue::Integer(value) => Some(value.into()),
                CastValue::Bigint(value) => Some(value),
                _ => None,
            }
        }
    }
}

/// Build a simple function call expression with unnamed positional arguments
/// and an optional window specification.
#[must_use]
pub(crate) fn simple_function_expr(name: &str, args: Vec<Expr>, over: Option<WindowType>) -> Expr {
    Expr::Function(Function {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
        uses_odbc_syntax: false,
        keep: None,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args.into_iter().map(unnamed_arg).collect(),
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over,
        within_group: vec![],
    })
}

/// A scalar call carrying the name and arguments of a relation call.
pub(crate) fn relation_function(name: &ObjectName, arguments: &[FunctionArg]) -> Function {
    Function {
        name: name.clone(),
        uses_odbc_syntax: false,
        keep: None,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: arguments.to_vec(),
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
    }
}

/// `trim(text, <blanks>)`, stripping the blanks C's `isspace` names, as
/// PostgreSQL's input functions trim. SQLite's one-argument `trim` strips only
/// spaces.
#[must_use]
pub(crate) fn trim_postgres_blanks(text: Expr) -> Expr {
    let blanks = simple_function_expr(
        "char",
        [32, 9, 10, 11, 12, 13].map(|code: u8| number_literal(&code.to_string())).to_vec(),
        None,
    );
    simple_function_expr("trim", vec![text, blanks], None)
}

/// Extract an expression from a function argument, returning an error for
/// non-expression arguments (wildcards, qualified wildcards).
pub(crate) fn function_arg_expr_or_err(arg: &FunctionArg) -> Result<&Expr, Error> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
        | FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. }
        | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. } => Ok(e),
        _ => Err(Error::reverse_refusal("Expected expression argument in function".to_string())),
    }
}

/// The positional argument count, or `None` for a shape where arity says
/// nothing.
///
/// `FunctionArguments::None` is the argument-less spelling, so zero, while a
/// subquery-shaped argument list has no positional count to report.
pub(crate) fn positional_arity(args: &FunctionArguments) -> Option<i32> {
    match args {
        FunctionArguments::List(list) => i32::try_from(list.args.len()).ok(),
        FunctionArguments::None => Some(0),
        FunctionArguments::Subquery(_) => None,
    }
}

/// Extract exactly `count` expression references from function arguments,
/// returning an error naming `func_name` if the count doesn't match.
pub(crate) fn extract_exactly<'a>(
    args: &'a FunctionArguments,
    count: usize,
    func_name: &str,
) -> Result<Vec<&'a Expr>, Error> {
    extract_exactly_with(args, count, func_name, Error::forward_refusal)
}

pub(crate) fn extract_exactly_reverse<'a>(
    args: &'a FunctionArguments,
    count: usize,
    func_name: &str,
) -> Result<Vec<&'a Expr>, Error> {
    extract_exactly_with(args, count, func_name, Error::reverse_refusal)
}

fn extract_exactly_with<'a>(
    args: &'a FunctionArguments,
    count: usize,
    func_name: &str,
    refusal: impl FnOnce(String) -> Error,
) -> Result<Vec<&'a Expr>, Error> {
    let exprs: Vec<&Expr> = crate::impls::shared_helpers::function_argument_exprs(args);
    if exprs.len() != count {
        return Err(refusal(format!(
            "{func_name}() requires exactly {count} argument{}",
            if count == 1 { "" } else { "s" }
        )));
    }
    Ok(exprs)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sqlparser::ast::{FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments};

    use super::*;

    #[test]
    fn string_literal_produces_single_quoted() {
        let expr = string_literal("now");
        assert_eq!(expr.to_string(), "'now'");
    }

    #[test]
    fn number_literal_produces_number() {
        let expr = number_literal("42");
        assert_eq!(expr.to_string(), "42");
    }

    #[test]
    fn integer_literal_produces_number() {
        let expr = integer_literal(7);
        assert_eq!(expr.to_string(), "7");
    }

    #[test]
    fn simple_function_expr_builds_call() {
        let expr = simple_function_expr("datetime", vec![string_literal("now")], None);
        assert_eq!(expr.to_string(), "datetime('now')");
    }

    #[test]
    fn extract_exactly_validates_count() {
        let args = FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(string_literal("a")))],
            clauses: vec![],
        });
        assert!(extract_exactly(&args, 1, "test").is_ok());
        assert!(extract_exactly(&args, 2, "test").is_err());
    }

    #[test]
    fn function_arg_expr_or_err_rejects_wildcard() {
        let wildcard = FunctionArg::Unnamed(FunctionArgExpr::Wildcard);
        assert!(function_arg_expr_or_err(&wildcard).is_err());
    }

    #[test]
    fn a_function_projection_accepts_only_its_postgres_output_name() {
        for (sql, accepted) in [
            ("(SELECT public.f() AS f)", true),
            ("(SELECT public.F() AS f)", true),
            ("(SELECT public.f() AS \"f\")", true),
            ("(SELECT public.\"F\"() AS \"F\")", true),
            ("(SELECT public.f() AS other)", false),
            ("(SELECT public.f() AS \"F\")", false),
            ("(SELECT public.\"F\"() AS f)", false),
            ("(SELECT 1 AS f)", false),
        ] {
            let expression =
                sqlparser::parser::Parser::new(&sqlparser::dialect::PostgreSqlDialect {})
                    .try_with_sql(sql)
                    .and_then(|mut parser| parser.parse_expr())
                    .expect("an expression");
            assert_eq!(scalar_subquery_projection(&expression).is_some(), accepted, "{sql}");
        }
    }

    /// `HAVING` and `FETCH` may leave the one row out, answering `NULL`.
    #[test]
    fn a_query_that_may_answer_no_row_projects_nothing() {
        let projection = |sql: &str| {
            let expr = sqlparser::parser::Parser::new(&sqlparser::dialect::PostgreSqlDialect {})
                .try_with_sql(sql)
                .and_then(|mut parser| parser.parse_expr())
                .expect("an expression");
            scalar_subquery_projection(&expr).map(ToString::to_string)
        };
        assert_eq!(projection("(SELECT true)").as_deref(), Some("true"));
        assert_eq!(projection("(SELECT true HAVING false)"), None);
        assert_eq!(projection("(SELECT true FETCH FIRST 0 ROWS ONLY)"), None);
    }
}
