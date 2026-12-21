//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `Expr` type.

use sql_traits::{
    structs::{Collation, ColumnDefinition},
    traits::{ColumnCollation, ColumnLike, DataTypeLike as _, DatabaseLike, TableLike},
};
use sql_values::postgres::{BuiltinType, ExtractField, PgArray, PgValue};
use sqlparser::{
    ast::{
        AccessExpr, Array, ArrayElemTypeDef, BinaryOperator, CaseWhen, CastKind, DataType,
        DateTimeField, Expr, Function, FunctionArg, FunctionArgExpr, Ident, InTarget, Interval,
        JsonKeyUniqueness, JsonPredicateType, LikeKind, ObjectName, ObjectNamePart, Query,
        SelectItem, SetExpr, Subscript, TableAlias, TableFactor, UnaryOperator, Value,
        ValueWithSpan, helpers::attached_token::AttachedToken,
    },
    tokenizer::Span,
};
use sqlparser_expr_eval::syntax::{boolean_by_construction, signed_number, unnest};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        datetime_helpers::{
            canonical_timestamptz_text, extract_field_of, is_offset_less_timestamp_call,
            local_timestamp_text, reads_offset,
        },
        expr_helpers::{
            case_when, for_each_child_expr, is_not_null, is_null, nested, not_predicate,
            null_safe_eq, null_safe_neq, rebuild,
        },
        function_helpers::{
            array_constructor_subquery, integer_literal, integer_literal_value, number_literal,
            plain_catalog_function_args, simple_function_expr, single_quoted_literal,
            string_literal, trim_postgres_blanks,
        },
        idioms::{delimited_membership, single_character},
        interval::{ClockShift, IntervalShift, interval_shift, interval_shift_scaled},
        object_name::{fts_table_name, postgres_catalog_function_name, quoted_ident},
        query_builder::{
            from_relation, plain_table_factor, single_expr_query, table_function_factor,
        },
        replay::{is_replayable, reject_duplicated_operand},
        request_zone::RequestZone,
        session_variable,
        shared_helpers::{
            declared_in_scope, declared_numeric_precision, declared_type_matches,
            extract_column_references_from_function, function_argument_exprs,
            inspect_declared_in_scope, is_bound_parameter, is_integral_expression,
            is_scale_preserving_call, numeric_scale, query_output_find, referenced_column_name,
            rescale_minor_units, scale_decimal_literal, scale_of, scale_parameter,
            translate_expr_recursive,
        },
        temporal_arithmetic::{
            TemporalKind, epoch_of_temporal_difference, from_year_one, temporal_kind_of,
            translate_temporal_binary_op, trim_trailing_zeros,
        },
        timezone::{
            TimestampAwareness, flipped_shifting_offset, normalize_timezone_modifier_for_sqlite,
            timestamp_awareness,
        },
        translator_impls::{
            array::{
                self, Quantifier, array_concat, array_overlap, is_json_array_representation,
                json_array_call, refuse_blob_element, representation_required,
                translate_array_literal, translate_array_subscript,
                translate_quantified_over_array,
            },
            case_fold, collation,
            create_index::FtsKey,
            data_type::{MAX_NUMERIC_PRECISION, scaled_numeric},
            definer_helper::{helper_membership, helper_value},
            function::cube_root_closed_form,
            helpers::Forward,
            uuid::uuid_as_text,
            vector::{UnstoredVector, is_vector_data_type},
        },
        type_kind::TypeKind,
        zone_clock::{RegisteredClock, ZoneClock, zone_clock},
    },
    traits::translator::TranslatorWithContext,
};

/// Extract the search query string from a to_tsquery expression.
fn extract_query_from_tsquery(func: &Function) -> Option<String> {
    // to_tsquery can have 1 or 2 args: to_tsquery('query') or
    // to_tsquery('config', 'query'). The query is always the last
    // expression argument.
    for expr in function_argument_exprs(&func.args).into_iter().rev() {
        if let Some(text) = single_quoted_literal(expr) {
            return Some(text.to_string());
        }
    }
    None
}

/// Translate PostgreSQL tsquery syntax to FTS5 MATCH syntax.
/// - `&` (AND) -> space (implicit AND in FTS5)
/// - `|` (OR) -> `OR`
/// - `!` (NOT) -> `NOT`
/// - `<->` and `<N>` (phrase/proximity) -> not directly supported, use space
/// - `:*` (prefix) -> `*` (FTS5 prefix syntax)
fn translate_tsquery_to_fts5(tsquery: &str) -> String {
    tsquery
        .replace(":*", "*") // PostgreSQL prefix syntax to FTS5 prefix syntax
        .replace('&', " ")
        .replace('|', " OR ")
        .replace('!', " NOT ")
        .replace("<->", " ")
        // Remove any remaining angle bracket operators like <2>
        .chars()
        .filter(|c| *c != '<' && *c != '>')
        .collect::<String>()
        // Clean up multiple spaces
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Check if a function is to_tsvector.
fn is_to_tsvector(func: &Function) -> bool {
    postgres_catalog_function_name(&func.name).is_some_and(|name| name == "to_tsvector")
}

/// Check if a function is to_tsquery or plainto_tsquery or phraseto_tsquery.
fn is_to_tsquery(func: &Function) -> bool {
    postgres_catalog_function_name(&func.name).is_some_and(|name| {
        matches!(name.as_str(), "to_tsquery" | "plainto_tsquery" | "phraseto_tsquery")
    })
}

/// Translate a full-text search expression (to_tsvector @@ to_tsquery) to FTS5
/// MATCH. Returns `pk IN (SELECT rowid FROM table_fts WHERE table_fts MATCH
/// 'query')` for a key that is the FTS5 rowid, and `(key, ...) IN (SELECT key,
/// ... FROM keys WHERE rowid IN (...))` through the keys table otherwise.
fn translate_fts_expression<DB: sql_traits::traits::DatabaseLike>(
    tsvector_func: &Function,
    tsquery_func: &Function,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    _emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let unresolved_table = || {
        crate::errors::Error::forward_refusal(
            "Could not determine table name from to_tsvector expression. \
                 Ensure the columns referenced exist in a table with a GIN/GiST index."
                .to_string(),
        )
    };
    let references =
        extract_column_references_from_function(tsvector_func).ok_or_else(&unresolved_table)?;
    if references.is_empty() {
        return Err(unresolved_table());
    }
    let columns = references
        .iter()
        .filter_map(referenced_column_name)
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let mut table: Option<&<DB as DatabaseLike>::Table> = None;
    for reference in &references {
        let mut resolved = None;
        for definition in options.column_definitions(reference, None) {
            match definition.map_err(|_| unresolved_table())? {
                Some(ColumnDefinition::Base { table, .. }) => {
                    resolved = Some(table);
                    break;
                }
                Some(_) => return Err(unresolved_table()),
                None => {}
            }
        }
        let resolved = resolved.ok_or_else(&unresolved_table)?;
        if table.is_some_and(|table| table.table_name() != resolved.table_name()) {
            return Err(unresolved_table());
        }
        table = Some(resolved);
    }
    let table = table.ok_or_else(unresolved_table)?;
    let table_name = table.table_name().to_string();

    // Gate the rewrite on the column having a declared GIN / GiST
    // `to_tsvector(...)` index in the same translation unit. Without
    // this guard, querying a column with no FTS5 index emitted a
    // SELECT against a non-existent `<table>_fts` vtable that
    // runtime-errored with "no such table".
    let missing_index = !columns.iter().any(|col| options.has_fts_index(&table_name, col));
    if missing_index {
        let cols_joined = columns.join(", ");
        return Err(crate::errors::Error::forward_refusal(format!(
            "FTS5 index over column(s) `{cols_joined}` in table `{table_name}` is not declared. \
             Add `CREATE INDEX <name> ON {table_name} USING GIN (to_tsvector('<lang>', \
             {first_col}))` to the schema to enable the `@@ to_tsquery(...)` rewrite.",
            first_col = columns.first().map_or("<col>", String::as_str),
        )));
    }

    let key = FtsKey::of(table, schema, &table_name)?;

    // Get the search query from tsquery
    let query_str = extract_query_from_tsquery(tsquery_func).ok_or_else(|| {
        crate::errors::Error::forward_refusal(
            "Could not extract search query from to_tsquery expression. \
             Only string literal arguments are supported (e.g., to_tsquery('search term')). \
             Parameterized queries like to_tsquery($1) are not yet supported."
                .to_string(),
        )
    })?;

    // Translate tsquery syntax to FTS5 syntax
    let fts5_query = translate_tsquery_to_fts5(&query_str);
    let fts_name = fts_table_name(&table_name);

    let key_reference = |column: &str| {
        match &references[0] {
            Expr::CompoundIdentifier(parts) => {
                let mut parts = parts.clone();
                if let Some(last) = parts.last_mut() {
                    *last = quoted_ident(column);
                }
                Expr::CompoundIdentifier(parts)
            }
            _ => Expr::Identifier(quoted_ident(column)),
        }
    };
    let matching = single_expr_query(
        Expr::Identifier(Ident::new("rowid")),
        from_relation(plain_table_factor(ObjectName(vec![ObjectNamePart::Identifier(
            Ident::new(fts_name.clone()),
        )]))),
        Some(Expr::BinaryOp {
            left: Box::new(Expr::Identifier(Ident::new(fts_name))),
            op: BinaryOperator::Match,
            right: Box::new(Expr::Value(ValueWithSpan {
                value: Value::SingleQuotedString(fts5_query),
                span: sqlparser::tokenizer::Span::empty(),
            })),
        }),
    );
    Ok(key.matched_by(key_reference, matching))
}

/// Translate PostgreSQL EXTRACT(field FROM expr) to SQLite
/// CAST(strftime(format, expr) AS INTEGER).
///
/// PostgreSQL's EXTRACT returns a numeric value, while SQLite's strftime
/// returns a string. We wrap the strftime call in CAST to maintain numeric
/// semantics.
fn translate_extract<DB: sql_traits::traits::DatabaseLike>(
    field: &DateTimeField,
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if crate::impls::expression_type::is_interval_typed(expr, schema, options) {
        return Err(crate::errors::Error::forward_refusal(
            "extract over an interval cannot be translated: reading a field out of an interval \
             is a value read the replica does not translate. Read the stored text in the \
             application."
                .to_string(),
        ));
    }
    let unit = extract_field_of(field).ok_or_else(|| {
        crate::errors::Error::forward_refusal(format!(
            "EXTRACT({field} FROM ...): PostgreSQL answers `unit \"{field}\" not recognized`"
        ))
    })?;
    // The offset fields answer the instant's UTC offset, not a wall clock.
    if reads_offset(unit) {
        let operation = format!("extract({unit} from {expr})");
        return crate::impls::zone_clock::zoned_offset_of(
            unit, expr, &operation, schema, options, emit,
        );
    }
    // `extract(epoch from (a - b))` asks for the seconds in a difference
    // PostgreSQL answers as an interval, which erases the interval before it
    // needs a value of its own.
    if unit == ExtractField::Epoch
        && let Some(result) = epoch_of_temporal_difference(expr, schema, options, emit)
    {
        return result;
    }
    let operation = format!("extract({field} from {expr})");
    crate::impls::zone_clock::zoned_date_part(unit, expr, &operation, schema, options, emit)
}
/// True when `expr` is an array: an `ARRAY[...]` literal, or a column declared
/// with an array type.
///
/// Under the JSON array representation an array column is TEXT holding a JSON
/// array, so nothing about the value distinguishes it from a string and the
/// declared type is the only evidence there is.
#[cfg_attr(feature = "std", recursive::recursive)]
fn is_array_expression<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    match expr {
        Expr::Array(_) => Ok(true),
        Expr::Nested(inner) => is_array_expression(inner, schema, options),
        _ => {
            declared_type_matches(
                expr,
                schema,
                options,
                crate::impls::expression_type::is_array_type_name,
            )
        }
    }
}

/// False only for a literal, which is the one thing known not to be NULL
/// without running the query.
fn can_be_null(expr: &Expr) -> bool {
    !matches!(expr, Expr::Value(ValueWithSpan { value, .. }) if !matches!(value, Value::Null))
}

/// Translate a cast to boolean, which SQLite has no type for.
///
/// `CAST('true' AS INTEGER)` is 0, so mapping the target to INTEGER, right for
/// a column declaration, turns every spelling PostgreSQL accepts into false.
///
/// The accepted set is every unambiguous prefix of `true`, `false`, `yes`,
/// `no`, `on`, and `off`, plus `1` and `0`, case insensitive and trimmed. `of`
/// is in it, `o` is not, since it could be either `on` or `off`.
fn translate_boolean_cast<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(text) = single_quoted_literal(expr) {
        let spelling = text.trim().to_ascii_lowercase();
        if TRUE_SPELLINGS.contains(&spelling.as_str()) {
            return Ok(number_literal("1"));
        }
        if FALSE_SPELLINGS.contains(&spelling.as_str()) {
            return Ok(number_literal("0"));
        }
        return Err(crate::errors::Error::forward_refusal(format!(
            "invalid input syntax for type boolean: \"{text}\". PostgreSQL accepts true, false, \
             yes, no, on, off, 1, 0, and any unambiguous prefix of those words."
        )));
    }

    if answers_boolean(expr) {
        return expr.translate_with_warnings(schema, options, emit);
    }
    Ok(boolean_from_text(expr.translate_with_warnings(schema, options, emit)?))
}

/// Whether `expr` answers a boolean by construction, alone, as the one column
/// of a scalar subquery or as a `coalesce` of such values, which SQLite
/// answers as 1, 0 or `NULL` already, so the cast has nothing left to read.
fn answers_boolean(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => answers_boolean(inner),
        Expr::Subquery(query) => {
            matches!(
                query.body.as_ref(),
                SetExpr::Select(select) if matches!(
                    select.projection.as_slice(),
                    [SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }]
                        if answers_boolean(expr)
                )
            )
        }
        Expr::Function(call)
            if matches!(
                call.name.0.as_slice(),
                [ObjectNamePart::Identifier(name)]
                    if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("coalesce")
            ) =>
        {
            matches!(
                &call.args,
                sqlparser::ast::FunctionArguments::List(list) if !list.args.is_empty()
                    && list.args.iter().all(|argument| {
                        crate::impls::shared_helpers::function_arg_expr(argument)
                            .is_some_and(answers_boolean)
                    })
            )
        }
        _ => boolean_by_construction(expr),
    }
}

/// The spellings PostgreSQL reads as true.
const TRUE_SPELLINGS: [&str; 9] = ["t", "tr", "tru", "true", "y", "ye", "yes", "on", "1"];
/// The spellings PostgreSQL reads as false.
const FALSE_SPELLINGS: [&str; 10] =
    ["f", "fa", "fal", "fals", "false", "n", "no", "of", "off", "0"];

/// The boolean PostgreSQL reads from the translated `value`, as 1 or 0, and
/// an error for any other text, as `boolin` raises.
pub(crate) fn boolean_from_text(value: Expr) -> Expr {
    let value = nested(value);
    let normalized = simple_function_expr("lower", vec![trim_postgres_blanks(value.clone())], None);

    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![
            // Without this the NULL falls through every IN, which answers NULL
            // rather than true, and lands on the error branch.
            CaseWhen {
                condition: is_null(value.clone()),
                result: Expr::Value(Value::Null.with_empty_span()),
            },
            // A number is not read as text: PostgreSQL takes any nonzero
            // integer as true, where the text set would refuse 5.
            CaseWhen {
                condition: string_set_membership(
                    simple_function_expr("typeof", vec![value.clone()], None),
                    &["integer", "real"],
                ),
                result: Expr::BinaryOp {
                    left: Box::new(value.clone()),
                    op: BinaryOperator::NotEq,
                    right: Box::new(number_literal("0")),
                },
            },
            CaseWhen {
                condition: string_set_membership(normalized.clone(), &TRUE_SPELLINGS),
                result: number_literal("1"),
            },
            CaseWhen {
                condition: string_set_membership(normalized, &FALSE_SPELLINGS),
                result: number_literal("0"),
            },
        ],
        // SQLite has no way to raise from an expression, so this borrows one:
        // a JSON path that cannot parse. The message it prints carries
        // PostgreSQL's own wording and the offending value, behind a `bad JSON
        // path:` prefix. Answering NULL instead would be the silent wrongness
        // this whole rewrite exists to remove.
        else_result: Some(Box::new(simple_function_expr(
            "json_extract",
            vec![
                string_literal("{}"),
                Expr::BinaryOp {
                    left: Box::new(string_literal("invalid input syntax for type boolean: ")),
                    op: BinaryOperator::StringConcat,
                    right: Box::new(value),
                },
            ],
            None,
        ))),
    }
}

/// The word PostgreSQL renders a boolean literal as, when `expr` is one.
#[cfg_attr(feature = "std", recursive::recursive)]
fn boolean_literal_word(expr: &Expr) -> Option<&'static str> {
    match expr {
        Expr::Nested(inner) => boolean_literal_word(inner),
        Expr::Value(ValueWithSpan { value: Value::Boolean(value), .. }) => {
            Some(if *value { "true" } else { "false" })
        }
        _ => None,
    }
}

/// True when `expr` is boolean, either by construction or by the declared type
/// of the column it names.
///
/// SQLite has no boolean type, so a translated boolean is the integer 1 or 0
/// and nothing downstream can tell it from a count. Anything this does not
/// recognise is left alone, which keeps a value that merely happens to be 1
/// from being rendered as a word.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn is_boolean_expression<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    Ok(match expr {
        Expr::Nested(inner) => is_boolean_expression(inner, schema, options)?,
        Expr::Cast { data_type, .. } => {
            TypeKind::of(crate::impls::type_kind::written_type(data_type, schema).as_ref(), schema)
                == TypeKind::Boolean
        }
        _ if boolean_by_construction(expr) => true,
        _ => {
            declared_type_matches(expr, schema, options, |declared| {
                matches!(declared.to_ascii_lowercase().as_str(), "boolean" | "bool")
            })?
        }
    })
}

/// Renders a boolean operand the way PostgreSQL renders one as text.
///
/// PostgreSQL writes the words, so `CAST(TRUE AS TEXT)` is `'true'` and
/// `'x' || TRUE` is `'xtrue'`, while the translated integer gave `'1'` and
/// `'x1'`. A literal folds straight to its word. Anything else becomes a CASE
/// with no ELSE, so a NULL boolean stays NULL rather than reading as false.
///
/// The condition is the value's own truthiness rather than a comparison
/// against 1, because a translated boolean column is a bare `INTEGER` with no
/// CHECK and can hold any integer. Measured on 3.46.0: over 1, 0, NULL and 5
/// this answers true, false, NULL and true, matching PostgreSQL's truthiness,
/// where `CASE x WHEN 1 ... WHEN 0 ...` answers NULL for the 5.
pub(crate) fn render_boolean_as_text<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(word) = boolean_literal_word(expr) {
        return Ok(string_literal(word));
    }
    Ok(boolean_text(expr.translate_with_warnings(schema, options, emit)?))
}

/// The text PostgreSQL renders the translated boolean `value` as, the CASE
/// [`render_boolean_as_text`] describes.
pub(crate) fn boolean_text(value: Expr) -> Expr {
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions: vec![
            CaseWhen { condition: value.clone(), result: string_literal("true") },
            CaseWhen { condition: not_predicate(value), result: string_literal("false") },
        ],
        else_result: None,
    }
}

/// Builds `expr IN ('a', 'b', ...)`.
fn string_set_membership(expr: Expr, values: &[&str]) -> Expr {
    Expr::In {
        expr: Box::new(expr),
        target: InTarget::List(values.iter().map(|value| string_literal(value)).collect()),
        negated: false,
        global: false,
    }
}

/// Which way [`translate_integral_rounding`] moves a value that truncation
/// does not already answer correctly.
#[derive(Clone, Copy)]
enum RoundingDirection {
    /// `FLOOR`, toward negative infinity.
    Down,
    /// `CEIL`, toward positive infinity.
    Up,
}

/// Translates `FLOOR(x)` or `CEIL(x)` for both NUMERIC columns and plain reals.
///
/// For NUMERIC columns (minor-unit integers at scale s), the formula is:
/// `floor = (x - (x % f + f) % f) / f` where `f = 10^s`.
/// `ceil  = -((-x - ((-x) % f + f) % f) / f)`
/// The column reference appears twice; it is stable within a row.
///
/// For plain reals, the existing `CASE WHEN` form applies.
fn translate_integral_rounding<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    direction: RoundingDirection,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(scale) = scale_of(expr, schema, options).filter(|s| *s > 0) {
        let factor = 10_u64.pow(scale);
        let x = expr.translate_with_warnings(schema, options, emit)?;
        return Ok(numeric_floor_or_ceil(x, factor, direction));
    }

    let (truncation_is_exact, adjustment) = match direction {
        RoundingDirection::Down => (BinaryOperator::GtEq, BinaryOperator::Minus),
        RoundingDirection::Up => (BinaryOperator::LtEq, BinaryOperator::Plus),
    };

    let translated_expr = expr.translate_with_warnings(schema, options, emit)?;
    let cast_to_int = Expr::Cast {
        expr: Box::new(translated_expr.clone()),
        data_type: DataType::Integer(None),
        format: None,
        kind: CastKind::Cast,
    };

    let already_correct = Expr::BinaryOp {
        left: Box::new(Expr::BinaryOp {
            left: Box::new(translated_expr.clone()),
            op: truncation_is_exact,
            right: Box::new(integer_literal(0)),
        }),
        op: BinaryOperator::Or,
        right: Box::new(Expr::BinaryOp {
            left: Box::new(translated_expr),
            op: BinaryOperator::Eq,
            right: Box::new(cast_to_int.clone()),
        }),
    };

    let adjusted = Expr::BinaryOp {
        left: Box::new(cast_to_int.clone()),
        op: adjustment,
        right: Box::new(integer_literal(1)),
    };

    Ok(case_when(already_correct, cast_to_int, Some(adjusted)))
}

/// Floor or ceil of a NUMERIC column stored as minor-unit integer at `factor =
/// 10^scale`.
fn numeric_floor_or_ceil(x: Expr, factor: u64, direction: RoundingDirection) -> Expr {
    let flit = || number_literal(&factor.to_string());
    // floor(x) = (x - (x % f + f) % f) / f
    let floor = |x: Expr, x2: Expr| {
        Expr::BinaryOp {
            left: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
                left: Box::new(x),
                op: BinaryOperator::Minus,
                right: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
                        left: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
                            left: Box::new(x2),
                            op: BinaryOperator::Modulo,
                            right: Box::new(flit()),
                        }))),
                        op: BinaryOperator::Plus,
                        right: Box::new(flit()),
                    }))),
                    op: BinaryOperator::Modulo,
                    right: Box::new(flit()),
                }))),
            }))),
            op: BinaryOperator::Divide,
            right: Box::new(flit()),
        }
    };
    match direction {
        RoundingDirection::Down => floor(x.clone(), x),
        RoundingDirection::Up => {
            // ceil(x) = -floor(-x)
            let neg = |e: Expr| Expr::UnaryOp { op: UnaryOperator::Minus, expr: Box::new(e) };
            let neg_x = neg(x.clone());
            let neg_x2 = neg(x);
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr: Box::new(Expr::Nested(Box::new(floor(neg_x, neg_x2)))),
            }
        }
    }
}

/// Translates an operand of a text-typed expression.
fn translate_text_operand<DB: sql_traits::traits::DatabaseLike>(
    expression: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let translated = expression.translate_with_warnings(schema, options, emit)?;
    Ok(if crate::impls::character::is_character(expression, schema, options)? {
        crate::impls::character::text(translated)
    } else {
        translated
    })
}

/// Translates `POSITION` to `INSTR`.
fn translate_position<DB: sql_traits::traits::DatabaseLike>(
    substr_expr: &Expr,
    in_expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let translated_substr = translate_text_operand(substr_expr, schema, options, emit)?;
    let translated_in = translate_text_operand(in_expr, schema, options, emit)?;

    // Build: INSTR(str, substr) - note the reversed argument order
    Ok(simple_function_expr("INSTR", vec![translated_in, translated_substr], None))
}

/// Translate a TRIM expression to SQLite.
///
/// PostgreSQL supports `TRIM(LEADING 'x' FROM str)`, `TRIM(TRAILING 'x' FROM
/// str)`, and `TRIM(BOTH 'x' FROM str)`.  SQLite has no such syntax. The
/// equivalents are `LTRIM(str, 'x')`, `RTRIM(str, 'x')`, and `TRIM(str,
/// 'x')` respectively.
///
/// When no `trim_what` character is given the directional variants still map
/// to `LTRIM(str)` / `RTRIM(str)` / `TRIM(str)` (SQLite's built-ins trim
/// whitespace when called with one argument).
///
/// Plain `TRIM(str)` with no direction or character passes through unchanged.
fn translate_trim<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    trim_where: Option<sqlparser::ast::TrimWhereField>,
    trim_what: Option<&Expr>,
    trim_characters: Option<&[Expr]>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    use sqlparser::ast::TrimWhereField;

    let func_name = match trim_where {
        Some(TrimWhereField::Leading) => Some("LTRIM"),
        Some(TrimWhereField::Trailing) => Some("RTRIM"),
        Some(TrimWhereField::Both) => Some("TRIM"),
        None if trim_what.is_some() => Some("TRIM"),
        None => None,
    };

    if let Some(name) = func_name {
        let translated_expr = translate_text_operand(expr, schema, options, emit)?;
        let char_arg = match trim_what {
            Some(expression) => Some(translate_text_operand(expression, schema, options, emit)?),
            // trim_characters is the pg-dialect "TRIM(LEADING FROM str USING
            // chars)" form; treat the first character expression as the trim
            // set when present.
            None => {
                trim_characters
                    .and_then(|characters| characters.first())
                    .map(|expression| translate_text_operand(expression, schema, options, emit))
                    .transpose()?
            }
        };

        let args = if let Some(char_expr) = char_arg {
            vec![translated_expr, char_expr]
        } else {
            vec![translated_expr]
        };

        return Ok(simple_function_expr(name, args, None));
    }

    // Plain TRIM(str) or TRIM(str, chars) - pass through with translated parts.
    Ok(Expr::Trim {
        expr: Box::new(translate_text_operand(expr, schema, options, emit)?),
        trim_where,
        trim_what: None,
        trim_characters: trim_characters
            .map(|characters| {
                characters
                    .iter()
                    .map(|expression| translate_text_operand(expression, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?,
    })
}

/// Translate `SUBSTRING(s FROM start [FOR len])` to SQLite `SUBSTR`.
///
/// PostgreSQL numbers characters from one and treats a position below one as
/// simply absent, while `FOR len` still counts from the requested start. SQLite
/// instead reads a negative start as an offset from the end of the string, so
/// the start is clamped to one and the length is reduced by however much was
/// clipped off the front. `start` is read twice, which is only observable for a
/// volatile expression.
fn translate_substring<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    substring_from: Option<&Expr>,
    substring_for: Option<&Expr>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let (Some(from), Some(_)) = (substring_from, substring_for)
        && !is_replayable(from, options)
    {
        return Err(reject_duplicated_operand("SUBSTRING(... FROM ... FOR ...)", from));
    }
    // `SUBSTRING(s FROM 'pattern')` is PostgreSQL's regular-expression form,
    // answering the first match. Read as a position it answered the whole
    // string, since SQLite coerced the pattern to 0.
    if let Some(from) = substring_from
        && matches!(from, Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(_), .. }))
    {
        return Err(crate::errors::Error::forward_refusal(format!(
            "SUBSTRING({expr} FROM {from}) is the regular-expression form, which answers the \
             first match of the pattern, and SQLite has no regular-expression engine of its own: \
             it answers `no such function: REGEXP` unless the application registers one. Extract \
             the part with instr and substr, or register a regular-expression function and call \
             it directly."
        )));
    }
    // PostgreSQL answers `negative substring length not allowed`, where the
    // clamped length answered an empty string.
    if let Some(for_len) = substring_for
        && let Some(written) = crate::impls::function_helpers::integer_literal_value(for_len)
        && written < 0
    {
        return Err(crate::errors::Error::forward_refusal(format!(
            "SUBSTRING({expr} FOR {for_len}) asks for a negative length, which PostgreSQL \
             answers `negative substring length not allowed` for, so the replica must not answer \
             an empty string instead."
        )));
    }
    let translated = translate_text_operand(expr, schema, options, emit)?;
    let start = substring_from
        .map(|e| e.translate_with_warnings(schema, options, emit))
        .transpose()?
        .map(|s| simple_function_expr("max", vec![s.clone(), integer_literal(1)], None));
    let length = match (substring_from, substring_for) {
        (Some(from), Some(for_len)) => {
            let from = from.translate_with_warnings(schema, options, emit)?;
            let for_len = for_len.translate_with_warnings(schema, options, emit)?;
            // Characters before position one do not exist, so drop as many of
            // them from the requested length as the start was short by.
            let clipped = Expr::BinaryOp {
                left: Box::new(Expr::BinaryOp {
                    left: Box::new(for_len),
                    op: BinaryOperator::Plus,
                    right: Box::new(simple_function_expr(
                        "min",
                        vec![from, integer_literal(1)],
                        None,
                    )),
                }),
                op: BinaryOperator::Minus,
                right: Box::new(integer_literal(1)),
            };
            Some(simple_function_expr("max", vec![clipped, integer_literal(0)], None))
        }
        (None, Some(for_len)) => Some(for_len.translate_with_warnings(schema, options, emit)?),
        (_, None) => None,
    };

    // `SUBSTRING(s FOR n)` counts n characters from the start, and SQLite's
    // two-argument SUBSTR reads its second argument as a position, so the
    // length had landed where the start belongs: `substring('Tom' for 2)`
    // answered `om` rather than `To`.
    let start = match (start, substring_for) {
        (None, Some(_)) => Some(integer_literal(1)),
        (start, _) => start,
    };

    Ok(Expr::Substring {
        expr: Box::new(translated),
        substring_from: start.map(Box::new),
        substring_for: length.map(Box::new),
        special: true,   // Use SUBSTR(expr, start, len) syntax
        shorthand: true, // Use SUBSTR name
    })
}

/// Create a SQLite-compatible boolean literal expression.
fn boolean_literal(value: bool) -> Expr {
    Expr::Value(ValueWithSpan {
        value: Value::Boolean(value),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// One `."key"` step of a SQLite JSON path.
///
/// Every key is quoted, with its quotes and backslashes escaped, since SQLite
/// reads the quoted key as a JSON string and compares it with the decoded key.
/// Measured on SQLite 3.51, `json_extract('{"a\"b":1}', '$."a\"b"')` answers 1
/// and `json_extract('{"a\\b":6}', '$."a\\b"')` answers 6, where `$."a\b"`
/// reads `\b` as a backspace and matches nothing.
#[must_use]
pub(crate) fn sqlite_json_path_key(key: &str) -> String {
    format!(".\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The SQLite JSON path `$."key"`, which reads `key` and nothing else.
fn sqlite_json_key_path(key: &str) -> Expr {
    string_literal(&format!("${}", sqlite_json_path_key(key)))
}

/// [`sqlite_json_key_path`] for a key computed when the statement runs,
/// escaped as [`sqlite_json_path_key`] escapes a literal one.
fn computed_sqlite_json_key_path(key: Expr) -> Expr {
    let escaped = simple_function_expr(
        "replace",
        vec![
            simple_function_expr(
                "replace",
                vec![key, string_literal("\\"), string_literal("\\\\")],
                None,
            ),
            string_literal("\""),
            string_literal("\\\""),
        ],
        None,
    );
    let concat = |left, right| {
        Expr::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::StringConcat,
            right: Box::new(right),
        }
    };
    // SQLite's arrows bind tighter than `||`, so the path is parenthesised.
    Expr::Nested(Box::new(concat(concat(string_literal("$.\""), escaped), string_literal("\""))))
}

/// The right operand of `->` or `->>` as the SQLite path of the object key
/// it names, or `None` when it is an index or its type is left open.
///
/// PostgreSQL reads a text operand as a key and nothing else. SQLite reads a
/// bare text operand as a path when it starts with `$` and finds no key that
/// is empty or carries a quote, measured on 3.51, so a key is written as the
/// path `$."key"`. A text literal, a bound parameter and an untyped `NULL`
/// are text there, as PostgreSQL resolves them for these operators.
///
/// # Errors
///
/// Propagates the translation of a computed key.
fn arrow_key_path<DB: sql_traits::traits::DatabaseLike>(
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, crate::errors::Error> {
    const TEXTUAL: [&str; 8] =
        ["text", "varchar", "character varying", "char", "character", "bpchar", "citext", "name"];

    if let Expr::Value(ValueWithSpan { value, .. }) = right
        && let Some(key) = crate::impls::function_helpers::string_literal_text(value)
    {
        return Ok(Some(sqlite_json_key_path(key)));
    }
    let names_key = crate::impls::shared_helpers::is_bound_parameter(right)
        || crate::impls::expression_type::type_name(right, schema, options)?.is_some_and(|name| {
            let base = name.split('(').next().unwrap_or_default().trim().to_ascii_lowercase();
            base == crate::impls::expression_type::UNKNOWN || TEXTUAL.contains(&base.as_str())
        });
    if !names_key {
        return Ok(None);
    }
    Ok(Some(computed_sqlite_json_key_path(right.translate_with_warnings(schema, options, emit)?)))
}

/// The refusal a numeric path element earns.
///
/// PostgreSQL reads it as an array index over an array and as a key name over
/// an object, deciding from the value at run time, while a SQLite JSON path
/// has to choose: `$[1]` or `$."1"`. Answering either silently is what
/// `'[1,2,3]'::jsonb #- '{1}'` did, returning the document unchanged.
pub(crate) fn numeric_json_path_element(construct: &str, element: &str) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "{construct} cannot translate the path element {element}: PostgreSQL reads a number as an \
         array index over an array and as a key name over an object, deciding from the value when \
         the statement runs, and a SQLite JSON path has to choose between $[{element}] and \
         $.\"{element}\" when the statement is translated. Write the index form against a value \
         known to be an array, as json_remove(doc, '$[{element}]') or json_extract(doc, \
         '$[{element}]'), or name a key that is not a number."
    ))
}

/// Convert a SQLite JSON path `$.a."b.c"` to a PostgreSQL text-array path
/// `{a,"b.c"}`, or `None` where [`sqlite_json_path_keys`] reads no keys.
pub(crate) fn sqlite_json_path_to_pg_text_path(s: &str) -> Option<String> {
    let keys = sqlite_json_path_keys(s)?.into_iter().map(|key| Some(PgValue::Text(key)));
    Some(PgArray::new(keys.collect()).to_string())
}

/// The object keys a SQLite JSON path `$.a."b.c"` steps through, `a` and
/// `b.c`.
///
/// SQLite reads a quoted label as a JSON string and a bare one up to the next
/// `.` or `[`. Returns `None` for an array step, the bare `$`, and a label it
/// cannot read.
pub(crate) fn sqlite_json_path_keys(s: &str) -> Option<Vec<String>> {
    let mut rest = s.strip_prefix('$')?;
    let mut keys = Vec::new();
    while let Some(label) = rest.strip_prefix('.') {
        let (key, after) = if let Some(quoted) = label.strip_prefix('"') {
            json_string_label(quoted)?
        } else {
            let end = label.find(['.', '[']).unwrap_or(label.len());
            if end == 0 {
                return None;
            }
            (label[..end].to_string(), &label[end..])
        };
        keys.push(key);
        rest = after;
    }
    (rest.is_empty() && !keys.is_empty()).then_some(keys)
}

/// The JSON string a quoted path label holds, decoded, and the path after its
/// closing quote. `quoted` starts after the opening quote.
fn json_string_label(quoted: &str) -> Option<(String, &str)> {
    let mut key = String::new();
    let mut chars = quoted.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => return Some((key, &quoted[index + 1..])),
            '\\' => {
                key.push(match chars.next()?.1 {
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let hex: String =
                            (0..4).map(|_| chars.next().map(|(_, c)| c)).collect::<Option<_>>()?;
                        char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                    }
                    escaped @ ('"' | '\\' | '/') => escaped,
                    _ => return None,
                });
            }
            other => key.push(other),
        }
    }
    None
}

/// Extract a slice of string key literals from an `ARRAY[...]` expression.
///
/// Returns `None` when the expression is not an array literal or when any
/// element is not a single-quoted string literal. The keys are extracted
/// before array translation so the original string values are available.
fn extract_string_array_keys(expr: &Expr) -> Option<Vec<&str>> {
    let Expr::Array(Array { elem, .. }) = expr else {
        return None;
    };
    elem.iter().map(single_quoted_literal).collect()
}

/// Whether `expr` is a string literal the statement does not type, in any of
/// the spellings a side beside an interval may carry, through parentheses.
fn is_string_literal_spelling(expr: &Expr) -> bool {
    match expr {
        Expr::Value(ValueWithSpan { value, .. }) => {
            matches!(
                value,
                Value::SingleQuotedString(_)
                    | Value::NationalStringLiteral(_)
                    | Value::EscapedStringLiteral(_)
                    | Value::UnicodeStringLiteral(_)
                    | Value::DollarQuotedString(_)
            )
        }
        Expr::Nested(inner) => is_string_literal_spelling(inner),
        _ => false,
    }
}

/// Scales NUMERIC literals/parameters and converts UUID/vector values before
/// forwarding `IS [NOT] DISTINCT FROM` to SQLite. Beside an interval the
/// comparison runs on the keys, with the same operand rules as the
/// comparison operators.
///
/// # Errors
///
/// Propagates the refusal a side its `interval =` operator has no form for
/// answers.
fn translate_distinct_comparison<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    is_not_distinct: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    use crate::impls::{expression_type::is_interval_typed, interval::keys};
    if let Some((left, right)) = character_comparison_operands(left, right, schema, options, emit)?
    {
        return Ok(if is_not_distinct {
            null_safe_eq(left, right)
        } else {
            null_safe_neq(left, right)
        });
    }
    if is_interval_typed(left, schema, options) || is_interval_typed(right, schema, options) {
        let left_key = keys::operand_key(
            left,
            "=",
            right,
            keys::BareLiterals::AsInterval,
            schema,
            options,
            emit,
        );
        let right_key = keys::operand_key(
            right,
            "=",
            left,
            keys::BareLiterals::AsInterval,
            schema,
            options,
            emit,
        );
        return match (left_key, right_key) {
            (Ok(left_key), Ok(right_key)) => {
                Ok(if is_not_distinct {
                    null_safe_eq(left_key, right_key)
                } else {
                    null_safe_neq(left_key, right_key)
                })
            }
            // The left side's refusal spells its own types in source order.
            (Err(left_error), _) => Err(left_error),
            (Ok(_), Err(right_error)) if is_string_literal_spelling(right) => Err(right_error),
            (Ok(_), _) => {
                Err(crate::errors::Error::forward_refusal(format!(
                    "operator does not exist: {} = {}.",
                    keys::message_type_name_of(left, schema, options),
                    keys::message_type_name_of(right, schema, options),
                )))
            }
        };
    }
    let scales = (scale_of(left, schema, options), scale_of(right, schema, options));
    if let Some((left_aligned, right_aligned)) =
        align_minor_units(left, right, scales, schema, options, emit)?
    {
        return Ok(if is_not_distinct {
            null_safe_eq(left_aligned, right_aligned)
        } else {
            null_safe_neq(left_aligned, right_aligned)
        });
    }

    let (l, r) = if let Some(scale) = scales.0.filter(|scale| *scale > 0) {
        let l = left.translate_with_warnings(schema, options, emit)?;
        let r = right.translate_with_warnings(schema, options, emit)?;
        let r = if let Some(scaled) = scale_decimal_literal(right, scale)? {
            scaled
        } else if is_bound_parameter(&r) {
            scale_parameter(r, scale)
        } else {
            r
        };
        (l, r)
    } else if let Some(scale) = scales.1.filter(|scale| *scale > 0) {
        let l = left.translate_with_warnings(schema, options, emit)?;
        let l = if let Some(scaled) = scale_decimal_literal(left, scale)? {
            scaled
        } else if is_bound_parameter(&l) {
            scale_parameter(l, scale)
        } else {
            l
        };
        let r = right.translate_with_warnings(schema, options, emit)?;
        (l, r)
    } else {
        let tl = left.translate_with_warnings(schema, options, emit)?;
        let tr = right.translate_with_warnings(schema, options, emit)?;
        let tl = convert_beside_column_expr(right, tl, left, schema, options)?;
        let tr = convert_beside_column_expr(left, tr, right, schema, options)?;
        (tl, tr)
    };
    Ok(if is_not_distinct { null_safe_eq(l, r) } else { null_safe_neq(l, r) })
}

/// One element of a PostgreSQL path, after quoting is gone.
pub(crate) enum JsonPathElement {
    /// Integer-shaped, so PostgreSQL reads it by the runtime shape of the
    /// value at that depth: an index when it is an array, a key otherwise.
    /// `index` is the converted number and `verbatim` the element text, which
    /// differ for a spelling like `01`.
    Numeric { index: i64, verbatim: String },
    /// A key and nothing else.
    Key(String),
}

/// A PostgreSQL `text[]` path, its elements in row-major order, `None`
/// standing for a NULL element.
pub(crate) struct TextArrayPath {
    elements: Vec<Option<JsonPathElement>>,
    /// More than one dimension, which only `#>` and `#>>` read, flat.
    nested: bool,
}

/// Reads a PostgreSQL `text[]` literal as `array_in` reads it, `None` for one
/// it refuses.
fn parse_text_array_path(literal: &str) -> Option<TextArrayPath> {
    let array = PgArray::parse(literal, BuiltinType::Text).ok()?;
    let elements = array
        .elements()
        .iter()
        .map(|element| element.as_ref().map(|value| classify_path_text(value.to_string())))
        .collect();
    Some(TextArrayPath { elements, nested: array.dims().len() > 1 })
}

/// The path a `'{a,b}'` or `ARRAY['a','b']` names, `None` when it is neither
/// or malformed.
pub(crate) fn text_array_path_elements(path: &Expr) -> Option<TextArrayPath> {
    match path {
        Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(literal), .. }) => {
            parse_text_array_path(literal)
        }
        Expr::Array(Array { elem, .. }) => {
            let elements = elem
                .iter()
                .map(|element| {
                    match element {
                        Expr::Value(ValueWithSpan { value: Value::Null, .. }) => Some(None),
                        other => {
                            single_quoted_literal(other)
                                .map(|text| Some(classify_path_text(text.to_owned())))
                        }
                    }
                })
                .collect::<Option<_>>()?;
            Some(TextArrayPath { elements, nested: false })
        }
        _ => None,
    }
}

/// The keys `path` names for `construct`, which writes at that path and so
/// cannot read a numeric element both ways as `#>` does.
///
/// # Errors
///
/// Refuses a path of nested levels and a NULL element, which PostgreSQL
/// refuses, and a numeric element, which PostgreSQL reads as an index or a key
/// by the value it meets.
pub(crate) fn json_update_keys(
    construct: &str,
    path: TextArrayPath,
) -> Result<Vec<String>, crate::errors::Error> {
    if path.nested {
        return Err(crate::errors::Error::forward_refusal(format!(
            "{construct} cannot take a path of nested levels, as PostgreSQL refuses it with \
             `wrong number of array subscripts`."
        )));
    }
    (1..)
        .zip(path.elements)
        .map(|(position, element)| {
            match element {
                None => {
                    Err(crate::errors::Error::forward_refusal(format!(
                        "{construct} cannot take a NULL path element, as PostgreSQL refuses it \
                         with `path element at position {position} is null`."
                    )))
                }
                Some(JsonPathElement::Numeric { verbatim, .. }) => {
                    Err(numeric_json_path_element(construct, &verbatim))
                }
                Some(JsonPathElement::Key(key)) => Ok(key),
            }
        })
        .collect()
}

/// `write` over `document` and the SQLite path naming `keys`, failing and
/// declining where PostgreSQL's path writes do.
///
/// PostgreSQL raises `scalar_error` when the document is a scalar, the empty
/// path included, and refuses a key that meets an array, while a key that
/// meets a scalar or nothing leaves the document as it was, measured on 18.7.
/// SQLite's writers raise nothing and create the objects a path is missing,
/// so each failing shape is a `CASE` branch raising PostgreSQL's message, and
/// a missing parent of the last key answers the document, as does the empty
/// path, which `write` never sees. `document` is named once per branch, so the
/// caller checks that it replays.
pub(crate) fn guarded_json_write(
    document: &Expr,
    keys: &[String],
    scalar_error: &str,
    write: impl FnOnce(Expr, String) -> Expr,
) -> Expr {
    let mut conditions = vec![CaseWhen {
        condition: Expr::In {
            expr: Box::new(simple_function_expr("json_type", vec![document.clone()], None)),
            target: InTarget::List(vec![string_literal("object"), string_literal("array")]),
            negated: true,
            global: false,
        },
        result: raised_error(scalar_error),
    }];
    let mut path = String::from("$");
    let mut parent_length = path.len();
    for (position, key) in (1..).zip(keys) {
        conditions.push(CaseWhen {
            condition: Expr::BinaryOp {
                left: Box::new(simple_function_expr(
                    "json_type",
                    vec![document.clone(), string_literal(&path)],
                    None,
                )),
                op: BinaryOperator::Eq,
                right: Box::new(string_literal("array")),
            },
            result: raised_error(&format!(
                "path element at position {position} is not an integer: \"{key}\""
            )),
        });
        parent_length = path.len();
        path.push_str(&sqlite_json_path_key(key));
    }
    if keys.len() > 1 {
        conditions.push(CaseWhen {
            condition: is_null(simple_function_expr(
                "json_type",
                vec![document.clone(), string_literal(&path[..parent_length])],
                None,
            )),
            result: document.clone(),
        });
    }
    let written = if keys.is_empty() { document.clone() } else { write(document.clone(), path) };
    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: None,
        conditions,
        else_result: Some(Box::new(written)),
    }
}

/// An expression that aborts the statement with `message` when SQLite
/// evaluates it.
///
/// SQLite has no `RAISE` outside a trigger, but `json_extract` fails the
/// statement on a path that does not start with `$`, quoting the path as
/// `bad JSON path: '<message>'`. A `CASE` evaluates only the branch it takes,
/// so the error fires only for the rows PostgreSQL refuses.
pub(crate) fn raised_error(message: &str) -> Expr {
    simple_function_expr("json_extract", vec![string_literal("{}"), string_literal(message)], None)
}

/// Whether an element is integer-shaped, which decides the emitted form.
/// PostgreSQL reads the index with `strtol`, which skips leading whitespace,
/// so `' 1'` indexes an array and names the key ` 1` in an object, measured on
/// 18.7.
fn classify_path_text(text: String) -> JsonPathElement {
    match text.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b').parse::<i64>() {
        Ok(index) => JsonPathElement::Numeric { index, verbatim: text },
        Err(_) => JsonPathElement::Key(text),
    }
}

/// PostgreSQL's `#>` and `#>>`, read into SQLite's `->` chains by
/// [`json_path_chain`], with `#>>` handing the value to the registered text
/// function, as `->>` does.
///
/// The empty path is the document itself: the operand for `#>`, and the text
/// function over the operand for `#>>`. A path with a NULL element answers
/// NULL, as PostgreSQL 18.7 does whatever the document holds.
fn translate_json_path_operator<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    text_form: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let operator = if text_form { "#>>" } else { "#>" };
    let Some(literal) = single_quoted_literal(right) else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "`{operator}` needs its path as a literal. PostgreSQL accepts a computed one, and \
             the path decides which keys are read, so it cannot be rewritten without its value."
        )));
    };
    let Some(TextArrayPath { elements, .. }) = parse_text_array_path(literal) else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "`{literal}` is not a path literal `{operator}` can read: PostgreSQL takes a text \
             array like '{{a,b}}', with a double-quoted element for a key containing a comma, \
             a brace or a quote."
        )));
    };
    let Some(elements) = elements.into_iter().collect::<Option<Vec<_>>>() else {
        // The document is still translated, so a reference PostgreSQL would
        // refuse is refused here too.
        left.translate_with_warnings(schema, options, emit)?;
        return Ok(Expr::Value(Value::Null.with_empty_span()));
    };
    let value = if elements.is_empty() {
        left.translate_with_warnings(schema, options, emit)?
    } else {
        json_path_chain(operator, left, elements, schema, options, emit)?
    };
    if text_form {
        return crate::impls::jsonb::extracted_text(value, options, &format_args!("`{operator}`"));
    }
    Ok(value)
}

/// PostgreSQL's `json_extract_path` and `jsonb_extract_path`, which are `#>`
/// with the path written as arguments, so `jsonb_extract_path(d, 'a', 'b')`
/// answers the chain `d #> '{a,b}'` does, and their `_text` forms, which
/// answer the text `#>>` does when `text_form` is set.
///
/// An argument is the element's text as written, so `'null'` is a key where
/// an array literal reads a NULL element.
///
/// # Errors
///
/// As [`json_path_chain`], and refuses the `_text` forms when
/// `with_jsonb_functions` names no functions.
pub(crate) fn translate_json_extract_path<DB: sql_traits::traits::DatabaseLike>(
    function: &str,
    document: &Expr,
    elements: &[&str],
    text_form: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let elements =
        elements.iter().map(|element| classify_path_text((*element).to_owned())).collect();
    let value = json_path_chain(function, document, elements, schema, options, emit)?;
    if text_form {
        return crate::impls::jsonb::extracted_text(value, options, &format_args!("`{function}`"));
    }
    Ok(value)
}

/// `document` read along the non-empty `elements` as a chain of SQLite `->`
/// arrows.
///
/// A key is written as the path `$."key"`, since SQLite reads a bare label
/// starting with `$` as a path and finds no key that is empty or carries a
/// quote, measured on 3.51.
///
/// A numeric element is the one place a single arrow cannot be faithful.
/// PostgreSQL decides by the runtime value. `'{"0":"x"}'::jsonb #> '{0}'`
/// answers the key and `'[1,2]'::jsonb #> '{0}'` the index, both measured.
/// SQLite's integer arrow indexes arrays only and its string arrow reads keys
/// only, each answering NULL on the other shape, so
/// `COALESCE(x -> 0, x -> '$."0"')` reproduces the decision. Whichever arm
/// matches the shape answers and the other is NULL, and the arms cannot
/// disagree, because an arrow on the wrong shape never answers at all.
///
/// # Errors
///
/// Refuses a numeric element over a document that cannot be read twice.
fn json_path_chain<DB: sql_traits::traits::DatabaseLike>(
    construct: &str,
    document: &Expr,
    elements: Vec<JsonPathElement>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let has_numeric_step = elements.iter().any(|e| matches!(e, JsonPathElement::Numeric { .. }));
    if has_numeric_step && !is_replayable(document, options) {
        return Err(reject_duplicated_operand(construct, document));
    }

    let hop = |value: Expr, key: Expr| {
        Expr::BinaryOp { left: Box::new(value), op: BinaryOperator::Arrow, right: Box::new(key) }
    };
    let mut value = document.translate_with_warnings(schema, options, emit)?;
    for element in elements {
        value = match element {
            JsonPathElement::Key(name) => hop(value, sqlite_json_key_path(&name)),
            JsonPathElement::Numeric { index, verbatim } => {
                simple_function_expr(
                    "COALESCE",
                    vec![
                        hop(value.clone(), integer_literal(index)),
                        hop(value, sqlite_json_key_path(&verbatim)),
                    ],
                    None,
                )
            }
        };
    }
    Ok(value)
}

/// Translate PostgreSQL OVERLAY(str PLACING repl FROM pos [FOR len]) to
/// SQLite substr/concatenation operations.
fn translate_overlay<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    overlay_what: &Expr,
    overlay_from: &Expr,
    overlay_for: Option<&Expr>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if !is_replayable(expr, options) {
        return Err(reject_duplicated_operand("OVERLAY(... PLACING ... FROM ...)", expr));
    }
    // PostgreSQL answers `negative substring length not allowed` for a start
    // below one, because the prefix it takes is `substring(s from 1 for
    // start - 1)`. The replica had answered a string with the replacement
    // glued to the front.
    if let Some(written) = crate::impls::function_helpers::integer_literal_value(overlay_from)
        && written < 1
    {
        return Err(crate::errors::Error::forward_refusal(format!(
            "OVERLAY({expr} PLACING {overlay_what} FROM {overlay_from}) starts before the first \
             character, which PostgreSQL answers `negative substring length not allowed` for, \
             since the prefix it takes is one character shorter than the start. Count from one."
        )));
    }
    let translated_expr = translate_text_operand(expr, schema, options, emit)?;
    let translated_overlay_what = translate_text_operand(overlay_what, schema, options, emit)?;
    let translated_overlay_from = overlay_from.translate_with_warnings(schema, options, emit)?;

    let replacement_len = if let Some(overlay_for) = overlay_for {
        overlay_for.translate_with_warnings(schema, options, emit)?
    } else {
        simple_function_expr("length", vec![translated_overlay_what.clone()], None)
    };

    let prefix = simple_function_expr(
        "substr",
        vec![
            translated_expr.clone(),
            integer_literal(1),
            Expr::BinaryOp {
                left: Box::new(translated_overlay_from.clone()),
                op: BinaryOperator::Minus,
                right: Box::new(integer_literal(1)),
            },
        ],
        None,
    );

    let suffix = simple_function_expr(
        "substr",
        vec![
            translated_expr,
            Expr::BinaryOp {
                left: Box::new(translated_overlay_from),
                op: BinaryOperator::Plus,
                right: Box::new(replacement_len),
            },
        ],
        None,
    );

    Ok(Expr::BinaryOp {
        left: Box::new(Expr::BinaryOp {
            left: Box::new(prefix),
            op: BinaryOperator::StringConcat,
            right: Box::new(translated_overlay_what),
        }),
        op: BinaryOperator::StringConcat,
        right: Box::new(suffix),
    })
}

/// Return true when value is a SQLite-supported fixed UTC offset (`+HH:MM`,
/// `-HH:MM`).
#[cfg(all(test, feature = "std"))]
fn is_sqlite_fixed_offset(value: &str) -> bool {
    crate::impls::timezone::is_fixed_utc_offset(value)
}

/// Normalize PostgreSQL AT TIME ZONE literal names to SQLite datetime
/// modifiers.
fn normalize_at_time_zone_modifier(value: &str) -> Option<String> {
    normalize_timezone_modifier_for_sqlite(value)
}

/// `CAST(x AS NUMERIC(p,s))`, which moves `x` onto the scaled-integer
/// representation rather than truncating it into a bare INTEGER.
fn translate_numeric_cast<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    target_scale: u32,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let translated = expr.translate_with_warnings(schema, options, emit)?;

    if let Some(source_scale) = scale_of(expr, schema, options) {
        return Ok(rescale_minor_units(translated, source_scale, target_scale));
    }

    // An operand that is not already minor units, an integer column or a
    // literal, is at scale 0 by definition, so it only needs multiplying up.
    // Anything whose scale cannot be resolved would be shifted by a guess.
    if is_integral_expression(expr, schema, options)? {
        return Ok(rescale_minor_units(translated, 0, target_scale));
    }
    Err(crate::errors::Error::forward_refusal(format!(
        "CAST({expr} AS NUMERIC) needs the operand's scale, since a NUMERIC column is emitted as \
     an INTEGER of minor units and the cast has to know how far to move the point. The type \
     of `{expr}` cannot be resolved here. Cast it to a declared NUMERIC first."
    )))
}

/// Translate PostgreSQL `expr AT TIME ZONE '...'` to the SQLite text that
/// keeps the fraction PostgreSQL prints.
///
/// The two PostgreSQL operations share this syntax and shift opposite ways: a
/// naive timestamp moves toward UTC, an aware one away from it. Over
/// `2023-01-15 12:00:00` with `'+05:30'` PostgreSQL answers 17:30 and 06:30.
///
/// The naive side ADDS because PostgreSQL reads a bare `'+05:30'` string as a
/// POSIX zone, whose sign is the opposite of the ISO one. `AT TIME ZONE
/// INTERVAL '05:30'` goes the other way and is not accepted here.
///
/// An aware operand's result is local timestamp text and a naive operand's
/// is canonical `timestamptz` text, and the fraction is read from the operand's
/// text, where a date function's `subsec` reading would cap it at three digits.
fn translate_at_time_zone<DB: sql_traits::traits::DatabaseLike>(
    timestamp: &Expr,
    time_zone: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let modifier = single_quoted_literal(time_zone)
        .and_then(normalize_at_time_zone_modifier)
        .ok_or_else(|| {
            crate::errors::Error::forward_refusal(
                "AT TIME ZONE supports only literal UTC or fixed offsets (+HH:MM/-HH:MM) in \
                 SQLite translation."
                    .to_string(),
            )
        })?;
    if modifier == "localtime" {
        return Err(crate::errors::Error::forward_refusal(format!(
            "`{timestamp} AT TIME ZONE {time_zone}` reads the zone the PostgreSQL server's \
             operating system runs in, which neither the request nor the replica knows. Name \
             the zone, as `AT TIME ZONE 'Europe/Rome'`."
        )));
    }
    // SQLite's `utc` modifier reads a value as local time, so UTC takes the
    // operand's own text form.
    if modifier == "utc" || modifier == "+00:00" || modifier == "-00:00" {
        let awareness = timestamp_awareness(timestamp, schema, options).ok().flatten();
        if matches!(awareness, Some(TimestampAwareness::Naive | TimestampAwareness::Aware)) {
            require_replayable(timestamp, options)?;
        }
        let translated = timestamp.translate_with_warnings(schema, options, emit)?;
        return crate::impls::temporal_infinity::guard(
            "AT TIME ZONE",
            timestamp,
            translated,
            crate::impls::temporal_infinity::InfiniteAnswer::Same,
            schema,
            options,
            |translated| {
                Ok(match awareness {
                    Some(TimestampAwareness::Naive) => canonical_timestamptz_text(translated, None),
                    Some(TimestampAwareness::Aware) => local_timestamp_text(translated, None),
                    None if is_offset_less_timestamp_call(&translated) => {
                        local_timestamp_text(translated, None)
                    }
                    None => simple_function_expr("datetime", vec![translated], None),
                })
            },
        );
    }

    let aware_shift = flipped_shifting_offset(&modifier)
        .expect("every modifier left is a fixed offset that shifts");
    let naive_shift = modifier;

    let awareness = timestamp_awareness(timestamp, schema, options)?.ok_or_else(|| {
        crate::errors::Error::forward_refusal(format!(
            "AT TIME ZONE shifts a bare timestamp and a timestamptz in opposite directions, and \
             `{timestamp}` is not known to be either, so either choice would be wrong half the \
             time. Cast the operand, as `{timestamp}::timestamptz`, to say which it is."
        ))
    })?;
    require_replayable(timestamp, options)?;
    let translated = timestamp.translate_with_warnings(schema, options, emit)?;
    // Either infinity is the same infinity in every zone.
    crate::impls::temporal_infinity::guard(
        "AT TIME ZONE",
        timestamp,
        translated,
        crate::impls::temporal_infinity::InfiniteAnswer::Same,
        schema,
        options,
        |translated| {
            Ok(match awareness {
                // A bare timestamp is read as local to the zone, so the result
                // is the zone's instant in canonical `timestamptz` text.
                TimestampAwareness::Naive => {
                    canonical_timestamptz_text(translated, Some(&naive_shift))
                }
                // A timestamptz is already an instant, so the result is the
                // zone's wall clock as local timestamp text.
                TimestampAwareness::Aware => local_timestamp_text(translated, Some(&aware_shift)),
            })
        },
    )
}

/// Refuses an `AT TIME ZONE` whose operand the slicing form would read twice.
fn require_replayable<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    if crate::impls::replay::is_replayable(operand, options) {
        Ok(())
    } else {
        Err(crate::impls::replay::reject_duplicated_operand("AT TIME ZONE", operand))
    }
}

/// The pgvector type sqlite-vec cannot store that `expr` evaluates to, read
/// through columns, scalar subqueries and nested expressions.
fn unstored_vector_operand<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<UnstoredVector>, crate::errors::Error> {
    if let Expr::Subquery(query) = expr {
        return query_output_find(
            query,
            schema,
            options,
            |column| UnstoredVector::declared(column.data_type(), schema),
            unstored_vector_operand,
        );
    }
    let declared = inspect_declared_in_scope(
        expr,
        schema,
        options,
        |column| UnstoredVector::declared(column.data_type(), schema),
        unstored_vector_operand,
    )?;
    if declared.is_some() {
        return Ok(declared);
    }
    let mut result = Ok(None);
    for_each_child_expr(expr, &mut |child| {
        if matches!(result, Ok(None)) {
            result = unstored_vector_operand(child, schema, options);
        }
    });
    result
}

/// Lowers a native vector distance, refusing an operand sqlite-vec cannot
/// store rather than reinterpreting its bytes.
fn translate_vector_distance_op<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    function_name: &str,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let unstored = match unstored_vector_operand(left, schema, options)? {
        Some(unstored) => Some(unstored),
        None => unstored_vector_operand(right, schema, options)?,
    };
    if let Some(unstored) = unstored {
        return Err(unstored.refusal());
    }
    let translated = [
        left.translate_with_warnings(schema, options, emit)?,
        right.translate_with_warnings(schema, options, emit)?,
    ];
    crate::impls::translator_impls::blob_operator::strict_vector_call(
        function_name,
        [left, right],
        translated,
        options,
    )
}

/// The elements of a quantifier operand that compares element-wise: an
/// `ARRAY[...]` literal or a parenthesized expression list. Both keep
/// PostgreSQL's three-valued logic exactly when folded, so they never need the
/// `json_each` path.
fn quantifier_elements(right: &Expr) -> Option<&[Expr]> {
    match right {
        Expr::Array(Array { elem, .. }) => Some(elem),
        Expr::Tuple(exprs) => Some(exprs),
        _ => None,
    }
}

/// The right side of an interval quantifier comparison with a cast to an
/// interval array peeled, and whether that cast types the elements.
fn interval_array_cast<'e, DB: sql_traits::traits::DatabaseLike>(
    right: &'e Expr,
    schema: &DB,
) -> (&'e Expr, bool) {
    let Expr::Cast { expr, data_type, .. } = right else {
        return (right, false);
    };
    if crate::impls::interval::is_interval_array_data_type(data_type, schema) {
        return (expr.as_ref(), true);
    }
    (right, false)
}

/// The elements an interval quantifier comparison reads on its right side,
/// with the cast to an interval array that types them peeled, and how a
/// string literal the statement does not type is read among them.
fn interval_quantifier_elements<'e, DB: sql_traits::traits::DatabaseLike>(
    right: &'e Expr,
    schema: &DB,
) -> Option<(&'e [Expr], crate::impls::interval::keys::BareLiterals)> {
    let (inner, cast) = interval_array_cast(right, schema);
    let bare_literals = if cast {
        crate::impls::interval::keys::BareLiterals::AsInterval
    } else {
        crate::impls::interval::keys::BareLiterals::AsText
    };
    quantifier_elements(inner).map(|elements| (elements, bare_literals))
}

/// The argument list of a plain `string_to_array(...)` call. A duplicate
/// treatment is not what a membership test over a session setting spells, so
/// it is left to the refusal the bare function answers.
fn string_to_array_arguments(right: &Expr) -> Option<&[FunctionArg]> {
    let Expr::Function(function) = right else { return None };
    let arguments = plain_catalog_function_args(function, "string_to_array")?;
    if arguments.duplicate_treatment.is_some() {
        return None;
    }
    Some(&arguments.args)
}

/// One positional argument written as a bare expression.
fn unnamed_argument(argument: &FunctionArg) -> Option<&Expr> {
    match argument {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
        _ => None,
    }
}

/// The single character the membership rewrite splits on.
///
/// A delimiter spanning several characters can be spelled partly by the text
/// around it, and the search then finds a boundary the split never made, so
/// `string_to_array('~', '~~')` would report an empty element. PostgreSQL
/// also splits on a NULL delimiter one character at a time, and answers the
/// whole text as a single element for an empty one, so only a written single
/// character names the test the search measures.
fn membership_delimiter(delimiter: &Expr) -> Result<char, crate::errors::Error> {
    single_quoted_literal(delimiter).and_then(single_character).ok_or_else(|| {
        crate::errors::Error::forward_refusal(
            "A membership test over string_to_array() becomes an instr() search over the \
             delimited text, so the delimiter has to be written as a single-character string \
             literal. A longer delimiter can overlap the text around it, PostgreSQL splits on a \
             NULL delimiter one character at a time, and an empty delimiter answers the whole \
             text as a single element."
                .to_string(),
        )
    })
}

/// `x = ANY(string_to_array(a, d))`, and its `<> ALL` negation, as the
/// [`delimited_membership`] search.
///
/// A text operand that is a session setting has to be declared a set joined
/// by `d`, and is read by
/// [`delimited_set_membership`](session_variable::delimited_set_membership),
/// which also reads the element cast `string_to_array(a, d)::T[]` the
/// declared element type asks for.
///
/// `Ok(None)` when the operand is not a `string_to_array` call, which leaves
/// the call refused everywhere no membership test consumes it: the array
/// itself has no SQLite value to answer with.
fn translate_delimited_membership<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    negated: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, crate::errors::Error> {
    let Some((arguments, element_cast)) = string_to_array_call(right) else { return Ok(None) };
    let [text, delimiter] = arguments else {
        return Err(crate::errors::Error::forward_refusal(
            "Only the two-argument string_to_array(text, delimiter) has a membership test in \
             SQLite. The third argument turns every element equal to it into NULL, which \
             changes what the test answers."
                .to_string(),
        ));
    };
    let (Some(text), Some(delimiter)) = (unnamed_argument(text), unnamed_argument(delimiter))
    else {
        return Ok(None);
    };
    let split = match session_variable::setting_text(text) {
        Some((name, empty_is_null)) => {
            let written = single_quoted_literal(delimiter).ok_or_else(|| {
                crate::errors::Error::forward_refusal(
                    "A membership test over a session setting's string_to_array() splits on the \
                     delimiter the deployment declares, so it has to be written as a string \
                     literal."
                        .to_string(),
                )
            })?;
            Split::Setting { name, written, empty_is_null }
        }
        // A typed array over any other text is left to the refusal the cast
        // answers, since only a declared set says what its elements hold.
        None if element_cast.is_some() => return Ok(None),
        None => Split::Text(membership_delimiter(delimiter)?),
    };
    let derived = collation::comparison_collation(&[left, text], schema, options)?;
    if matches!(derived.rules.collation, Collation::Unknown | Collation::Absent) {
        return Err(collation::undetermined_collation(&"a membership test over string_to_array()"));
    }
    // The default and the byte collations decide `=` by identity, so a
    // collation that does not is a named one.
    if let (false, ColumnCollation::Named(named)) =
        (derived.rules.identity_equality, &derived.collation)
    {
        return Err(crate::errors::Error::forward_refusal(format!(
            "A membership test over string_to_array() becomes an instr() search, and SQLite's \
             instr() compares bytes whatever collation its operands carry, so an equality under \
             the nondeterministic collation {name} would answer differently from the search. \
             PostgreSQL carries that collation through the expressions built over the column, \
             so folding the operand does not drop it either. Compare under a deterministic \
             collation, or name one on the comparison with COLLATE.",
            name = named.name()
        )));
    }
    if !is_replayable(left, options) {
        return Err(reject_duplicated_operand("= ANY(string_to_array(...))", left));
    }
    if !is_replayable(text, options) {
        return Err(reject_duplicated_operand("= ANY(string_to_array(...))", text));
    }

    let translated_left = left.translate_with_warnings(schema, options, emit)?;
    match split {
        Split::Setting { name, written, empty_is_null } => {
            session_variable::delimited_set_membership(
                translated_left,
                &name,
                written,
                empty_is_null,
                element_cast,
                negated,
                schema,
                options,
            )
            .map(Some)
        }
        Split::Text(delimiter) => {
            let translated_text = text.translate_with_warnings(schema, options, emit)?;
            Ok(Some(delimited_membership(translated_left, translated_text, delimiter, negated)))
        }
    }
}

/// The arguments of `string_to_array(...)[::T[]]` and the element type `T`
/// of its cast, or `None` when `expr` is no plain `string_to_array` call.
fn string_to_array_call(expr: &Expr) -> Option<(&[FunctionArg], Option<&DataType>)> {
    let (call, element_cast) = match expr {
        Expr::Cast { expr, data_type: DataType::Array(element), format: None, .. } => {
            let ArrayElemTypeDef::SquareBracket(element, _) = element else { return None };
            (expr.as_ref(), Some(element.as_ref()))
        }
        _ => (expr, None),
    };
    Some((string_to_array_arguments(call)?, element_cast))
}

/// The rows `unnest(string_to_array(<setting>, '<delimiter>')[::T[]])` reads
/// where a table goes, each element in the column `column`, or `None` when
/// `array` splits no session setting with two arguments.
///
/// # Errors
///
/// Refuses a delimiter written as anything but a string literal, and the set
/// as [`delimited_set_rows`](session_variable::delimited_set_rows) refuses
/// it.
pub(crate) fn delimited_setting_rows<DB: sql_traits::traits::DatabaseLike>(
    array: &Expr,
    column: Ident,
    schema: &DB,
    options: &crate::options::Pg2SqliteOptions,
) -> Option<Result<Query, crate::errors::Error>> {
    let (arguments, element_cast) = string_to_array_call(array)?;
    let [text, delimiter] = arguments else { return None };
    let (name, _) = session_variable::setting_text(unnamed_argument(text)?)?;
    let Some(written) = single_quoted_literal(unnamed_argument(delimiter)?) else {
        return Some(Err(crate::errors::Error::forward_refusal(
            "unnest(string_to_array(...)) over a session setting splits on the delimiter the \
             deployment declares, so it has to be written as a string literal."
                .to_string(),
        )));
    };
    Some(session_variable::delimited_set_rows(
        &name,
        written,
        element_cast,
        column,
        schema,
        options,
    ))
}

/// What a membership test over `string_to_array` splits.
enum Split<'e> {
    /// A session setting, split on the delimiter written, an empty one read
    /// as NULL when `empty_is_null`, as `NULLIF(<setting>, '')` reads it.
    Setting { name: String, written: &'e str, empty_is_null: bool },
    /// Any other text, split on one character.
    Text(char),
}

/// The elements a quantified comparison reads on its right side, or the
/// refusal a right side that is a subquery or an array column answers, since
/// the comparison runs on the comparison key and the values keep their
/// stored text.
fn interval_quantifier_elements_or_refusal<'e, DB: sql_traits::traits::DatabaseLike>(
    right: &'e Expr,
    operators: &str,
    container: &str,
    schema: &DB,
) -> Result<(&'e [Expr], crate::impls::interval::keys::BareLiterals), crate::errors::Error> {
    let Some((elements, bare_literals)) = interval_quantifier_elements(right, schema) else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "{operators} over an interval with a subquery or an array column cannot be \
             translated: the comparison runs on the comparison key, and the right side's \
             values keep the stored text. Compare the columns against each other, or list the \
             values {container}."
        )));
    };
    Ok((elements, bare_literals))
}

/// `= ANY` or `<> ALL` with an interval left side: the array literal's
/// elements are keyed, a cast to an interval array is peeled and its
/// elements typed by it, and PostgreSQL's refusal is answered for the
/// elements the operator has no form for.
///
/// # Errors
///
/// Propagates the refusal an element its `interval {op}` operator has no form
/// for answers, and the refusal the right side is not an array literal.
fn interval_any_all<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    negated: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    use crate::impls::interval::keys;
    let operator = if negated { "<>" } else { "=" };
    let (elements, bare_literals) = interval_quantifier_elements_or_refusal(
        right,
        "= ANY and <> ALL",
        "in an IN list",
        schema,
    )?;
    let operand_key =
        keys::operand_key(left, operator, left, bare_literals, schema, options, emit)?;
    let key = |element: &Expr| {
        keys::operand_key(element, operator, left, bare_literals, schema, options, emit)
    };
    let keys = elements.iter().map(key).collect::<Result<Vec<_>, crate::errors::Error>>()?;
    Ok(Expr::In {
        expr: Box::new(operand_key),
        target: InTarget::List(keys),
        negated,
        global: false,
    })
}

/// The ordered quantified comparison over an interval left side, `<op> ANY`
/// or `<op> ALL` in the forms the key does not own (`<> ANY`, `= ALL`, and
/// `< <= > >=`). The left side's key is compared to every element's key of
/// the array literal, and PostgreSQL's refusal is answered for a subquery or
/// an array column on the right.
///
/// # Errors
///
/// Propagates the refusal an element its `interval {op}` operator has no form
/// for answers, and the refusal the right side is not an array literal.
fn interval_ordered_any_all<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    quantifier: Quantifier,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    use crate::impls::interval::keys;
    let operator =
        comparison_operator_display(op).expect("the caller settles the operator to a comparison");
    let (elements, bare_literals) = interval_quantifier_elements_or_refusal(
        right,
        &format!("{operator} ANY and {operator} ALL"),
        "in an array",
        schema,
    )?;
    let (fold_op, empty_value) = match quantifier {
        Quantifier::Any => (BinaryOperator::Or, false),
        Quantifier::All => (BinaryOperator::And, true),
    };
    let operand_key =
        keys::operand_key(left, operator, left, bare_literals, schema, options, emit)?;
    let predicates = elements
        .iter()
        .map(|element| {
            let element_key =
                keys::operand_key(element, operator, left, bare_literals, schema, options, emit)?;
            Ok(Expr::BinaryOp {
                left: Box::new(operand_key.clone()),
                op: op.clone(),
                right: Box::new(element_key),
            })
        })
        .collect::<Result<Vec<_>, crate::errors::Error>>()?;
    Ok(fold_predicates(predicates, &fold_op, empty_value))
}

/// Translate the equality forms `x = ANY(...)` and `x <> ALL(...)` into
/// `IN` / `NOT IN`.
///
/// Supported operands:
/// - subquery: `x = ANY(SELECT ...)` -> `x IN (SELECT ...)`, and `x =
///   ANY(ARRAY(SELECT ...))` alike, see [`membership_subquery`]
/// - array literal: `x = ANY(ARRAY[...])` -> `x IN (...)`
/// - tuple: `x = ANY((...))` -> `x IN (...)`
/// - delimited text: `x = ANY(string_to_array(a, ','))` -> `instr(...)`
/// - array value: `x = ANY(tags)` -> `EXISTS (SELECT 1 FROM json_each(tags)
///   ...)`
fn translate_any_all_to_in<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    negated: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(membership) =
        translate_delimited_membership(left, right, negated, schema, options, emit)?
    {
        return Ok(membership);
    }
    let collected = match right {
        Expr::Subquery(query) => Some(query.as_ref()),
        _ => crate::impls::function_helpers::array_constructor_subquery(right),
    };
    if let Some(query) = collected
        && let Some(membership) = session_variable::json_set_membership(
            || left.translate_with_warnings(schema, options, emit),
            query,
            negated,
            schema,
            options,
        )?
    {
        return Ok(membership);
    }
    if let Some(membership) = membership_subquery(right, schema, options, emit)? {
        let translated_left = left.translate_with_warnings(schema, options, emit)?;
        let query = match membership {
            Membership::Helper(set) => set,
            Membership::Subquery(query) => {
                Box::new(query.translate_with_warnings(schema, options, emit)?)
            }
        };
        return Ok(Expr::In {
            expr: Box::new(translated_left),
            target: InTarget::Subquery(query),
            negated,
            global: false,
        });
    }
    // A declared SQL function answering an array is written as its body, so
    // the forms above read what the body builds, a string_to_array split
    // among them. A body reading relations is already SQLite, the array the
    // comparison below reads.
    let inlined = match right {
        Expr::Function(call) => super::sql_helper::inlined_call(call, schema, options, emit)?,
        _ => None,
    };
    let translated_right = match inlined {
        Some(super::sql_helper::Inlined::Postgres(inlined)) => {
            return translate_any_all_to_in(left, &inlined, negated, schema, options, emit);
        }
        Some(super::sql_helper::Inlined::Sqlite(translated)) => Some(translated),
        None => None,
    };
    if let Some(elements) = quantifier_elements(right)
        && translated_right.is_none()
    {
        let scale = scale_of(left, schema, options).filter(|s| *s > 0);
        let translated_left = left.translate_with_warnings(schema, options, emit)?;
        return Ok(Expr::In {
            expr: Box::new(translated_left),
            target: InTarget::List(
                elements
                    .iter()
                    .map(|e| scale_or_translate(e, scale, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            negated,
            global: false,
        });
    }

    if !is_replayable(left, options) {
        return Err(reject_duplicated_operand("= ANY(array column)", left));
    }
    let translated_left = left.translate_with_warnings(schema, options, emit)?;
    let (compare_op, quantifier) = if negated {
        (BinaryOperator::NotEq, Quantifier::All)
    } else {
        (BinaryOperator::Eq, Quantifier::Any)
    };
    let translated_right = match translated_right {
        Some(translated) => translated,
        None => right.translate_with_warnings(schema, options, emit)?,
    };
    translate_quantified_over_array(
        &translated_left,
        &compare_op,
        translated_right,
        quantifier,
        options,
    )
}

/// The rows `x = ANY(...)` and `x <> ALL(...)` compare `x` against.
enum Membership<'e> {
    /// The set a definer helper returns, already translated, see
    /// [`helper_membership`].
    Helper(Box<Query>),
    /// A subquery still to be translated.
    Subquery(&'e Query),
}

/// The subquery whose rows `x = ANY(...)` and `x <> ALL(...)` compare `x`
/// against, either the operand itself or the one `ARRAY(<subquery>)` collects.
///
/// Collecting the rows into an array changes nothing about which of them equal
/// `x` while each row is a scalar. Rows that are arrays stack into a
/// multi-dimensional array, whose scalar elements `= ANY` compares instead, so
/// the collected form translates only once the column is known not to be an
/// array. An unresolved column type is refused for the same reason, since
/// answering false where PostgreSQL answers true would go unnoticed. A definer
/// helper returns `SETOF` a scalar, so its set is never an array.
fn membership_subquery<'e, DB: sql_traits::traits::DatabaseLike>(
    right: &'e Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Membership<'e>>, crate::errors::Error> {
    let (query, collected) = match right {
        Expr::Subquery(query) => (query.as_ref(), false),
        _ => {
            match array_constructor_subquery(right) {
                Some(query) => (query, true),
                None => return Ok(None),
            }
        }
    };
    if let Some(set) = helper_membership(query, schema, options, emit)? {
        return Ok(Some(Membership::Helper(Box::new(set))));
    }
    if !collected {
        return Ok(Some(Membership::Subquery(query)));
    }
    let output = crate::impls::expression_type::query_output_type_name(query, schema, options)?;
    const UNNEST: &str = "unnest it in the subquery's FROM clause, \
                          `x = ANY (SELECT e FROM t, unnest(t.col) AS e)`";
    let (column, fix) = match output.as_deref() {
        Some(name) if !crate::impls::expression_type::is_array_type_name(name) => {
            return Ok(Some(Membership::Subquery(query)));
        }
        Some(name) => {
            (format!("is the array type {name}"), format!("To compare elements, {UNNEST}."))
        }
        None => {
            (
                "has a type this translation cannot resolve".to_owned(),
                format!("Cast the projected column to its type, or when it is an array, {UNNEST}."),
            )
        }
    };
    Err(crate::errors::Error::forward_refusal(format!(
        "ARRAY(subquery) under = ANY, <> ALL, <@ or @> translates as IN over the subquery only \
         when the subquery answers a non-array column, since PostgreSQL stacks array rows into one \
         multi-dimensional array and compares its elements, and this subquery's \
         column {column}. {fix}"
    )))
}

/// `haystack @> needle` written `ARRAY(<subquery>) @> ARRAY[e1, ..., en]`, as
/// `coalesce(e1 = ANY (haystack) AND ... AND en = ANY (haystack), false)`
/// since PostgreSQL answers false where an `= ANY` answers `NULL`, or `None`
/// when neither operand is `ARRAY(<subquery>)`.
fn collected_containment<DB: sql_traits::traits::DatabaseLike>(
    haystack: &Expr,
    needle: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, crate::errors::Error> {
    let collected = array_constructor_subquery(haystack).is_some();
    if !collected && array_constructor_subquery(needle).is_none() {
        return Ok(None);
    }
    let elements = match needle {
        Expr::Array(array) if collected => &array.elem,
        _ => {
            return Err(crate::errors::Error::forward_refusal(format!(
                "Containment in ARRAY(subquery) translates only for ARRAY[e1, e2] <@ \
                 ARRAY(subquery) and ARRAY(subquery) @> ARRAY[e1, e2], each element tested for \
                 membership in the subquery's rows, and the contained operand here is {needle}. \
                 Write the elements in a bare ARRAY[...] constructor, casting each element \
                 rather than the array, or test each one with e IN (subquery)."
            )));
        }
    };
    let mut memberships = Vec::with_capacity(elements.len());
    for element in elements {
        if is_array_expression(element, schema, options)? {
            return Err(crate::errors::Error::forward_refusal(format!(
                "Containment in ARRAY(subquery) tests each element of the contained ARRAY[...] \
                 for membership in the subquery's rows, and the element {element} is an array, \
                 whose scalar elements PostgreSQL compares instead. List the scalar elements, \
                 or unnest the array in a subquery."
            )));
        }
        memberships.push(translate_any_all_to_in(element, haystack, false, schema, options, emit)?);
    }
    Ok(Some(simple_function_expr(
        "coalesce",
        vec![fold_predicates(memberships, &BinaryOperator::And, true), boolean_literal(false)],
        None,
    )))
}

fn fold_predicates(predicates: Vec<Expr>, op: &BinaryOperator, empty_value: bool) -> Expr {
    let mut iter = predicates.into_iter();
    let Some(first) = iter.next() else {
        return boolean_literal(empty_value);
    };
    iter.fold(first, |acc, expr| {
        Expr::BinaryOp { left: Box::new(acc), op: op.clone(), right: Box::new(expr) }
    })
}

/// The names the quantifier lowering emits: the derived table wrapping the
/// subquery, and the projection alias the comparison references.
const QUANTIFIER_ALIAS: &str = "__pg2sqlite_quantifier";
const QUANTIFIER_ITEM_ALIAS: &str = "__pg2sqlite_item";

/// Names the quantifier subquery's output column `__pg2sqlite_item` inside
/// its projection.
///
/// This is the R105 shape: SQLite has no grammar for a column alias list on
/// a table alias, so `(SELECT id FROM t) q (item)` cannot be emitted, and
/// the alias has to ride the projection instead. A set operation's column
/// names come from its first operand, so the leftmost SELECT is the one to
/// rename. A subquery without a single expression projection (a wildcard, a
/// VALUES body) is refused naming the fix, where the old shape emitted SQL
/// SQLite cannot parse.
fn alias_quantifier_projection(query: &mut Query) -> Result<(), crate::errors::Error> {
    fn leftmost_select(set_expr: &mut SetExpr) -> Option<&mut sqlparser::ast::Select> {
        match set_expr {
            SetExpr::Select(select) => Some(select),
            SetExpr::SetOperation { left, .. } => leftmost_select(left),
            SetExpr::Query(inner) => leftmost_select(&mut inner.body),
            _ => None,
        }
    }

    let refusal = || {
        crate::errors::Error::forward_refusal(
            "ANY/ALL over this subquery cannot be translated: the rewrite names the compared \
         column inside the projection, so the subquery must project exactly one named \
         expression. Project the column explicitly, `SELECT col FROM ...`."
                .to_string(),
        )
    };

    let select = leftmost_select(&mut query.body).ok_or_else(refusal)?;
    let [item] = select.projection.as_mut_slice() else {
        // PostgreSQL itself refuses a quantifier subquery with more than one
        // column, so only the single-item shape reaches this rewrite.
        return Err(refusal());
    };
    match item {
        SelectItem::UnnamedExpr(expr) => {
            *item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: Ident::new(QUANTIFIER_ITEM_ALIAS),
            };
        }
        SelectItem::ExprWithAlias { alias, .. } => *alias = Ident::new(QUANTIFIER_ITEM_ALIAS),
        _ => return Err(refusal()),
    }
    Ok(())
}

/// `EXISTS`/`NOT EXISTS` over the quantifier subquery, aliased so the compared
/// item has a name the predicate can reference.
fn build_exists_over_subquery(
    translated_left: &Expr,
    compare_op: &BinaryOperator,
    mut translated_subquery: Query,
    negate_comparison: bool,
    negate_exists: bool,
) -> Result<Expr, crate::errors::Error> {
    alias_quantifier_projection(&mut translated_subquery)?;

    let derived_alias = Ident::new(QUANTIFIER_ALIAS);
    let item_ref =
        Expr::CompoundIdentifier(vec![derived_alias.clone(), Ident::new(QUANTIFIER_ITEM_ALIAS)]);
    let mut comparison = Expr::BinaryOp {
        left: Box::new(translated_left.clone()),
        op: compare_op.clone(),
        right: Box::new(item_ref),
    };
    if negate_comparison {
        comparison = not_predicate(comparison);
    }

    Ok(Expr::Exists {
        subquery: Box::new(single_expr_query(
            integer_literal(1),
            from_relation(TableFactor::Derived {
                lateral: false,
                subquery: Box::new(translated_subquery),
                alias: Some(TableAlias {
                    explicit: false,
                    name: derived_alias,
                    columns: Vec::new(),
                    at: None,
                }),
                sample: None,
            }),
            Some(comparison),
        )),
        negated: negate_exists,
    })
}

/// Translate a non-equality quantified comparison, `x <op> ANY(...)` or
/// `x <op> ALL(...)`.
///
/// An element-wise operand folds into an `OR` chain for `ANY` and an `AND`
/// chain for `ALL`, with the empty operand collapsing to the quantifier's
/// identity. A subquery becomes an `EXISTS`. Anything else is an array value
/// and goes through `json_each`.
fn translate_quantified_operation<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    compare_op: &BinaryOperator,
    right: &Expr,
    quantifier: Quantifier,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let translated_left = left.translate_with_warnings(schema, options, emit)?;
    let (fold_op, empty_value, negate) = match quantifier {
        Quantifier::Any => (BinaryOperator::Or, false, false),
        Quantifier::All => (BinaryOperator::And, true, true),
    };

    if let Expr::Subquery(q) = right {
        return build_exists_over_subquery(
            &translated_left,
            compare_op,
            q.translate_with_warnings(schema, options, emit)?,
            negate,
            negate,
        );
    }
    if let Some(elements) = quantifier_elements(right) {
        let predicates = elements
            .iter()
            .map(|expr| {
                Ok(Expr::BinaryOp {
                    left: Box::new(translated_left.clone()),
                    op: compare_op.clone(),
                    right: Box::new(expr.translate_with_warnings(schema, options, emit)?),
                })
            })
            .collect::<Result<Vec<_>, crate::errors::Error>>()?;
        return Ok(fold_predicates(predicates, &fold_op, empty_value));
    }

    translate_quantified_over_array(
        &translated_left,
        compare_op,
        right.translate_with_warnings(schema, options, emit)?,
        quantifier,
        options,
    )
}

/// Apply D1's arithmetic rules to an operation whose operands are held as
/// minor units.
///
/// Addition and subtraction need one scale, so the lesser side is multiplied
/// up. Multiplication needs none: the integer product is already at the sum of
/// the scales, matching `1.50 * 2.2500 = 3.375000`. It can still overflow, so
/// the result precision is checked where both operand types are known.
///
/// Division is refused: PostgreSQL picks a result scale from both operand
/// precisions, answering `NUMERIC(10,2) / integer` at scale 20, so any scale
/// chosen here would disagree by a different amount for every operand pair.
fn translate_numeric_arithmetic<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    (left_scale, right_scale): (u32, u32),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, crate::errors::Error> {
    let mut translated = |side: &Expr| side.translate_with_warnings(schema, options, emit);
    let combined = match op {
        BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Modulo => {
            let common = left_scale.max(right_scale);
            Expr::BinaryOp {
                left: Box::new(rescale_minor_units(translated(left)?, left_scale, common)),
                op: op.clone(),
                right: Box::new(rescale_minor_units(translated(right)?, right_scale, common)),
            }
        }
        BinaryOperator::Multiply => {
            let (left_precision, right_precision) = (
                declared_numeric_precision(left, schema, options)?,
                declared_numeric_precision(right, schema, options)?,
            );
            if let (Some(left_precision), Some(right_precision)) = (left_precision, right_precision)
                && left_precision + right_precision > MAX_NUMERIC_PRECISION
            {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "NUMERIC({left_precision},{left_scale}) * \
                             NUMERIC({right_precision},{right_scale}) needs \
                             {} digits, and a SQLite INTEGER holds at most {MAX_NUMERIC_PRECISION}. \
                             PostgreSQL gives a product the sum of the operand precisions, so the \
                             result would silently become a float. Narrow one of the operands.",
                    left_precision + right_precision
                )));
            }
            let result_scale = u64::from(left_scale) + u64::from(right_scale);
            if result_scale > MAX_NUMERIC_PRECISION {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "the numeric product needs minor-unit scale {result_scale}, beyond the \
                     {MAX_NUMERIC_PRECISION}-digit minor-unit representation limit."
                )));
            }
            checked_numeric_product(translated(left)?, translated(right)?, options)?
        }
        BinaryOperator::Divide => return Err(numeric_division_refusal(left, right)),
        _ => return Ok(None),
    };
    Ok(Some(combined))
}

/// The refusal a NUMERIC division answers, which PostgreSQL scales from both
/// operand precisions and SQLite can only truncate.
fn numeric_division_refusal(left: &Expr, right: &Expr) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "dividing NUMERIC values has no faithful SQLite form: PostgreSQL chooses the \
             result scale from both operand precisions, answering `{left} / {right}` at a \
             scale neither operand has, and SQLite's integer division truncates toward zero \
             on top of that. Write the scale you want, as CAST({left} AS NUMERIC(18,6)) / \
             ..., or do the division in the application."
    ))
}

/// Refuses `avg` over a `NUMERIC(p,s)` with `s` above 0. PostgreSQL picks the
/// result scale from the averaged values, 16 places for 1.00 and 2.00 and 12
/// for values near 12 million, so no fixed minor-unit scale matches it.
fn refuse_scaled_average<DB: sql_traits::traits::DatabaseLike>(
    function: &Function,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    let is_average = crate::impls::object_name::last_ident(&function.name)
        .is_some_and(|name| name.value.eq_ignore_ascii_case("avg"));
    if !is_average
        || !function_argument_exprs(&function.args).first().is_some_and(|argument| {
            scale_of(argument, schema, options).is_some_and(|scale| scale > 0)
        })
    {
        return Ok(());
    }
    Err(crate::errors::Error::forward_refusal(format!(
        "averaging NUMERIC values has no faithful SQLite form. PostgreSQL chooses the result \
         scale of `{function}` from the averaged values, and SQLite averages the stored minor \
         units as a float. Average a float, as avg(CAST(... AS DOUBLE PRECISION)), or do the \
         average in the application."
    )))
}

/// The values a division operand can take in SQLite, across every branch a
/// `CASE` or a call answering one of its arguments can select.
#[derive(Clone, Copy, Default)]
struct DivisionOperand {
    /// A value it can take is an integer.
    integer: bool,
    /// A value it can take is a `NUMERIC(p,s)` with `s` above 0, held as
    /// minor units.
    minor_units: bool,
}

impl DivisionOperand {
    /// The operand taking a value of either `self` or `other`.
    fn or(self, other: Self) -> Self {
        Self {
            integer: self.integer || other.integer,
            minor_units: self.minor_units || other.minor_units,
        }
    }
}

/// Reads `expr` as a division operand.
///
/// `avg` reads as a whole because SQLite answers it as a `REAL` whatever its
/// argument holds.
#[cfg_attr(feature = "std", recursive::recursive)]
fn division_operand<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> DivisionOperand {
    let branches = |selected: Vec<&Expr>| {
        selected.into_iter().fold(DivisionOperand::default(), |found, branch| {
            found.or(division_operand(branch, schema, options))
        })
    };
    match expr {
        Expr::Nested(inner)
        | Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, expr: inner } => {
            division_operand(inner, schema, options)
        }
        Expr::Case { conditions, else_result, .. } => {
            branches(
                conditions.iter().map(|when| &when.result).chain(else_result.as_deref()).collect(),
            )
        }
        Expr::Function(function)
            if is_scale_preserving_call(function)
                && !crate::impls::object_name::last_ident(&function.name)
                    .is_some_and(|name| name.value.eq_ignore_ascii_case("avg")) =>
        {
            branches(function_argument_exprs(&function.args))
        }
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Modulo,
            right,
        } => {
            let (left, right) =
                (division_operand(left, schema, options), division_operand(right, schema, options));
            DivisionOperand {
                integer: left.integer && right.integer,
                minor_units: left.minor_units || right.minor_units,
            }
        }
        _ => {
            match scale_of(expr, schema, options) {
                Some(0) => DivisionOperand { integer: true, minor_units: false },
                Some(_) => DivisionOperand { integer: false, minor_units: true },
                None => {
                    DivisionOperand {
                        integer: matches!(is_integral_expression(expr, schema, options), Ok(true)),
                        minor_units: false,
                    }
                }
            }
        }
    }
}

/// Whether PostgreSQL types `expr` as `numeric` or as a floating type, which
/// a division keeps the fraction of.
///
/// Arithmetic takes the fractional type of either operand. A reference this
/// cannot resolve answers false, as [`scale_of`] answers no scale, its
/// refusal raised where it is translated.
#[cfg_attr(feature = "std", recursive::recursive)]
fn keeps_the_fraction<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    match expr {
        Expr::Nested(inner)
        | Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, expr: inner }
            if signed_number(expr, false).is_none() =>
        {
            keeps_the_fraction(inner, schema, options)
        }
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Modulo,
            right,
        } => {
            keeps_the_fraction(left, schema, options) || keeps_the_fraction(right, schema, options)
        }
        _ => {
            crate::impls::expression_type::type_name(expr, schema, options)
                .ok()
                .flatten()
                .is_some_and(|name| {
                    let lowered = name.to_ascii_lowercase();
                    ["numeric", "decimal", "real", "double", "float"]
                        .iter()
                        .any(|fractional| lowered.starts_with(fractional))
                })
        }
    }
}

/// True when NUMERIC scale rules might apply to this binary operation.
///
/// Keeps a schema lookup out of every `AND`/`OR` in every predicate by
/// short-circuiting on the operator first, then on obviously non-numeric
/// literals (strings, booleans, NULLs).
fn numeric_rules_may_apply(op: &BinaryOperator, left: &Expr, right: &Expr) -> bool {
    if !matches!(
        op,
        BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Modulo
            | BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    ) {
        return false;
    }
    // A non-number Value is definitively not a minor-unit value.
    // Everything else—column refs, casts, functions, binary ops, subqueries—
    // might carry a NUMERIC scale, so the schema lookup decides.
    fn is_potential_numeric(expr: &Expr) -> bool {
        match expr {
            Expr::Value(ValueWithSpan { value: Value::Number(_, _), .. }) => true,
            Expr::Value(_) => false,
            Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => is_potential_numeric(inner),
            _ => true,
        }
    }
    is_potential_numeric(left) || is_potential_numeric(right)
}

/// `a @> b` (a contains b): every element of b must be in a.
///
/// Implemented as `NOT EXISTS (SELECT 1 FROM json_each(b) WHERE value NOT IN
/// (SELECT value FROM json_each(a)))`. An empty needle produces no rows so
/// NOT EXISTS is true, matching PostgreSQL's `{1,2} @> {}` = true.
/// Duplicates are ignored because IN membership is set-based.
fn array_containment(haystack: Expr, needle: Expr) -> Expr {
    let haystack_values = Box::new(single_expr_query(
        Expr::Identifier(Ident::new("value")),
        from_relation(table_function_factor("json_each", vec![haystack], None, false)),
        None,
    ));
    let not_in_haystack = Expr::In {
        expr: Box::new(Expr::Identifier(Ident::new("value"))),
        target: InTarget::Subquery(haystack_values),
        negated: true,
        global: false,
    };
    let inner = single_expr_query(
        integer_literal(1),
        from_relation(table_function_factor("json_each", vec![needle], None, false)),
        Some(not_in_haystack),
    );
    Expr::Exists { subquery: Box::new(inner), negated: true }
}

/// Extract the `Interval` node from a bare or parenthesised interval
/// expression.
fn extract_interval_expr(expr: &Expr) -> Option<&Interval> {
    match expr {
        Expr::Interval(i) => Some(i),
        Expr::Nested(inner) => {
            match inner.as_ref() {
                Expr::Interval(i) => Some(i),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Detect `scalar * INTERVAL` or `INTERVAL * scalar`. Returns (scalar_expr,
/// interval) when the pattern matches; the caller decides whether the scalar is
/// a constant.
fn scalar_times_interval(expr: &Expr) -> Option<(&Expr, &Interval)> {
    if let Expr::BinaryOp { left, op: BinaryOperator::Multiply, right } = expr {
        if let Some(i) = extract_interval_expr(right) {
            return Some((left, i));
        }
        if let Some(i) = extract_interval_expr(left) {
            return Some((right, i));
        }
    }
    None
}

/// Whether a literal beside a column of this type has to be examined before
/// the comparison is emitted.
///
/// A float column's literal may be a non-finite special SQLite cannot hold,
/// and a bit column's literal is either PostgreSQL's `B'...'`/`X'...'`
/// spelling or a digit string that has to be valid. Both are decided by
/// [`convert_value_for_column_type`](crate::impls::shared_helpers::convert_value_for_column_type).
/// Converts `value` to the storage type of `column_expr` (already translated).
fn convert_beside_column_expr<DB: sql_traits::traits::DatabaseLike>(
    column_expr: &Expr,
    value: Expr,
    source_value: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, crate::errors::Error> {
    use crate::impls::shared_helpers::convert_value_for_column_type;
    // Resolve the column's declared PostgreSQL type from scope, then delegate.
    // Errors mean the reference cannot be resolved (no refusal: not our
    // position).
    let data_type = declared_in_scope(
        column_expr,
        schema,
        options,
        |column| Some(column.data_type().spelled(schema).into_owned()),
        |_, _, _| Ok(None),
    )
    .ok()
    .flatten();
    match data_type {
        // A comparison widens the zoneless column to an instant rather than
        // narrowing the instant.
        Some(dt)
            if crate::impls::temporal_literals::temporal_literal_kind(&TypeKind::of(
                crate::impls::type_kind::written_type(&dt, schema).as_ref(),
                schema,
            ))
            .is_some_and(|kind| {
                !matches!(
                    kind,
                    crate::impls::temporal_literals::TemporalLiteralKind::Timestamp {
                        zoned: true,
                        ..
                    },
                )
            }) && crate::impls::datetime_helpers::is_canonical_timestamptz_call(&value) =>
        {
            Ok(value)
        }
        Some(dt) => {
            crate::impls::shared_helpers::temporal_precision_replay_refusal(
                source_value,
                crate::impls::type_kind::written_type(&dt, schema).as_ref(),
                schema,
                options,
            )?;
            convert_value_for_column_type(
                crate::impls::type_kind::written_type(&dt, schema).as_ref(),
                value,
                schema,
                options,
                Some(crate::impls::shared_helpers::ZoneSite { schema, options }),
            )
        }
        None => Ok(value),
    }
}

/// Brings two sides of a comparison onto one scale when at least one holds
/// minor units, or answers `None` when neither does.
///
/// A value with no scale of its own is a plain number, which PostgreSQL
/// promotes to the scaled type: `1.50 > 2` is false there, where the stored
/// `150 > 2` is true. A side that is not a number at all, text against a
/// scaled column say, is left for the ordinary translation and its own
/// resolution error.
fn align_minor_units<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    scales: (Option<u32>, Option<u32>),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<(Expr, Expr)>, crate::errors::Error> {
    let (left_scale, right_scale) = scales;
    let widest = left_scale.unwrap_or(0).max(right_scale.unwrap_or(0));
    if widest == 0 {
        return Ok(None);
    }

    let numeric_side = |expr: &Expr, scale: Option<u32>| -> Result<bool, crate::errors::Error> {
        Ok(scale.is_some() || is_integral_expression(expr, schema, options)?)
    };
    if !numeric_side(left, left_scale)? || !numeric_side(right, right_scale)? {
        return Ok(None);
    }
    if left_scale.unwrap_or(0) == widest && right_scale.unwrap_or(0) == widest {
        return Ok(None);
    }

    Ok(Some((
        rescale_minor_units(
            left.translate_with_warnings(schema, options, emit)?,
            left_scale.unwrap_or(0),
            widest,
        ),
        rescale_minor_units(
            right.translate_with_warnings(schema, options, emit)?,
            right_scale.unwrap_or(0),
            widest,
        ),
    )))
}

/// Rejects minor-unit products that SQLite promotes to floating point.
fn checked_numeric_product<DB: sql_traits::traits::DatabaseLike>(
    left: Expr,
    right: Expr,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, crate::errors::Error> {
    let product = Expr::BinaryOp {
        left: Box::new(left),
        op: BinaryOperator::Multiply,
        right: Box::new(right),
    };
    if !is_replayable(&product, options) {
        return Err(reject_duplicated_operand("NUMERIC multiplication", &product));
    }
    Ok(Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(simple_function_expr("typeof", vec![product.clone()], None))),
        conditions: vec![CaseWhen {
            condition: Expr::Value(Value::SingleQuotedString("real".to_string()).with_empty_span()),
            result: simple_function_expr("abs", vec![integer_literal(i64::MIN)], None),
        }],
        else_result: Some(Box::new(product)),
    })
}

/// Rescales numeric results with a checked expansion when their precision may
/// overflow.
pub(super) fn rescale_numeric_result<DB: sql_traits::traits::DatabaseLike>(
    source: &Expr,
    translated: Expr,
    (source_scale, target_scale): (u32, u32),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, crate::errors::Error> {
    if target_scale <= source_scale
        || declared_numeric_precision(source, schema, options)?.is_some_and(|precision| {
            precision + u64::from(target_scale - source_scale) <= MAX_NUMERIC_PRECISION
        })
    {
        return Ok(rescale_minor_units(translated, source_scale, target_scale));
    }
    checked_numeric_product(
        translated,
        integer_literal(10_i64.pow(target_scale - source_scale)),
        options,
    )
}

/// `scaled * plain`, where the plain side is a literal rather than another
/// scaled value.
///
/// PostgreSQL gives a product the sum of the operand scales, so the stored
/// minor units multiply directly: `1.50 * 2` is `3.00`, which is `150 * 2`.
/// A decimal literal moves onto its own scale first, `0.5` becoming `5` at
/// scale 1, so the product lands at scale 3 exactly as PostgreSQL's does.
/// A bound parameter is left to the caller's own arm, since its scale is not
/// known here.
fn multiply_by_plain_operand<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    scales: (Option<u32>, Option<u32>),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, crate::errors::Error> {
    let plain_side = |side: &Expr, scale: Option<u32>| -> Option<()> {
        scale.filter(|scale| *scale > 0).map_or(Some(()), |_| None).filter(|()| {
            matches!(
                side,
                Expr::Value(ValueWithSpan { value: Value::Number(_, _), .. })
                    | Expr::UnaryOp { .. }
            )
        })
    };
    let literal_at_own_scale = |side: &Expr| -> Result<Option<Expr>, crate::errors::Error> {
        let Some(places) = numeric_scale(side, schema, options)? else { return Ok(None) };
        crate::impls::shared_helpers::scale_decimal_literal(side, places)
    };
    if plain_side(right, scales.1).is_some()
        && let Some(scaled) = literal_at_own_scale(right)?
    {
        return checked_numeric_product(
            left.translate_with_warnings(schema, options, emit)?,
            scaled,
            options,
        )
        .map(Some);
    }
    if plain_side(left, scales.0).is_some()
        && let Some(scaled) = literal_at_own_scale(left)?
    {
        return checked_numeric_product(
            scaled,
            right.translate_with_warnings(schema, options, emit)?,
            options,
        )
        .map(Some);
    }
    Ok(None)
}

/// The text a PostgreSQL string literal stands for, when it is written in a
/// spelling SQLite does not read.
///
/// `None` leaves the value alone, which is every other value including an
/// ordinary single-quoted string. An escape string and a `U&'...'` unicode
/// string arrive from the parser with their escapes already resolved, so the
/// characters themselves are what SQLite is given, which is the only form it
/// reads: rendering `U&'A'` back made SQLite answer `no such column: U`.
pub(crate) fn postgres_string_literal_text(value: &Value) -> Option<String> {
    match value {
        Value::DollarQuotedString(quoted) => Some(quoted.value.clone()),
        Value::NationalStringLiteral(text)
        | Value::EscapedStringLiteral(text)
        | Value::UnicodeStringLiteral(text) => Some(text.clone()),
        _ => None,
    }
}

/// The JSON paths a `jsonb - x` removes.
///
/// PostgreSQL takes a string as a key name, an integer as an array index, and
/// a text array as a list of key names. Anything else is refused: the path
/// shape is decided while the statement is translated, and a column could
/// name either.
fn json_removal_paths(right: &Expr) -> Result<Vec<String>, crate::errors::Error> {
    match right {
        Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(key), .. }) => {
            Ok(vec![format!("${}", sqlite_json_path_key(key))])
        }
        Expr::Value(ValueWithSpan { value: Value::Number(digits, _), .. }) => {
            Ok(vec![format!("$[{digits}]")])
        }
        Expr::UnaryOp { op: UnaryOperator::Minus, expr }
            if matches!(
                expr.as_ref(),
                Expr::Value(ValueWithSpan { value: Value::Number(_, _), .. })
            ) =>
        {
            Err(crate::errors::Error::forward_refusal(
                "- over a JSON document with a negative index cannot be translated: PostgreSQL \
                 counts from the end of the array and a SQLite JSON path has no such form. Write \
                 the index from the start."
                    .to_string(),
            ))
        }
        Expr::Array(array) => {
            array
                .elem
                .iter()
                .map(|element| {
                    match element {
                        Expr::Value(ValueWithSpan {
                            value: Value::SingleQuotedString(key),
                            ..
                        }) => Ok(format!("${}", sqlite_json_path_key(key))),
                        other => Err(json_removal_not_a_literal(other)),
                    }
                })
                .collect()
        }
        other => Err(json_removal_not_a_literal(other)),
    }
}

/// The refusal a non-literal right operand of `jsonb - x` earns.
fn json_removal_not_a_literal(right: &Expr) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "- over a JSON document needs the key, the index or the list of keys as a literal, since \
         the path is written into the emitted json_remove call when the statement is translated \
         and {right} could name either a key or an index. Write the key out, or remove it in the \
         application."
    ))
}

/// `subject LIKE ANY (array)` over the JSON array representation.
///
/// Refused without the representation, as every other array operation is,
/// rather than emitting a `LIKE ANY (...)` SQLite answers `no such function:
/// ANY` for.
fn quantified_pattern_match<DB: sql_traits::traits::DatabaseLike>(
    subject: &Expr,
    pattern: &Expr,
    escape: Option<Box<Expr>>,
    negated: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if !is_json_array_representation(options) {
        return Err(representation_required("LIKE ANY over an array"));
    }
    let translated_subject = subject.translate_with_warnings(schema, options, emit)?;
    let elements = pattern.translate_with_warnings(schema, options, emit)?;
    Ok(crate::impls::translator_impls::array::pattern_matches_any_element(
        translated_subject,
        elements,
        escape,
        negated,
    ))
}

/// Refuses `LIKE ALL (array)`, which the parser hands over as a call to a
/// function named `ALL`.
///
/// `Expr::Like` carries one flag, for `ANY`, so the `ALL` quantifier arrives
/// as its pattern: `'a' LIKE ALL(ARRAY['a%'])` parses with the pattern
/// `ALL(ARRAY['a%'])`, which would be emitted as a call SQLite answers `no
/// such function: ALL` for. `ALL` is a reserved word, so nothing else wears
/// that shape.
fn reject_quantified_pattern_all(
    pattern: &Expr,
    operator: &str,
) -> Result<(), crate::errors::Error> {
    let Expr::Function(function) = pattern else { return Ok(()) };
    if !crate::impls::object_name::last_ident(&function.name)
        .is_some_and(|name| name.value.eq_ignore_ascii_case("all"))
    {
        return Ok(());
    }
    Err(crate::errors::Error::forward_refusal(format!(
        "{operator} ALL (...) cannot be translated: SQLite has no quantified comparison, and the \
         parser this crate reads with carries the ALL quantifier as a call to a function of that \
         name, so the emitted statement would answer `no such function: ALL`. Write the \
         conjunction out, as {operator} 'a%' AND {operator} 'b%'."
    )))
}

/// `datetime(target, modifier..., 'subsec')` with its trailing fractional zeros
/// trimmed.
fn shifted_datetime(target: Expr, modifiers: &[Expr]) -> Expr {
    let mut args = vec![target];
    args.extend(modifiers.iter().cloned());
    args.push(string_literal("subsec"));
    trim_trailing_zeros(simple_function_expr("datetime", args, None))
}

/// The time of day `target` answers after `clock`, wrapped at midnight, with
/// a `timetz` operand's offset kept in place. The zoned form, and a shift
/// whose sum can leave 64 bits, read `target` more than once, so the caller
/// refuses a non-replayable operand.
pub(crate) fn shifted_time_of_day(target: Expr, clock: &ClockShift, zoned: bool) -> Expr {
    if !zoned {
        return shifted_clock(target, clock);
    }
    // The offset is the trailing ±HH:MM, which the answer keeps as written.
    let local = simple_function_expr(
        "substr",
        vec![
            target.clone(),
            integer_literal(1),
            Expr::BinaryOp {
                left: Box::new(simple_function_expr("length", vec![target.clone()], None)),
                op: BinaryOperator::Minus,
                right: Box::new(integer_literal(6)),
            },
        ],
        None,
    );
    let moved = shifted_clock(local, clock);
    let offset = simple_function_expr("substr", vec![target, integer_literal(-6)], None);
    Expr::BinaryOp {
        left: Box::new(moved),
        op: BinaryOperator::StringConcat,
        right: Box::new(offset),
    }
}

/// The time of day `local` answers after `clock`, taking the wrapped
/// modifiers for a time of day past the clock's 64-bit threshold.
fn shifted_clock(local: Expr, clock: &ClockShift) -> Expr {
    let Some((threshold, wrapped)) = &clock.wrap else {
        return clock_after(local, &clock.modifiers);
    };
    let past = Expr::BinaryOp {
        left: Box::new(micros_of_day(&local)),
        op: BinaryOperator::Gt,
        right: Box::new(Expr::Nested(Box::new(threshold.clone()))),
    };
    case_when(past, clock_after(local.clone(), wrapped), Some(clock_after(local, &clock.modifiers)))
}

/// The microsecond of the day a stored `HH:MM:SS[.ffffff]` time of day
/// names, from SQLite's numeric reading of each part.
fn micros_of_day(local: &Expr) -> Expr {
    let part = |start: i64, length: Option<i64>| {
        let mut args = vec![local.clone(), integer_literal(start)];
        args.extend(length.map(integer_literal));
        simple_function_expr("substr", args, None)
    };
    let times = |left: Expr, factor: i64| {
        Expr::BinaryOp {
            left: Box::new(left),
            op: BinaryOperator::Multiply,
            right: Box::new(integer_literal(factor)),
        }
    };
    let plus = |left: Expr, right: Expr| {
        Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::Plus, right: Box::new(right) }
    };
    // The seconds carry up to six decimals, which `round` makes whole.
    let seconds = simple_function_expr("round", vec![times(part(7, None), 1_000_000)], None);
    Expr::Nested(Box::new(plus(
        plus(times(part(1, Some(2)), 3_600_000_000), times(part(4, Some(2)), 60_000_000)),
        seconds,
    )))
}

/// The time part of `local` shifted by `modifiers`, trailing fractional zeros
/// trimmed. SQLite reads a bare time as 2000-01-01, so the part after the
/// date wraps at midnight.
fn clock_after(local: Expr, modifiers: &[Expr]) -> Expr {
    let mut args = vec![local];
    args.extend(modifiers.iter().cloned());
    args.push(string_literal("subsec"));
    let shifted = simple_function_expr("datetime", args, None);
    // The date part is eleven characters, so the time of day starts at twelve.
    trim_trailing_zeros(simple_function_expr("substr", vec![shifted, integer_literal(12)], None))
}

/// The shifted form of a translated date or timestamp `target` under the
/// date `modifiers`, under the year-1 guard.
pub(crate) fn shifted_by_modifiers(target: Expr, modifiers: &[Expr]) -> Expr {
    from_year_one(shifted_datetime(target, modifiers))
}

/// The shifted form of `left` for the temporal kind it resolves to, refusing
/// an operand the emitted form would read more than once and cannot replay,
/// and a literal date or timestamp whose shifted year SQLite's date functions
/// cannot hold.
pub(crate) fn shifted_interval_target<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    (op, right): (&BinaryOperator, &Expr),
    shift: &IntervalShift,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let kind = temporal_kind_of(left, schema, options);
    if let Some(TemporalKind::Time { zoned }) = kind {
        let clock = shift.clock_shift();
        if !is_replayable(left, options) {
            if zoned {
                return Err(reject_duplicated_operand(
                    "a TIMETZ operand shifted by an interval",
                    left,
                ));
            }
            if clock.wrap.is_some() {
                return Err(reject_duplicated_operand(
                    "a TIME operand shifted by an interval whose sum with it can pass 64 bits",
                    left,
                ));
            }
        }
        let target = left.translate_with_warnings(schema, options, emit)?;
        return Ok(shifted_time_of_day(target, &clock, zoned));
    }
    // PostgreSQL refuses the interval's negation and a year past its range
    // in every zone, so those refusals come before the zone's.
    let calendar_modifiers = shift.calendar_modifiers()?;
    let operation = format!("{left} {op} {right}");
    let target = left.translate_with_warnings(schema, options, emit)?;
    if let Some(literal) = single_quoted_literal(&target)
        && let Some(year) = shift.year_after(literal)?
        && !(1..=9999).contains(&year)
    {
        return Err(crate::impls::temporal_literals::arithmetic_outside_four_digit_years(
            &operation, year,
        ));
    }
    let calendar = zoned_calendar(left, kind, shift.moves_calendar(), &operation, schema, options)?;
    // An infinity shifted by a finite interval stays the same infinity.
    crate::impls::temporal_infinity::guard(
        &operation,
        left,
        target,
        crate::impls::temporal_infinity::InfiniteAnswer::Same,
        schema,
        options,
        |target| {
            Ok(match calendar {
                ZonedCalendar::Clock(offset) => {
                    let modifiers: Vec<Expr> = shift
                        .modifiers_on_clock(offset)?
                        .iter()
                        .map(|modifier| string_literal(modifier))
                        .collect();
                    shifted_by_modifiers(target, &modifiers)
                }
                ZonedCalendar::Registered(clock) => {
                    let literals = |modifiers: Vec<String>| -> Vec<Expr> {
                        modifiers.iter().map(|modifier| string_literal(modifier)).collect()
                    };
                    let mut local = vec![clock.local_clock(target)];
                    local.extend(literals(calendar_modifiers));
                    local.push(string_literal("subsec"));
                    let instant = clock.instant(simple_function_expr("datetime", local, None));
                    shifted_by_modifiers(instant, &literals(shift.time_modifiers()?))
                }
            })
        },
    )
}

/// How the months and days of an interval reach a date or timestamp.
#[derive(Clone, Copy)]
pub(crate) enum ZonedCalendar<'o> {
    /// SQLite's date modifiers on the clock this many seconds east of UTC,
    /// zero for a date, a `timestamp`, and a `timestamptz` in UTC.
    Clock(i32),
    /// The wall clock of a zone whose UTC offset changes, through the
    /// functions the replica registers.
    Registered(RegisteredClock<'o>),
}

/// The calendar PostgreSQL adds the months and days of an interval to
/// `target` on, `kind` being its temporal type and `operation` the arithmetic
/// as written.
///
/// A `timestamptz` counts them on the request's zone, and so does an operand
/// whose type is not settled, which could be one. An interval without months
/// or days moves the instant alike in every zone.
///
/// # Errors
///
/// Refuses a zone that does not resolve, a zone whose offset changes when no
/// functions are registered for it, and an operand whose type is not settled
/// outside UTC.
pub(crate) fn zoned_calendar<'o, DB: sql_traits::traits::DatabaseLike>(
    target: &Expr,
    kind: Option<TemporalKind>,
    moves_calendar: bool,
    operation: &str,
    schema: &DB,
    options: &'o crate::options::TranslationContext<'_, DB>,
) -> Result<ZonedCalendar<'o>, crate::errors::Error> {
    match kind {
        _ if !moves_calendar => return Ok(ZonedCalendar::Clock(0)),
        Some(TemporalKind::Date | TemporalKind::Timestamp | TemporalKind::Time { .. }) => {
            return Ok(ZonedCalendar::Clock(0));
        }
        Some(TemporalKind::TimestampTz) => {}
        None => {
            return match options.request_zone(schema) {
                Ok(RequestZone::Fixed(0)) => Ok(ZonedCalendar::Clock(0)),
                Ok(_) | Err(_) => {
                    Err(crate::errors::Error::forward_refusal(format!(
                        "`{operation}` adds days or months to an operand whose type this \
                         translation cannot settle. PostgreSQL counts them on the calendar of \
                         the request's TimeZone for a timestamptz and on a calendar of no zone \
                         for a timestamp, and outside UTC the two answers differ. Cast the \
                         operand, as `{target}::timestamptz` or `{target}::timestamp`, to say \
                         which it is."
                    )))
                }
            };
        }
    }
    Ok(match zone_clock(operation, "add days or months on the calendar of", schema, options)? {
        ZoneClock::Offset(offset) => ZonedCalendar::Clock(offset),
        ZoneClock::Registered(clock) => ZonedCalendar::Registered(clock),
    })
}

/// The display spelling of a comparison operator, in PostgreSQL's spelling.
const fn comparison_operator_display(op: &BinaryOperator) -> Option<&'static str> {
    match op {
        BinaryOperator::Eq => Some("="),
        BinaryOperator::NotEq => Some("<>"),
        BinaryOperator::Lt => Some("<"),
        BinaryOperator::LtEq => Some("<="),
        BinaryOperator::Gt => Some(">"),
        BinaryOperator::GtEq => Some(">="),
        _ => None,
    }
}

/// The interval read over `left` and `right`: a comparison keyed, or the
/// refusal an interval arithmetic answers, or `None` when the read keeps its
/// ordinary translation.
///
/// # Errors
///
/// Propagates the refusal a side its `interval {op}` operator has no form for
/// answers, and the refusal the literal the statement types fails to decode.
fn interval_binary<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<Expr>, crate::errors::Error> {
    use crate::impls::{expression_type::is_interval_typed, interval::keys};
    let (left_typed, right_typed) =
        (is_interval_typed(left, schema, options), is_interval_typed(right, schema, options));
    if !left_typed && !right_typed {
        return Ok(None);
    }
    if let Some(operator) = comparison_operator_display(op) {
        let left_key = keys::operand_key(
            left,
            operator,
            right,
            keys::BareLiterals::AsInterval,
            schema,
            options,
            emit,
        )?;
        let right_key = keys::operand_key(
            right,
            operator,
            left,
            keys::BareLiterals::AsInterval,
            schema,
            options,
            emit,
        )?;
        return Ok(Some(Expr::BinaryOp {
            left: Box::new(left_key),
            op: op.clone(),
            right: Box::new(right_key),
        }));
    }
    if !matches!(
        op,
        BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
    ) {
        // Concatenation and the remaining operators run on the stored text.
        return Ok(None);
    }
    if matches!(op, BinaryOperator::Multiply | BinaryOperator::Divide) {
        return crate::impls::interval::fields::scaled_binary(
            op, left, right, schema, options, emit,
        )
        .map(Some);
    }
    let left_shift = extract_interval_expr(left).is_some() || scalar_times_interval(left).is_some();
    let right_shift =
        extract_interval_expr(right).is_some() || scalar_times_interval(right).is_some();
    if (right_shift && !left_typed) || (left_shift && !right_typed) {
        // A shift literal beside a non-interval target keeps its existing
        // translation, unless PostgreSQL's unknown-literal rule resolves the
        // target as an interval itself.
        let other = if right_shift { left } else { right };
        if !crate::impls::interval::fields::is_interval_literal(other, schema, options)? {
            return Ok(None);
        }
    }
    crate::impls::interval::fields::binary(op, left, right, schema, options, emit).map(Some)
}

/// Whether `left || right` is PostgreSQL's document merge, two JSON documents
/// or a `jsonb` value beside an untyped literal or bound parameter, which
/// PostgreSQL reads as `jsonb` too.
///
/// # Errors
///
/// Propagates the error reading an operand's type.
fn is_document_merge<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    let is_jsonb = |side: &Expr| crate::impls::jsonb::is_jsonb_typed(side, schema, options);
    let is_document =
        |side: &Expr| crate::impls::translator_impls::function::carries_json(side, schema, options);
    let is_untyped = |side: &Expr| {
        crate::impls::shared_helpers::is_bound_parameter(side)
            || matches!(side, Expr::Value(ValueWithSpan { value, .. })
                if matches!(value, Value::SingleQuotedString(_))
                    || postgres_string_literal_text(value).is_some())
    };
    Ok((is_document(left)? && is_document(right)?)
        || (is_jsonb(left) && is_untyped(right))
        || (is_untyped(left) && is_jsonb(right)))
}

/// Separates operands that reference the current query's row.
fn character_in_groups<'values, DB: sql_traits::traits::DatabaseLike>(
    values: &'values [Expr],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(Vec<&'values Expr>, Vec<&'values Expr>), crate::errors::Error> {
    use core::ops::ControlFlow;

    use sql_traits::structs::{ColumnBinding, ExpressionContext, IdentifierCase};
    use sqlparser::ast::{SetExpr, TableFactor, TableWithJoins};

    fn factor_matches(factor: &TableFactor, binding: &ColumnBinding<'_>) -> bool {
        binding.entry().is_some_and(|entry| core::ptr::eq(entry.factor(), factor))
            || match factor {
                TableFactor::NestedJoin { table_with_joins, .. } => {
                    from_matches(table_with_joins, binding)
                }
                _ => false,
            }
    }

    fn from_matches(from: &TableWithJoins, binding: &ColumnBinding<'_>) -> bool {
        binding.merge().is_some_and(|merged| core::ptr::eq(merged.from(), from))
            || factor_matches(&from.relation, binding)
            || from.joins.iter().any(|join| factor_matches(&join.relation, binding))
    }

    fn body_matches(body: &SetExpr, binding: &ColumnBinding<'_>) -> bool {
        match body {
            SetExpr::Select(select) => select.from.iter().any(|from| from_matches(from, binding)),
            SetExpr::Query(query) => body_matches(&query.body, binding),
            SetExpr::SetOperation { left, right, .. } => {
                body_matches(left, binding) || body_matches(right, binding)
            }
            _ => false,
        }
    }

    let query = options.original_query();
    if query.is_some_and(
        |query| matches!(query.body.as_ref(), SetExpr::Select(select) if select.from.is_empty()),
    ) {
        return Ok((values.iter().collect(), Vec::new()));
    }
    let mut context = None;
    let mut independent = Vec::new();
    let mut dependent = Vec::new();
    for expression in values {
        let has_reference = sql_traits::utils::walk::walk_expressions(expression, |node| {
            if matches!(node, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break();
        if !has_reference {
            independent.push(expression);
            continue;
        }
        if context.is_none() {
            context = query
                .map(|query| ExpressionContext::new(query, schema, IdentifierCase::AsWritten))
                .transpose()?;
        }
        let result = sql_traits::utils::walk::walk_expressions(expression, |node| {
            if !matches!(node, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                return ControlFlow::Continue(());
            }
            let current = match (&context, query) {
                (Some(context), Some(query)) => {
                    context.reference(node).map(|bound| {
                        bound.is_some_and(|(_, binding)| body_matches(&query.body, &binding))
                    })
                }
                _ => {
                    options
                        .column_definitions(node, None)
                        .next()
                        .transpose()
                        .map(|value| value.flatten().is_some())
                }
            };
            match current {
                Ok(true) => ControlFlow::Break(Ok(())),
                Err(error) => ControlFlow::Break(Err(crate::errors::Error::from(error))),
                Ok(false) => ControlFlow::Continue(()),
            }
        });
        match result {
            ControlFlow::Break(Ok(())) => dependent.push(expression),
            ControlFlow::Break(Err(error)) => return Err(error),
            ControlFlow::Continue(()) => independent.push(expression),
        }
    }
    Ok((independent, dependent))
}

fn character_in_group<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    values: &[&Expr],
    negated: bool,
    global: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let [value] = values
        && let Some((operand, value)) =
            character_comparison_operands(operand, value, schema, options, emit)?
    {
        return Ok(Expr::BinaryOp {
            left: Box::new(operand),
            op: if negated { BinaryOperator::NotEq } else { BinaryOperator::Eq },
            right: Box::new(value),
        });
    }
    let common = crate::impls::expression_type::common_type(
        core::iter::once(operand).chain(values.iter().copied()),
        schema,
        options,
    )?;
    let character = common.as_deref().is_some_and(crate::impls::character::is_character_type_name);
    let mut translate = |value: &Expr| {
        let translated = value.translate_with_warnings(schema, options, emit)?;
        Ok::<_, crate::errors::Error>(
            if !character && crate::impls::character::is_character(value, schema, options)? {
                crate::impls::character::text(translated)
            } else {
                translated
            },
        )
    };
    let translated = translate(operand)?;
    Ok(Expr::In {
        expr: Box::new(if character {
            crate::impls::character::collated(translated)
        } else {
            translated
        }),
        target: InTarget::List(
            values.iter().map(|value| translate(value)).collect::<Result<_, _>>()?,
        ),
        negated,
        global,
    })
}

fn translate_character_in<DB: sql_traits::traits::DatabaseLike>(
    operand: &Expr,
    values: &[Expr],
    negated: bool,
    global: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    let (independent, dependent) = character_in_groups(values, schema, options)?;
    if dependent.is_empty() {
        return character_in_group(operand, &independent, negated, global, schema, options, emit);
    }
    let (mut combined, comparisons) = if independent.len() > 1 {
        (
            Some(character_in_group(
                operand,
                &independent,
                negated,
                global,
                schema,
                options,
                emit,
            )?),
            dependent,
        )
    } else {
        (None, values.iter().collect())
    };
    for value in comparisons {
        let comparison =
            character_in_group(operand, &[value], negated, global, schema, options, emit)?;
        combined = Some(match combined {
            None => comparison,
            Some(previous) => {
                Expr::BinaryOp {
                    left: Box::new(Expr::Nested(Box::new(previous))),
                    op: if negated { BinaryOperator::And } else { BinaryOperator::Or },
                    right: Box::new(Expr::Nested(Box::new(comparison))),
                }
            }
        });
    }
    combined.ok_or_else(|| crate::errors::Error::forward_refusal("Empty IN list."))
}

/// Applies the character or text comparison collation to each operand.
fn character_comparison_operands<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<(Expr, Expr)>, crate::errors::Error> {
    let left_character = crate::impls::character::is_character(left, schema, options)?;
    let right_character = crate::impls::character::is_character(right, schema, options)?;
    if !left_character && !right_character {
        return Ok(None);
    }
    let text_comparison = crate::impls::expression_type::type_name(left, schema, options)?
        .is_some_and(|name| name.eq_ignore_ascii_case("text"))
        || crate::impls::expression_type::type_name(right, schema, options)?
            .is_some_and(|name| name.eq_ignore_ascii_case("text"));
    let mut translate = |operand: &Expr, character: bool| {
        let translated = operand.translate_with_warnings(schema, options, emit)?;
        Ok::<_, crate::errors::Error>(if !character {
            translated
        } else if text_comparison {
            crate::impls::character::text(translated)
        } else {
            Expr::Collate {
                expr: Box::new(translated),
                collation: ObjectName::from(vec![Ident::new("RTRIM")]),
            }
        })
    };
    Ok(Some((translate(left, left_character)?, translate(right, right_character)?)))
}

/// Translate a binary operation expression.
#[allow(clippy::too_many_lines)]
fn translate_binary_op<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(resolved) =
        crate::impls::translator_impls::blob_operator::resolve(left, op, right, schema, options)?
    {
        return crate::impls::translator_impls::blob_operator::translate(
            &resolved, left, right, schema, options, emit,
        );
    }
    if matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    ) && let Some((left, right)) =
        character_comparison_operands(left, right, schema, options, emit)?
    {
        return Ok(Expr::BinaryOp { left: Box::new(left), op: op.clone(), right: Box::new(right) });
    }
    // Interval arithmetic answers before the NUMERIC rules, which would read
    // a scaled factor beside an interval as minor units of a NUMERIC result.
    if matches!(
        op,
        BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
    ) && let Some(resolved) = interval_binary(left, op, right, schema, options, emit)?
    {
        return Ok(resolved);
    }
    if numeric_rules_may_apply(op, left, right) {
        let scales = (scale_of(left, schema, options), scale_of(right, schema, options));

        if *op == BinaryOperator::Divide {
            let operands =
                (division_operand(left, schema, options), division_operand(right, schema, options));
            // The stored integers are minor units, and integer division
            // truncates.
            if operands.0.minor_units || operands.1.minor_units {
                return Err(numeric_division_refusal(left, right));
            }
            let to_real = (
                operands.0.integer && keeps_the_fraction(left, schema, options),
                operands.1.integer && keeps_the_fraction(right, schema, options),
            );
            if to_real.0 || to_real.1 {
                let operand = |translated: Expr, to_real: bool| {
                    if to_real {
                        Expr::Cast {
                            kind: CastKind::Cast,
                            expr: Box::new(translated),
                            data_type: DataType::Real,
                            format: None,
                        }
                    } else {
                        translated
                    }
                };
                return Ok(Expr::BinaryOp {
                    left: Box::new(operand(
                        left.translate_with_warnings(schema, options, emit)?,
                        to_real.0,
                    )),
                    op: BinaryOperator::Divide,
                    right: Box::new(operand(
                        right.translate_with_warnings(schema, options, emit)?,
                        to_real.1,
                    )),
                });
            }
        }

        // Multiplication is excluded: PostgreSQL gives a product the sum of
        // the operand scales, so `1.50 * 2` is `3.00` at scale 2 and the
        // stored `150 * 2` is already that, where taking the literal onto the
        // column's scale answered `150 * 200`, a hundred times the value at
        // the scale a consumer reads.
        let scalable = !matches!(op, BinaryOperator::Divide | BinaryOperator::Multiply);
        if *op == BinaryOperator::Multiply
            && (scales.0.is_some_and(|scale| scale > 0) || scales.1.is_some_and(|scale| scale > 0))
            && let Some(product) =
                multiply_by_plain_operand(left, right, scales, schema, options, emit)?
        {
            return Ok(product);
        }
        if scalable && let Some(held) = scales.0.filter(|scale| *scale > 0) {
            let scale = held.max(numeric_scale(right, schema, options).ok().flatten().unwrap_or(0));
            if let Some(scaled) = scale_decimal_literal(right, scale)? {
                return Ok(Expr::BinaryOp {
                    left: Box::new(rescale_minor_units(
                        left.translate_with_warnings(schema, options, emit)?,
                        held,
                        scale,
                    )),
                    op: op.clone(),
                    right: Box::new(scaled),
                });
            }
        }
        if scalable && let Some(held) = scales.1.filter(|scale| *scale > 0) {
            let scale = held.max(numeric_scale(left, schema, options).ok().flatten().unwrap_or(0));
            if let Some(scaled) = scale_decimal_literal(left, scale)? {
                return Ok(Expr::BinaryOp {
                    left: Box::new(scaled),
                    op: op.clone(),
                    right: Box::new(rescale_minor_units(
                        right.translate_with_warnings(schema, options, emit)?,
                        held,
                        scale,
                    )),
                });
            }
        }
        if scalable
            && let Some(scale) = scales.0.filter(|scale| *scale > 0)
            && is_bound_parameter(right)
        {
            return Ok(Expr::BinaryOp {
                left: Box::new(left.translate_with_warnings(schema, options, emit)?),
                op: op.clone(),
                right: Box::new(scale_parameter(
                    right.translate_with_warnings(schema, options, emit)?,
                    scale,
                )),
            });
        }
        if scalable
            && let Some(scale) = scales.1.filter(|scale| *scale > 0)
            && is_bound_parameter(left)
        {
            return Ok(Expr::BinaryOp {
                left: Box::new(scale_parameter(
                    left.translate_with_warnings(schema, options, emit)?,
                    scale,
                )),
                op: op.clone(),
                right: Box::new(right.translate_with_warnings(schema, options, emit)?),
            });
        }
        if let (Some(left_scale), Some(right_scale)) = scales
            && (left_scale > 0 || right_scale > 0)
            && let Some(combined) = translate_numeric_arithmetic(
                left,
                op,
                right,
                (left_scale, right_scale),
                schema,
                options,
                emit,
            )?
        {
            return Ok(combined);
        }
        if *op == BinaryOperator::Multiply
            && ((scales.0.is_some() && scales.1.is_some())
                || (scales.0.is_some() && is_integral_expression(right, schema, options)?)
                || (scales.1.is_some() && is_integral_expression(left, schema, options)?))
        {
            return checked_numeric_product(
                left.translate_with_warnings(schema, options, emit)?,
                right.translate_with_warnings(schema, options, emit)?,
                options,
            );
        }
        // One side holds minor units and the other a plain number, so the
        // plain one is brought onto the same scale. PostgreSQL promotes the
        // integer, answering `1.50 > 2` false, where the stored `150 > 2`
        // answers true.
        if matches!(
            op,
            BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
        ) && let Some((left_scaled, right_scaled)) =
            align_minor_units(left, right, scales, schema, options, emit)?
        {
            return Ok(Expr::BinaryOp {
                left: Box::new(left_scaled),
                op: op.clone(),
                right: Box::new(right_scaled),
            });
        }
    }
    // UUID/vector comparison: wrap the non-column side (literal or parameter).
    // Pre-check which side is a typed column to avoid double translation.
    if matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    ) {
        // Interval sides take the comparison key before the literal-check
        // path, which would compare the canonical texts.
        if let Some(resolved) = interval_binary(left, op, right, schema, options, emit)? {
            return Ok(resolved);
        }
        // A column whose literals only need checking, a float or a bit
        // column, enters this branch only when the other side is a literal:
        // two columns compared with each other have nothing to check, and
        // taking the branch would skip the DATE-to-midnight promotion below.
        let col_check = |e: &Expr, sibling: &Expr| {
            declared_type_matches(e, schema, options, |t| t.eq_ignore_ascii_case("uuid"))
                .unwrap_or(false)
                || declared_in_scope(
                    e,
                    schema,
                    options,
                    |column| {
                        let dt = column.data_type();
                        if is_vector_data_type(dt, schema)
                            || matches!(TypeKind::of(dt, schema), TypeKind::Array(_))
                            || (crate::impls::shared_helpers::literal_checks_apply(dt, schema)
                                && matches!(sibling, Expr::Value(_)))
                        {
                            Some(())
                        } else {
                            None
                        }
                    },
                    |_, _, _| Ok(None),
                )
                .ok()
                .flatten()
                .is_some()
        };
        let left_is_col = col_check(left, right);
        let right_is_col = col_check(right, left);
        if left_is_col || right_is_col {
            let tl = left.translate_with_warnings(schema, options, emit)?;
            let tr = right.translate_with_warnings(schema, options, emit)?;
            return Ok(Expr::BinaryOp {
                left: Box::new(if right_is_col {
                    convert_beside_column_expr(right, tl, left, schema, options)?
                } else {
                    tl
                }),
                op: op.clone(),
                right: Box::new(if left_is_col {
                    convert_beside_column_expr(left, tr, right, schema, options)?
                } else {
                    tr
                }),
            });
        }
    }

    // Check for full-text search: to_tsvector(...) @@ to_tsquery(...)
    if *op == BinaryOperator::AtAt {
        if let (Expr::Function(tsvector_func), Expr::Function(tsquery_func)) = (left, right)
            && is_to_tsvector(tsvector_func)
            && is_to_tsquery(tsquery_func)
        {
            return translate_fts_expression(tsvector_func, tsquery_func, schema, options, emit);
        }
        return Err(crate::errors::Error::forward_refusal(
            "The @@ operator is supported only for to_tsvector(...) @@ to_tsquery(...) \
             full-text search expressions. Over a JSON document it applies a JSONPath \
             predicate, as doc @@ '$.a > 0', and SQLite's json1 has no JSONPath engine at all: \
             write the predicate as SQL over json_extract, as json_extract(doc, '$.a') > 0."
                .to_string(),
        ));
    }

    // SQLite's ->> answers integers, reals and 1/0 where PostgreSQL prints
    // text.
    if matches!(op, BinaryOperator::Arrow | BinaryOperator::LongArrow) {
        let key = arrow_key_path(right, schema, options, emit)?;
        if key.is_some() || *op == BinaryOperator::LongArrow {
            let key = match key {
                Some(key) => key,
                None => right.translate_with_warnings(schema, options, emit)?,
            };
            let json = Expr::BinaryOp {
                left: Box::new(left.translate_with_warnings(schema, options, emit)?),
                op: BinaryOperator::Arrow,
                right: Box::new(key),
            };
            if *op == BinaryOperator::Arrow {
                return Ok(json);
            }
            return crate::impls::jsonb::extracted_text(json, options, &"`->>`");
        }
    }

    // PostgreSQL's #> and #>> read a value at a path. SQLite has no path
    // operator, but it has the arrows, so a literal path becomes a chain.
    if matches!(op, BinaryOperator::HashArrow | BinaryOperator::HashLongArrow) {
        return translate_json_path_operator(
            left,
            right,
            *op == BinaryOperator::HashLongArrow,
            schema,
            options,
            emit,
        );
    }

    // pgvector distance operators -> sqlite-vec functions
    // <-> (LtDashGt) - Euclidean distance
    if *op == BinaryOperator::LtDashGt {
        return translate_vector_distance_op(left, right, "vec_distance_L2", schema, options, emit);
    }

    // <=> (Spaceship) - Cosine distance
    // Note: In MySQL this is the NULL-safe equality operator, but in pgvector
    // it's cosine distance
    if *op == BinaryOperator::Spaceship {
        return translate_vector_distance_op(
            left,
            right,
            "vec_distance_cosine",
            schema,
            options,
            emit,
        );
    }

    // Custom operators for pgvector
    if let BinaryOperator::Custom(op_str) = op {
        match op_str.as_str() {
            // <~> - Hamming distance (pgvector bit vectors)
            "<~>" => {
                return translate_vector_distance_op(
                    left,
                    right,
                    "vec_distance_hamming",
                    schema,
                    options,
                    emit,
                );
            }
            // <#> - Negative inner product (not supported in sqlite-vec)
            "<#>" => {
                return Err(crate::errors::Error::forward_refusal(
                    "The <#> operator (negative inner product) is not supported by sqlite-vec. \
                             Consider using <-> (L2 distance) or <=> (cosine distance) instead."
                        .to_string(),
                ));
            }
            // <+> - L1/Manhattan distance (not supported in sqlite-vec)
            "<+>" => {
                return Err(crate::errors::Error::forward_refusal(
                    "The <+> operator (L1/Manhattan distance) is not supported by sqlite-vec. \
                             Consider using <-> (L2 distance) or <=> (cosine distance) instead."
                        .to_string(),
                ));
            }
            // <%> - Jaccard distance (not supported in sqlite-vec)
            "<%>" => {
                return Err(crate::errors::Error::forward_refusal(
                    "The <%> operator (Jaccard distance) is not supported by sqlite-vec. \
                             Consider using <~> (Hamming distance) for bit vectors instead."
                        .to_string(),
                ));
            }
            other => {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "The {other} operator has no SQLite translation. Emitting it would fail at \
                             prepare time, since SQLite has no such operator."
                )));
            }
        }
    }

    // ^ is exponentiation in PostgreSQL but bitwise XOR in SQLite, so
    // passthrough is wrong.
    if *op == BinaryOperator::PGExp {
        if !options.is_math_functions_available() {
            return Err(crate::errors::Error::forward_refusal(
                "^ (PostgreSQL exponentiation) requires SQLITE_ENABLE_MATH_FUNCTIONS. \
                     Enable with .with_math_functions_available() or use pow() explicitly."
                    .to_string(),
            ));
        }
        let l = left.translate_with_warnings(schema, options, emit)?;
        let r = right.translate_with_warnings(schema, options, emit)?;
        return Ok(simple_function_expr("pow", vec![l, r], None));
    }

    // # is PostgreSQL bitwise XOR, which SQLite lacks, so it lowers to (a | b)
    // - (a & b).
    if *op == BinaryOperator::PGBitwiseXor {
        let translated = [
            left.translate_with_warnings(schema, options, emit)?,
            right.translate_with_warnings(schema, options, emit)?,
        ];
        return crate::impls::bind_once::bind_once(
            "#",
            [left, right],
            translated,
            options,
            |[l, r]| {
                let operator = |op| {
                    Expr::Nested(Box::new(Expr::BinaryOp {
                        left: Box::new(l.clone()),
                        op,
                        right: Box::new(r.clone()),
                    }))
                };
                Expr::BinaryOp {
                    left: Box::new(operator(BinaryOperator::BitwiseOr)),
                    op: BinaryOperator::Minus,
                    right: Box::new(operator(BinaryOperator::BitwiseAnd)),
                }
            },
        );
    }

    // `||` is overloaded. On arrays PostgreSQL concatenates elements, on text
    // it concatenates characters, and under the JSON array representation an
    // array is TEXT, so passing it through turned `{1,2} || {3,4}` into the
    // string `[1,2][3,4]`. The operands decide, not the operator.
    if *op == BinaryOperator::StringConcat
        && (is_array_expression(left, schema, options)?
            || is_array_expression(right, schema, options)?)
    {
        if !is_json_array_representation(options) {
            return Err(representation_required("The || (array concatenation) operator"));
        }
        // PostgreSQL appends or prepends a lone element, and a one element
        // array expands to exactly that element, so both spellings reuse the
        // array shape rather than needing their own.
        let mut as_array = |side: &Expr| -> Result<Expr, crate::errors::Error> {
            if is_array_expression(side, schema, options)? {
                return side.translate_with_warnings(schema, options, emit);
            }
            refuse_blob_element(side, schema, options)?;
            Ok(json_array_call(vec![side.translate_with_warnings(schema, options, emit)?]))
        };
        let concatenated = array_concat(as_array(left)?, as_array(right)?);

        // Two NULL arrays concatenate to NULL in PostgreSQL, where the rewrite
        // would answer an empty array. One NULL needs no guard: PostgreSQL
        // reads it as empty, which is what expanding it to no rows already
        // does.
        if can_be_null(left) && can_be_null(right) {
            return Ok(case_when(
                Expr::BinaryOp {
                    left: Box::new(is_null(left.translate_with_warnings(schema, options, emit)?)),
                    op: BinaryOperator::And,
                    right: Box::new(is_null(right.translate_with_warnings(schema, options, emit)?)),
                },
                Expr::Value(Value::Null.with_empty_span()),
                Some(concatenated),
            ));
        }
        return Ok(concatenated);
    }

    if *op == BinaryOperator::StringConcat
        && (crate::impls::character::is_character(left, schema, options)?
            || crate::impls::character::is_character(right, schema, options)?)
    {
        let mut render = |operand: &Expr| {
            Expr::Cast {
                expr: Box::new(operand.clone()),
                data_type: DataType::Text,
                format: None,
                kind: CastKind::Cast,
            }
            .translate_with_warnings(schema, options, emit)
        };
        return Ok(Expr::BinaryOp {
            left: Box::new(render(left)?),
            op: BinaryOperator::StringConcat,
            right: Box::new(render(right)?),
        });
    }

    // `||` over a boolean renders it, since PostgreSQL writes the word there
    // too: `'x' || TRUE` is `xtrue`, where the translated integer gave `x1`.
    // Only the boolean side is wrapped, so a text or numeric operand keeps
    // concatenating exactly as it did.
    if *op == BinaryOperator::StringConcat
        && (is_boolean_expression(left, schema, options)?
            || is_boolean_expression(right, schema, options)?)
    {
        let mut rendered = |side: &Expr| -> Result<Expr, crate::errors::Error> {
            if is_boolean_expression(side, schema, options)? {
                render_boolean_as_text(side, schema, options, emit)
            } else {
                side.translate_with_warnings(schema, options, emit)
            }
        };
        return Ok(Expr::BinaryOp {
            left: Box::new(rendered(left)?),
            op: BinaryOperator::StringConcat,
            right: Box::new(rendered(right)?),
        });
    }

    // `||` over a uuid stored as its 16 bytes renders its text, since SQLite
    // concatenates the raw bytes and a leading zero byte ends the string.
    if *op == BinaryOperator::StringConcat {
        let left_text = uuid_as_text(left, schema, options, emit)?;
        let right_text = uuid_as_text(right, schema, options, emit)?;
        if left_text.is_some() || right_text.is_some() {
            return Ok(Expr::BinaryOp {
                left: Box::new(match left_text {
                    Some(text) => text,
                    None => left.translate_with_warnings(schema, options, emit)?,
                }),
                op: BinaryOperator::StringConcat,
                right: Box::new(match right_text {
                    Some(text) => text,
                    None => right.translate_with_warnings(schema, options, emit)?,
                }),
            });
        }
    }

    // `||` over a value held as minor units renders the decimal PostgreSQL
    // renders, since the stored integer would concatenate as its own count:
    // `100.00 || 'x'` answered `10000x`. Two numeric operands are refused,
    // because PostgreSQL has no `numeric || numeric` operator at all.
    if *op == BinaryOperator::StringConcat {
        let left_text = crate::impls::shared_helpers::NumericText::of(left, schema, options);
        let right_text = crate::impls::shared_helpers::NumericText::of(right, schema, options);
        if left_text.is_some() && right_text.is_some() {
            return Err(crate::errors::Error::forward_refusal(
                "|| over two NUMERIC values has no PostgreSQL counterpart: the server answers \
                 `operator does not exist: numeric || numeric`, so the replica must not answer \
                 a concatenation of their stored counts. Cast a side to text."
                    .to_string(),
            ));
        }
        if left_text.is_some() || right_text.is_some() {
            let mut rendered = |side: &Expr,
                                text: Option<crate::impls::shared_helpers::NumericText>|
             -> Result<Expr, crate::errors::Error> {
                let translated = side.translate_with_warnings(schema, options, emit)?;
                let Some(text) = text else { return Ok(translated) };
                if !crate::impls::replay::is_replayable(&translated, options) {
                    return Err(crate::impls::replay::reject_duplicated_operand(
                        "|| over a NUMERIC value",
                        &translated,
                    ));
                }
                Ok(text.render(&translated))
            };
            return Ok(Expr::BinaryOp {
                left: Box::new(rendered(left, left_text)?),
                op: BinaryOperator::StringConcat,
                right: Box::new(rendered(right, right_text)?),
            });
        }
    }

    // `-` over a JSON document removes a key or an array element, where
    // PostgreSQL reads the right operand as a key name, an index, or a list
    // of key names. Emitted as arithmetic it answered 0 for `d - 'a'`.
    if *op == BinaryOperator::Minus
        && crate::impls::translator_impls::function::carries_json(left, schema, options)?
    {
        return rebuild(|| {
            let document = left.translate_with_warnings(schema, options, emit)?;
            let paths = json_removal_paths(right)?;
            let mut arguments = vec![document];
            arguments.extend(paths.into_iter().map(|path| string_literal(&path)));
            Ok(simple_function_expr("json_remove", arguments, None))
        });
    }

    // `||` over two JSON documents is PostgreSQL's shallow merge, and SQLite
    // has nothing that answers it: `json_patch` follows RFC 7396, deleting a
    // key whose new value is null and replacing an array rather than
    // concatenating it, both measured. Emitted as text concatenation it
    // answered two documents glued together, which is not JSON.
    if *op == BinaryOperator::StringConcat && is_document_merge(left, right, schema, options)? {
        return Err(crate::errors::Error::forward_refusal(
            "|| over two JSON documents cannot be translated. PostgreSQL merges them, keeping \
             every key of both and preferring the right operand, and concatenates two arrays. \
             SQLite's json_patch is RFC 7396 instead: it DELETES a key whose new value is null \
             and REPLACES an array rather than concatenating it, so it answers a different \
             document. Merge the documents in the application, or write the keys out with \
             json_set."
                .to_string(),
        ));
    }

    // Array overlap. Rewritten over `json_each` rather than passed through,
    // which emitted `json_array(1, 2) && json_array(2, 3)` and failed at the
    // `&`. Gated on the array representation like every other array operation.
    if *op == BinaryOperator::PGOverlap {
        if !is_json_array_representation(options) {
            return Err(representation_required("The && (array overlap) operator"));
        }
        return Ok(array_overlap(
            left.translate_with_warnings(schema, options, emit)?,
            right.translate_with_warnings(schema, options, emit)?,
        ));
    }

    match op {
        BinaryOperator::PGRegexMatch | BinaryOperator::PGRegexNotMatch => {
            let functions = options.get_regex_functions().ok_or_else(|| {
                crate::errors::Error::forward_refusal(
                    "~ / !~ (POSIX regex) requires with_regex_functions(RegexFunctions::new(\"pg_regex_match\"))"
                        .to_string(),
                )
            })?;
            let mut literal = right;
            loop {
                match literal {
                    Expr::Nested(inner) => literal = inner,
                    Expr::Cast { expr, data_type, .. }
                        if matches!(
                            TypeKind::of(
                                crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                                schema
                            ),
                            TypeKind::Text | TypeKind::VarChar { length: None, .. }
                        ) =>
                    {
                        literal = expr;
                    }
                    _ => break,
                }
            }
            let pattern = match literal {
                Expr::Value(ValueWithSpan {
                    value:
                        Value::SingleQuotedString(pattern)
                        | Value::EscapedStringLiteral(pattern)
                        | Value::UnicodeStringLiteral(pattern)
                        | Value::NationalStringLiteral(pattern),
                    ..
                }) => pattern.as_str(),
                Expr::Value(ValueWithSpan {
                    value: Value::DollarQuotedString(pattern), ..
                }) => pattern.value.as_str(),
                _ => {
                    return Err(crate::errors::Error::forward_refusal(
                        "~ / !~ requires a constant string literal pattern".to_string(),
                    ));
                }
            };
            sql_values::postgres::PgRegex::new(pattern)
                .map_err(|error| crate::errors::Error::forward_refusal(error.to_string()))?;
            let matched = simple_function_expr(
                &functions.matches,
                vec![left.translate_with_warnings(schema, options, emit)?, string_literal(pattern)],
                None,
            );
            return Ok(if *op == BinaryOperator::PGRegexNotMatch {
                Expr::UnaryOp { op: UnaryOperator::Not, expr: Box::new(matched) }
            } else {
                matched
            });
        }
        BinaryOperator::PGRegexIMatch | BinaryOperator::PGRegexNotIMatch => {
            return Err(crate::errors::Error::forward_refusal("~* / !~* (case-insensitive POSIX regex) are not supported in SQLite without a \
                     REGEXP extension, which cannot honor case-insensitive matching even when registered."
                .to_string()));
        }
        // Array containment (@> / <@). When both operands resolve to arrays
        // under the JSON representation, rewrite via NOT EXISTS / json_each
        // anti-join. For jsonb operands the refusal names jsonb so the message
        // does not mislead array callers who forgot to set
        // ArrayRepresentation::Json.
        BinaryOperator::AtArrow => {
            if let Some(contained) = collected_containment(left, right, schema, options, emit)? {
                return Ok(contained);
            }
            if is_json_array_representation(options)
                && (is_array_expression(left, schema, options)?
                    || is_array_expression(right, schema, options)?)
            {
                // a @> b: every element of b must be in a.
                return Ok(array_containment(
                    left.translate_with_warnings(schema, options, emit)?,
                    right.translate_with_warnings(schema, options, emit)?,
                ));
            }
            return Err(crate::errors::Error::forward_refusal(
                "@> (jsonb containment) is not supported in SQLite. PostgreSQL jsonb \
                     containment is recursive partial-match; json_each cannot express it without \
                     a recursive CTE per nesting level. For array columns use \
                     ArrayRepresentation::Json."
                    .to_string(),
            ));
        }
        BinaryOperator::ArrowAt => {
            if let Some(contained) = collected_containment(right, left, schema, options, emit)? {
                return Ok(contained);
            }
            if is_json_array_representation(options)
                && (is_array_expression(left, schema, options)?
                    || is_array_expression(right, schema, options)?)
            {
                // a <@ b: every element of a is in b (same as b @> a).
                return Ok(array_containment(
                    right.translate_with_warnings(schema, options, emit)?,
                    left.translate_with_warnings(schema, options, emit)?,
                ));
            }
            return Err(crate::errors::Error::forward_refusal(
                "<@ (jsonb contained-by) is not supported in SQLite. PostgreSQL jsonb \
                     containment is recursive partial-match; json_each cannot express it without \
                     a recursive CTE per nesting level. For array columns use \
                     ArrayRepresentation::Json."
                    .to_string(),
            ));
        }
        // doc ? 'k' -> json_type(doc, '$."k"') IS NOT NULL
        BinaryOperator::Question => {
            return rebuild(|| {
                let translated_doc = left.translate_with_warnings(schema, options, emit)?;
                let key = match right {
                    Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(s), .. }) => {
                        s.clone()
                    }
                    _ => {
                        return Err(crate::errors::Error::forward_refusal(
                            "? (key-exists) requires a single-quoted string literal key on the \
                                             right-hand side."
                                .to_string(),
                        ));
                    }
                };
                let path = format!("$.\"{}\"", key);
                let call = simple_function_expr(
                    "json_type",
                    vec![translated_doc, string_literal(&path)],
                    None,
                );
                Ok(is_not_null(call))
            });
        }
        // doc ?| ARRAY[...] -> OR chain of json_type IS NOT NULL
        // doc ?& ARRAY[...] -> AND chain of json_type IS NOT NULL
        BinaryOperator::QuestionPipe | BinaryOperator::QuestionAnd => {
            return rebuild(|| {
                let keys = extract_string_array_keys(right).ok_or_else(|| {
                    crate::errors::Error::forward_refusal("?| / ?& require an ARRAY literal of string literals on the right-hand side; \
                     the key list must be known at translation time to build json_type() paths."
                        .to_string())
                })?;
                let operator_name =
                    if matches!(op, BinaryOperator::QuestionAnd) { "?&" } else { "?|" };
                if keys.len() >= 2 && !is_replayable(left, options) {
                    return Err(reject_duplicated_operand(operator_name, left));
                }
                let translated_doc = left.translate_with_warnings(schema, options, emit)?;
                let is_all = matches!(op, BinaryOperator::QuestionAnd);
                let predicates: Vec<Expr> = keys
                    .iter()
                    .map(|k| {
                        let path = format!("$.\"{}\"", k);
                        let call = simple_function_expr(
                            "json_type",
                            vec![translated_doc.clone(), string_literal(&path)],
                            None,
                        );
                        is_not_null(call)
                    })
                    .collect();
                let fold_op = if is_all { BinaryOperator::And } else { BinaryOperator::Or };
                Ok(fold_predicates(predicates, &fold_op, is_all))
            });
        }
        BinaryOperator::HashMinus => {
            return rebuild(|| {
                let removed = text_array_path_elements(right).ok_or_else(|| {
                    crate::errors::Error::forward_refusal(
                        "#- path must be a '{key1,key2}' PostgreSQL text-array literal."
                            .to_string(),
                    )
                })?;
                let keys = json_update_keys("#-", removed)?;
                if !is_replayable(left, options) {
                    return Err(reject_duplicated_operand("#-", left));
                }
                let translated_doc = left.translate_with_warnings(schema, options, emit)?;
                Ok(guarded_json_write(
                    &translated_doc,
                    &keys,
                    "cannot delete path in scalar",
                    |document, path| {
                        simple_function_expr(
                            "json_remove",
                            vec![document, string_literal(&path)],
                            None,
                        )
                    },
                ))
            });
        }
        // s ^@ p is exact prefix comparison with no pattern semantics, so a
        // LIKE translation would misread % and _ in the prefix.
        BinaryOperator::PGStartsWith => {
            return rebuild(|| {
                if !is_replayable(right, options) {
                    return Err(reject_duplicated_operand("^@", right));
                }
                let translated_left = left.translate_with_warnings(schema, options, emit)?;
                let translated_right = right.translate_with_warnings(schema, options, emit)?;
                let prefix_len =
                    simple_function_expr("length", vec![translated_right.clone()], None);
                let head = simple_function_expr(
                    "substr",
                    vec![translated_left, integer_literal(1), prefix_len],
                    None,
                );
                Ok(Expr::BinaryOp {
                    left: Box::new(head),
                    op: BinaryOperator::Eq,
                    right: Box::new(translated_right),
                })
            });
        }
        // jsonpath has no json1 counterpart, so refuse rather than emit the
        // operator SQLite cannot tokenise.
        BinaryOperator::AtQuestion => {
            return Err(crate::errors::Error::forward_refusal(
                "@? (jsonpath exists) cannot be translated: SQLite's json1 has no JSONPath \
                 engine, so a path carrying a predicate, as '$.a > 0', has nothing to run it. \
                 Where the path only names a place, json_type(doc, '$.a') IS NOT NULL answers \
                 the same question; where it carries a predicate, write that predicate as SQL \
                 over json_extract, as json_extract(doc, '$.a') > 0, which is not the same \
                 statement and has to be written deliberately."
                    .to_string(),
            ));
        }
        // OPERATOR(pg_catalog.<op>) is PostgreSQL's schema-qualified operator
        // spelling. A known operator unwraps and re-dispatches through this
        // function, so it keeps its specific handling (pow for ^, the POSIX
        // regex refusal for ~). An operator this crate cannot name is refused
        // rather than emitted, since SQLite has no OPERATOR() grammar.
        BinaryOperator::PGCustomBinaryOperator(parts) => {
            let Some(plain) = unwrap_pg_catalog_operator(parts) else {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "OPERATOR({}) has no SQLite translation: only pg_catalog operators with a \
                             plain spelling can be unwrapped.",
                    parts.join(".")
                )));
            };
            return translate_binary_op(left, &plain, right, schema, options, emit);
        }
        _ => {}
    }

    // PG INTERVAL arithmetic: `target + INTERVAL 'N unit'` becomes
    // `datetime(target, '+M months', 'floor', '+D days', '+S seconds')`, and
    // `-` negates every count.
    //
    // Three shapes beyond the basic right-hand-interval case:
    // 1. INTERVAL + target: commute to target + INTERVAL.
    // 2. n * INTERVAL or INTERVAL * n: fold the literal integer scalar.
    // 3. Unrecognised interval notation (HH:MM:SS, ISO P-forms): emit a message
    //    naming the verbose form instead of blaming INTERVAL wholesale.
    if matches!(op, BinaryOperator::Plus | BinaryOperator::Minus) {
        let negating = matches!(op, BinaryOperator::Minus);

        // Case 1: INTERVAL on the left commutes (addition only). Two
        // intervals answer an interval in PostgreSQL, which SQLite has no
        // type for, so they take the ordinary refusal rather than commuting
        // back and forth forever.
        if extract_interval_expr(left).is_some() && extract_interval_expr(right).is_some() {
            return Err(crate::errors::Error::forward_refusal(
                "INTERVAL expressions are not supported in SQLite. Adding or subtracting two \
                 intervals answers an interval, and SQLite has no interval type to hold one. \
                 Fold the two into a single INTERVAL literal, or apply them one after the other \
                 to a date or a timestamp."
                    .to_string(),
            ));
        }
        if *op == BinaryOperator::Plus && extract_interval_expr(left).is_some() {
            return translate_binary_op(right, op, left, schema, options, emit);
        }

        // Case 2: n * INTERVAL or INTERVAL * n on the right.
        if let Some((scalar, interval)) = scalar_times_interval(right) {
            match integer_literal_value(scalar) {
                Some(n) => {
                    match interval_shift_scaled(interval, negating, n)? {
                        Some(shift) => {
                            return shifted_interval_target(
                                left,
                                (op, right),
                                &shift,
                                schema,
                                options,
                                emit,
                            );
                        }
                        None => {
                            return Err(crate::errors::Error::forward_refusal(format!(
                                "INTERVAL '{}' notation is not supported. Use the verbose form                                  with explicit count and unit pairs, for example                                  INTERVAL '1 hour 30 minutes'.",
                                single_quoted_literal(interval.value.as_ref()).unwrap_or("...")
                            )));
                        }
                    }
                }
                None => {
                    // Runtime scalar: cannot be constant-folded into a
                    // modifier.
                    return Err(crate::errors::Error::forward_refusal("INTERVAL scaled by a runtime expression cannot be folded at translation                          time. Compute the multiplier in application code and use a plain                          INTERVAL literal, for example INTERVAL '3 days'."
                        .to_string()));
                }
            }
        }

        // Case 3: bare INTERVAL on the right.
        if let Some(interval) = extract_interval_expr(right) {
            match interval_shift(interval, negating)? {
                Some(shift) => {
                    return shifted_interval_target(
                        left,
                        (op, right),
                        &shift,
                        schema,
                        options,
                        emit,
                    );
                }
                None => {
                    // The notation was not decoded (HH:MM:SS, ISO P-form,
                    // 'ago').
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "INTERVAL '{}' notation is not supported. Use the verbose form with                          explicit count and unit pairs, for example INTERVAL '1 hour 30 minutes'.",
                        single_quoted_literal(interval.value.as_ref()).unwrap_or("...")
                    )));
                }
            }
        }
    }

    // A date or a timestamp compared with another kind takes the other's
    // text: a date the midnight of a timestamp, either the instant its wall
    // clock names in the request's zone beside a timestamptz.
    if matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    ) {
        let lk = temporal_kind_of(left, schema, options);
        let rk = temporal_kind_of(right, schema, options);
        let wider = match (lk, rk) {
            (
                Some(TemporalKind::TimestampTz),
                Some(TemporalKind::Date | TemporalKind::Timestamp),
            )
            | (
                Some(TemporalKind::Date | TemporalKind::Timestamp),
                Some(TemporalKind::TimestampTz),
            ) => Some(TemporalKind::TimestampTz),
            (Some(TemporalKind::Timestamp), Some(TemporalKind::Date))
            | (Some(TemporalKind::Date), Some(TemporalKind::Timestamp)) => {
                Some(TemporalKind::Timestamp)
            }
            _ => None,
        };
        if let Some(wider) = wider {
            let operation = format!("{left} {op} {right}");
            let zoned = (wider == TemporalKind::TimestampTz)
                .then(|| {
                    crate::impls::zone_clock::zoned_wall_clock(
                        &operation,
                        "read a wall clock in",
                        schema,
                        options,
                    )
                })
                .transpose()?;
            // A promoted infinity stays the same infinity and orders as
            // PostgreSQL's.
            let mut to_common = |side: &Expr, kind| -> Result<Expr, crate::errors::Error> {
                let translated = side.translate_with_warnings(schema, options, emit)?;
                let promoted = kind == Some(TemporalKind::Date)
                    || (kind == Some(TemporalKind::Timestamp) && zoned.is_some());
                if !promoted {
                    return Ok(translated);
                }
                crate::impls::temporal_infinity::guard(
                    &operation,
                    side,
                    translated,
                    crate::impls::temporal_infinity::InfiniteAnswer::Same,
                    schema,
                    options,
                    |translated| {
                        let local = if kind == Some(TemporalKind::Date) {
                            crate::impls::datetime_helpers::promote_date_to_midnight(translated)
                        } else {
                            translated
                        };
                        let Some(zoned) = zoned else { return Ok(local) };
                        if zoned.instant_reads_twice() && !is_replayable(side, options) {
                            return Err(reject_duplicated_operand(&operation, side));
                        }
                        Ok(zoned.instant(local))
                    },
                )
            };
            return Ok(Expr::BinaryOp {
                left: Box::new(to_common(left, lk)?),
                op: op.clone(),
                right: Box::new(to_common(right, rk)?),
            });
        }
    }

    // Every other `+`/`-` over a date, a timestamp or a time. Left alone it
    // reaches SQLite as arithmetic over the text those values are held in.
    if let Some(result) = translate_temporal_binary_op(left, op, right, schema, options, emit) {
        return result;
    }

    Ok(Expr::BinaryOp {
        left: Box::new(left.translate_with_warnings(schema, options, emit)?),
        op: op.clone(),
        right: Box::new(right.translate_with_warnings(schema, options, emit)?),
    })
}

/// Maps the operator inside `OPERATOR(pg_catalog.<op>)` to its plain spelling.
///
/// A single-segment path is accepted too, since `OPERATOR(+)` means the same
/// search-path lookup landing on the built-in operator.
fn unwrap_pg_catalog_operator(parts: &[String]) -> Option<BinaryOperator> {
    let name = match parts {
        [op] => op.as_str(),
        [schema, op] if schema.eq_ignore_ascii_case("pg_catalog") => op.as_str(),
        _ => return None,
    };
    Some(match name {
        "+" => BinaryOperator::Plus,
        "-" => BinaryOperator::Minus,
        "*" => BinaryOperator::Multiply,
        "/" => BinaryOperator::Divide,
        "%" => BinaryOperator::Modulo,
        "=" => BinaryOperator::Eq,
        "<>" | "!=" => BinaryOperator::NotEq,
        "<" => BinaryOperator::Lt,
        "<=" => BinaryOperator::LtEq,
        ">" => BinaryOperator::Gt,
        ">=" => BinaryOperator::GtEq,
        "||" => BinaryOperator::StringConcat,
        "&" => BinaryOperator::BitwiseAnd,
        "|" => BinaryOperator::BitwiseOr,
        "#" => BinaryOperator::PGBitwiseXor,
        "^" => BinaryOperator::PGExp,
        "<<" => BinaryOperator::PGBitwiseShiftLeft,
        ">>" => BinaryOperator::PGBitwiseShiftRight,
        "~" => BinaryOperator::PGRegexMatch,
        "~*" => BinaryOperator::PGRegexIMatch,
        "!~" => BinaryOperator::PGRegexNotMatch,
        "!~*" => BinaryOperator::PGRegexNotIMatch,
        _ => return None,
    })
}

fn reject_unstored_vector_reference<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    let pseudo;
    let pseudo_reference = match expr {
        Expr::Identifier(ident)
            if ident.quote_style.is_none() && options.is_variable(&ident.value) =>
        {
            return Ok(());
        }
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2
                && (parts[0].value.eq_ignore_ascii_case("NEW")
                    || parts[0].value.eq_ignore_ascii_case("OLD")) =>
        {
            pseudo = Expr::Identifier(parts[1].clone());
            Some(&pseudo)
        }
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => None,
        _ => return Ok(()),
    };
    for definition in options.column_definitions(expr, pseudo_reference) {
        let Some(definition) = definition? else { continue };
        if let ColumnDefinition::Base { column, .. } = definition
            && let Some(unstored) = UnstoredVector::declared(column.data_type(schema), schema)
        {
            return Err(unstored.refusal());
        }
        break;
    }
    Ok(())
}

/// Whether a query-free expression contains a cast.
fn cast_in_query_free_expression(expression: &Expr) -> Option<bool> {
    struct Casts {
        found: bool,
    }

    impl sqlparser::ast::Visitor for Casts {
        type Break = ();

        fn pre_visit_query(&mut self, _: &Query) -> core::ops::ControlFlow<()> {
            core::ops::ControlFlow::Break(())
        }

        fn pre_visit_expr(&mut self, expression: &Expr) -> core::ops::ControlFlow<()> {
            self.found |= matches!(expression, Expr::Cast { .. });
            core::ops::ControlFlow::Continue(())
        }
    }

    let mut casts = Casts { found: false };
    sql_traits::utils::walk::walk(expression, &mut casts).is_continue().then_some(casts.found)
}

impl crate::traits::translator::TranslatorWithContext for Expr {
    type SQLiteEntry = Expr;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        if !options.literal_casts_normalized()
            && !matches!(self, Expr::Value(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_))
            && let Some(has_cast) = cast_in_query_free_expression(self)
        {
            let normalized = options.with_literal_casts_normalized(true);
            if has_cast {
                let expression = crate::impls::scope_context::bare_literals(
                    self.clone(),
                    None,
                    schema,
                    options,
                )?;
                if expression != *self {
                    return expression.translate_with_warnings(schema, &normalized, emit);
                }
            }
            return self.translate_with_warnings(schema, &normalized, emit);
        }
        let translated = self.translate_unfinished(schema, options, emit)?;
        let translated = crate::impls::jsonb::finish(self, translated, schema, options)?;
        if let Expr::CompoundIdentifier(parts) = self
            && let [relation, column] = parts.as_slice()
            && (relation.value.eq_ignore_ascii_case("NEW")
                || relation.value.eq_ignore_ascii_case("OLD"))
            && let Some(length) =
                crate::impls::character::trigger_column_length(self, column, options)?
        {
            return crate::impls::character::assigned(translated, length, options);
        }
        Ok(translated)
    }
}

/// An expression's translation before
/// [`jsonb::finish`](crate::impls::jsonb::finish) brings a `jsonb` value to the
/// form the replica holds.
trait TranslateUnfinished {
    fn translate_unfinished<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Expr, crate::errors::Error>;
}

impl TranslateUnfinished for Expr {
    #[cfg_attr(
        not(feature = "std"),
        expect(
            clippy::too_many_lines,
            reason = "one match over every expression variant PostgreSQL writes, which \
                      `recursive` moves out of clippy's sight under std"
        )
    )]
    #[cfg_attr(feature = "std", recursive::recursive)]
    fn translate_unfinished<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Expr, crate::errors::Error> {
        if let Some(whole_row) = options.whole_row(self) {
            return whole_row.read()?.translate_with_warnings(schema, options, emit);
        }
        if let Some(trigger_row) = options.trigger_row(self) {
            return Err(trigger_row.refusal());
        }
        reject_unstored_vector_reference(self, schema, options)?;
        if let Some(read) = session_variable::translate_expr_read(self, schema, options)? {
            return Ok(read);
        }
        if let Some(rewritten) = crate::impls::enum_type::rewrite(self, schema, options)? {
            return rewritten.translate_with_warnings(schema, options, emit);
        }
        Ok(match self {
            // PostgreSQL's other spellings of a string literal have no SQLite
            // form: `$$hello$$` reads there as a parameter named `$hello$`,
            // which stored NULL in silence, and `E'a\nb'`, `$tag$x$tag$` and
            // `N'abc'` were syntax errors at apply.
            Expr::Value(ValueWithSpan { value, span })
                if postgres_string_literal_text(value).is_some() =>
            {
                let text = postgres_string_literal_text(value).unwrap_or_default();
                Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(text), span: *span })
            }
            Expr::Function(func) => {
                if let Some(keyed) =
                    crate::impls::interval::keys::function(func, schema, options, emit)?
                {
                    keyed
                } else {
                    refuse_scaled_average(func, schema, options)?;
                    func.translate_with_warnings(schema, options, emit)?
                }
            }
            Expr::In { expr: operand, target: InTarget::List(list), negated, global } => {
                if let [item] = list.as_slice()
                    && let Some((operand, item)) =
                        character_comparison_operands(operand, item, schema, options, emit)?
                {
                    return Ok(Expr::BinaryOp {
                        left: Box::new(operand),
                        op: if *negated { BinaryOperator::NotEq } else { BinaryOperator::Eq },
                        right: Box::new(item),
                    });
                }
                let mut has_character =
                    crate::impls::character::is_character(operand, schema, options)?;
                if !has_character {
                    for item in list {
                        if crate::impls::character::is_character(item, schema, options)? {
                            has_character = true;
                            break;
                        }
                    }
                }
                if has_character {
                    return translate_character_in(
                        operand, list, *negated, *global, schema, options, emit,
                    );
                }
                if crate::impls::expression_type::is_interval_typed(operand, schema, options) {
                    use crate::impls::interval::keys;
                    let mut key = |side: &Expr| {
                        keys::operand_key(
                            side,
                            "=",
                            operand,
                            keys::BareLiterals::AsInterval,
                            schema,
                            options,
                            emit,
                        )
                    };
                    let operand_key = key(operand)?;
                    let keys =
                        list.iter().map(key).collect::<Result<Vec<_>, crate::errors::Error>>()?;
                    return Ok(Expr::In {
                        expr: Box::new(operand_key),
                        target: InTarget::List(keys),
                        negated: *negated,
                        global: *global,
                    });
                }
                rebuild(|| {
                    let scale = scale_of(operand, schema, options).filter(|scale| *scale > 0);
                    Ok::<Expr, crate::errors::Error>(Expr::In {
                        expr: Box::new(operand.translate_with_warnings(schema, options, emit)?),
                        target: InTarget::List(
                            list.iter()
                                .map(|item| {
                                    let v = scale_or_translate(item, scale, schema, options, emit)?;
                                    if scale.is_none() {
                                        convert_beside_column_expr(
                                            operand, v, item, schema, options,
                                        )
                                    } else {
                                        Ok(v)
                                    }
                                })
                                .collect::<Result<Vec<_>, crate::errors::Error>>()?,
                        ),
                        negated: *negated,
                        global: *global,
                    })
                })?
            }
            Expr::Between { expr: operand, negated, low, high } => {
                let operand_character =
                    crate::impls::character::is_character(operand, schema, options)?;
                let low_character = crate::impls::character::is_character(low, schema, options)?;
                let high_character = crate::impls::character::is_character(high, schema, options)?;
                if operand_character || low_character || high_character {
                    let is_text = |value: &Expr| {
                        Ok::<_, crate::errors::Error>(
                            crate::impls::expression_type::type_name(value, schema, options)?
                                .is_some_and(|name| name.eq_ignore_ascii_case("text")),
                        )
                    };
                    let operand_text = is_text(operand)?;
                    let low_text = operand_text || is_text(low)?;
                    let high_text = operand_text || is_text(high)?;
                    let translated = operand.translate_with_warnings(schema, options, emit)?;
                    let translated_low = low.translate_with_warnings(schema, options, emit)?;
                    let translated_high = high.translate_with_warnings(schema, options, emit)?;
                    if operand_character {
                        let bound = |value: Expr, character: bool, text: bool| {
                            if character || !text {
                                crate::impls::character::text(value)
                            } else {
                                value
                            }
                        };
                        return Ok(Expr::Between {
                            expr: Box::new(crate::impls::character::text(translated)),
                            negated: *negated,
                            low: Box::new(bound(translated_low, low_character, low_text)),
                            high: Box::new(bound(translated_high, high_character, high_text)),
                        });
                    }
                    let bound = |value: Expr, character: bool, text: bool| {
                        if character && text {
                            crate::impls::character::text(value)
                        } else if character {
                            crate::impls::character::collated(value)
                        } else {
                            value
                        }
                    };
                    return Ok(Expr::Between {
                        expr: Box::new(translated),
                        negated: *negated,
                        low: Box::new(bound(translated_low, low_character, low_text)),
                        high: Box::new(bound(translated_high, high_character, high_text)),
                    });
                }
                if crate::impls::expression_type::is_interval_typed(operand, schema, options) {
                    use crate::impls::interval::keys;
                    let mut key = |side: &Expr, operator: &str| {
                        keys::operand_key(
                            side,
                            operator,
                            operand,
                            keys::BareLiterals::AsInterval,
                            schema,
                            options,
                            emit,
                        )
                    };
                    let operand_key = key(operand, ">=")?;
                    let low_key = key(low, ">=")?;
                    let high_key = key(high, "<=")?;
                    return Ok(Expr::Between {
                        expr: Box::new(operand_key),
                        negated: *negated,
                        low: Box::new(low_key),
                        high: Box::new(high_key),
                    });
                }
                rebuild(|| {
                    let scale = scale_of(operand, schema, options).filter(|scale| *scale > 0);
                    let low_v = scale_or_translate(low, scale, schema, options, emit)?;
                    let high_v = scale_or_translate(high, scale, schema, options, emit)?;
                    let (low_v, high_v) = if scale.is_none() {
                        (
                            convert_beside_column_expr(operand, low_v, low, schema, options)?,
                            convert_beside_column_expr(operand, high_v, high, schema, options)?,
                        )
                    } else {
                        (low_v, high_v)
                    };
                    Ok::<Expr, crate::errors::Error>(Expr::Between {
                        expr: Box::new(operand.translate_with_warnings(schema, options, emit)?),
                        negated: *negated,
                        low: Box::new(low_v),
                        high: Box::new(high_v),
                    })
                })?
            }
            Expr::BinaryOp { left, op, right } => {
                translate_binary_op(left, op, right, schema, options, emit)?
            }
            Expr::Cast { expr, data_type, format, .. } => {
                let declared = crate::impls::type_kind::written_type(data_type, schema);
                let type_kind = TypeKind::of(declared.as_ref(), schema);
                let character_limit = if matches!(type_kind, TypeKind::VarChar { .. }) {
                    super::data_type::character_length(declared.as_ref(), schema)?
                } else {
                    None
                };
                let translated_character_type =
                    if matches!(type_kind, TypeKind::Char { .. } | TypeKind::VarChar { .. }) {
                        Some(data_type.translate_with_warnings(schema, options, emit)?)
                    } else {
                        None
                    };
                let translated = rebuild(|| {
                    // A cast over the caller's identity, which the replica's
                    // function answers without one. Checked before the vector
                    // and numeric paths, since the pattern decides the shape
                    // rather than the type written over it.
                    if let Some(paired) =
                        session_variable::translate_cast(expr, data_type, schema, options)?
                    {
                        return Ok(paired);
                    }
                    if type_kind == TypeKind::Jsonb && format.is_none() {
                        return crate::impls::jsonb::cast_operand(expr, || {
                            expr.translate_with_warnings(schema, options, emit)
                        });
                    }
                    if format.is_none()
                        && let Some(distributed) =
                            crate::impls::translator_impls::array::distribute_array_cast(
                                expr, data_type, schema,
                            )
                    {
                        return distributed.translate_with_warnings(schema, options, emit);
                    }
                    if crate::impls::translator_impls::vector::stored_vector(
                        crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                        schema,
                    )?
                    .is_some()
                    {
                        let translated = expr.translate_with_warnings(schema, options, emit)?;
                        return Ok(simple_function_expr("vec_f32", vec![translated], None));
                    }
                    // PG `'...'::uuid` under Blob representation: lower to the
                    // same text-to-blob expression used for INSERT/UPDATE
                    // wraps. Without this branch the cast
                    // would emit invalid `'...'::BLOB`
                    // SQLite syntax via the generic Cast path.
                    if type_kind == TypeKind::Uuid
                        && crate::impls::translator_impls::uuid::is_blob_uuid_representation(
                            options,
                        )
                    {
                        let translated = expr.translate_with_warnings(schema, options, emit)?;
                        // A uuid cast to uuid is the same 16 bytes, which
                        // the text conversion would read as text.
                        if crate::impls::translator_impls::json_value::is_uuid_blob(
                            expr, schema, options,
                        ) {
                            return Ok(translated);
                        }
                        // The literal wrapper validates and canonicalises, and
                        // passes anything else through, so the cast and the
                        // INSERT path accept and refuse exactly the same set.
                        let wrapped =
                            crate::impls::translator_impls::uuid::maybe_wrap_text_uuid_literal(
                                translated.clone(),
                                options,
                            )?;
                        return Ok(if wrapped == translated {
                            crate::impls::translator_impls::uuid::make_uuid_conversion_call(
                                translated, options,
                            )
                        } else {
                            wrapped
                        });
                    }
                    // PG `'\x00ff'::bytea` is two bytes, and the text it
                    // is written as is six characters, which is what the
                    // generic cast path stored: measured, `hex(raw)` then
                    // answered 5C7830306666 where the server answers 00FF.
                    // The literal decodes here, the same way it does at a
                    // bytea column position.
                    if type_kind == TypeKind::Bytea {
                        let translated = expr.translate_with_warnings(schema, options, emit)?;
                        return crate::impls::shared_helpers::convert_bytea_hex_literal(translated);
                    }
                    // SQLite's CAST('Infinity' AS REAL) answers 0.0.
                    if let Some(special) = crate::impls::shared_helpers::float_special_value(
                        declared.as_ref(),
                        schema,
                        expr,
                    ) {
                        return special;
                    }
                    if type_kind == TypeKind::Interval
                        && matches!(
                            expr.as_ref(),
                            Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(_), .. })
                        )
                    {
                        return crate::impls::shared_helpers::normalize_interval_literal_expr(
                            expr.as_ref().clone(),
                            data_type,
                            schema,
                        );
                    }
                    // A temporal literal is validated and normalised where it
                    // is written, since the column holds the text itself.
                    if let Some(kind) =
                        crate::impls::temporal_literals::temporal_literal_kind(&type_kind)
                        && matches!(
                            expr.as_ref(),
                            Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(_), .. })
                        )
                    {
                        let normalized =
                            crate::impls::shared_helpers::normalize_temporal_literal_expr(
                                kind,
                                expr.as_ref().clone(),
                                Some(crate::impls::shared_helpers::ZoneSite { schema, options }),
                            )?;
                        return normalized.translate_with_warnings(schema, options, emit);
                    }
                    // A string literal cast to an array type stores PG array
                    // syntax in the JSON column; every
                    // later json_extract then errors with
                    // "malformed JSON". Use an ARRAY[...] constructor instead.
                    if matches!(type_kind, TypeKind::Array(_))
                        && single_quoted_literal(expr).is_some()
                    {
                        return Err(crate::errors::Error::forward_refusal(format!(
                            "a string literal cannot be cast to {data_type}: the replica \
                             stores arrays as JSON and has no way to parse PostgreSQL \
                             array syntax. Use an ARRAY[...] constructor instead."
                        )));
                    }
                    // '...'::uuid under Text representation: validate and
                    // canonicalize.
                    if type_kind == TypeKind::Uuid
                        && matches!(
                            options.get_uuid_representation(),
                            Some(crate::traits::UuidRepresentation::Text)
                        )
                    {
                        let translated = expr.translate_with_warnings(schema, options, emit)?;
                        return crate::impls::translator_impls::uuid::maybe_canonicalize_text_uuid_literal(translated);
                    }
                    // SQLite has no cast format, so a `FORMAT` clause cannot be
                    // honored and cloning it through produced SQL SQLite
                    // rejects at parse time.
                    if let Some(format) = format {
                        return Err(crate::errors::Error::forward_refusal(format!(
                            "CAST(... AS {data_type} FORMAT {format}) is not supported in SQLite, \
                                     which has no cast format clause. Format the value with strftime() or \
                                     printf() instead."
                        )));
                    }
                    if type_kind == TypeKind::Boolean {
                        return translate_boolean_cast(expr, schema, options, emit);
                    }
                    if let Some(scaled) = scaled_numeric(
                        crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                        schema,
                    ) {
                        let (_, scale) = scaled?;
                        return translate_numeric_cast(expr, scale, schema, options, emit);
                    }
                    // A cast to a temporal type or to text answers the text
                    // PostgreSQL answers for the pair.
                    let temporal_target =
                        crate::impls::temporal_literals::temporal_literal_kind(&type_kind);
                    let text_target = matches!(
                        type_kind,
                        TypeKind::Text | TypeKind::Char { .. } | TypeKind::VarChar { .. }
                    );
                    if temporal_target.is_some() || text_target {
                        use crate::impls::temporal_casts as casts;
                        let source_kind =
                            casts::cast_source_kind(expr, schema, options).ok().flatten();
                        let awareness =
                            crate::impls::timezone::timestamp_awareness(expr, schema, options)
                                .ok()
                                .flatten();
                        // A cast this translation cannot settle by kind reads
                        // a timestamptz as the request's zone answers it.
                        let cast = format!("{expr}::{data_type}");
                        if source_kind.is_none() && awareness.is_none() {
                            crate::impls::zone_clock::unsettled_operand_refusal(
                                &cast, expr, schema, options,
                            )?;
                        }
                        if let Some(kind) = temporal_target {
                            crate::impls::shared_helpers::temporal_precision_replay_refusal(
                                expr,
                                declared.as_ref(),
                                schema,
                                options,
                            )?;
                            if source_kind.is_none()
                                && awareness.is_none()
                                && crate::impls::shared_helpers::is_integral_expression(
                                    expr, schema, options,
                                )?
                            {
                                return Err(casts::integer_cast_refusal(kind));
                            }
                            let translated = expr.translate_with_warnings(schema, options, emit)?;
                            // A kind change rewrites the text into the target
                            // kind's form, or refuses the pair.
                            if let Some(source) = source_kind
                                && let Some(rewritten) = casts::translate_temporal_kind_cast(
                                    kind,
                                    source,
                                    &translated,
                                    expr,
                                    &cast,
                                    schema,
                                    options,
                                )?
                            {
                                return Ok(rewritten);
                            }
                            // SQLite's date functions read text of unknown
                            // kind, either infinity kept.
                            if source_kind.is_none()
                                && awareness.is_none()
                                && let Some(read) = casts::temporal_text_reader(kind)
                            {
                                casts::warn_text_read_by_date_functions(
                                    expr, data_type, options, emit,
                                );
                                let read = match kind {
                                    crate::impls::temporal_literals::TemporalLiteralKind::Time {
                                        ..
                                    } => read(translated),
                                    _ => {
                                        crate::impls::temporal_infinity::text_guard(
                                            &cast,
                                            (self, expr),
                                            translated,
                                            schema,
                                            options,
                                            |operand| Ok(read(operand)),
                                        )?
                                    }
                                };
                                return Ok(crate::impls::shared_helpers::round_column_text(
                                    kind, read,
                                ));
                            }
                            // A timestamptz read as a wall clock answers from
                            // the request's zone.
                            let zoned = crate::impls::zone_clock::conversion_wall_clock(
                                kind, awareness, &cast, schema, options,
                            )?;
                            let converted = crate::impls::shared_helpers::convert_temporal_value(
                                kind,
                                translated,
                                awareness,
                                zoned,
                                Some(expr),
                                Some(&cast),
                                Some(crate::impls::shared_helpers::ZoneSite { schema, options }),
                            )?;
                            if matches!(converted, Expr::Function(_)) {
                                return Ok(converted);
                            }
                            return Ok(Expr::Cast {
                                expr: Box::new(converted),
                                data_type: data_type
                                    .translate_with_warnings(schema, options, emit)?,
                                format: None,
                                kind: CastKind::Cast,
                            });
                        }
                        // A cast to text of a timestamptz answers PostgreSQL's
                        // output form, the zone's wall clock with its offset.
                        if text_target
                            && awareness == Some(crate::impls::timezone::TimestampAwareness::Aware)
                        {
                            let zoned = crate::impls::zone_clock::zoned_wall_clock(
                                &cast,
                                "read the wall clock of",
                                schema,
                                options,
                            )?;
                            let translated = expr.translate_with_warnings(schema, options, emit)?;
                            return crate::impls::zone_clock::timestamptz_text_form(
                                zoned, translated, expr, &cast, schema, options,
                            );
                        }
                    }
                    let translated_type = if let Some(translated_type) = translated_character_type {
                        translated_type
                    } else {
                        data_type.translate_with_warnings(schema, options, emit)?
                    };
                    if matches!(translated_type, sqlparser::ast::DataType::Text)
                        && !matches!(type_kind, TypeKind::Char { .. })
                        && crate::impls::character::is_character(expr, schema, options)?
                    {
                        return Ok(crate::impls::character::text(
                            expr.translate_with_warnings(schema, options, emit)?,
                        ));
                    }
                    // A NUMERIC value cast to text must render the decimal
                    // PostgreSQL renders, not the stored minor-unit integer
                    // nor SQLite's shortest text of a float.
                    if matches!(translated_type, sqlparser::ast::DataType::Text)
                        && let Some(text) =
                            crate::impls::shared_helpers::NumericText::of(expr, schema, options)
                    {
                        let translated_expr =
                            expr.translate_with_warnings(schema, options, emit)?;
                        if !crate::impls::replay::is_replayable(&translated_expr, options) {
                            return Err(crate::impls::replay::reject_duplicated_operand(
                                "CAST(... AS TEXT) over a NUMERIC value",
                                &translated_expr,
                            ));
                        }
                        return Ok(text.render(&translated_expr));
                    }
                    // A value held as minor units cast to an integer type
                    // is the value rounded, which is what PostgreSQL's
                    // numeric-to-integer cast answers: `1.50::int` is 2,
                    // where casting the stored count gave 150.
                    if matches!(translated_type, sqlparser::ast::DataType::Integer(_))
                        && let Some(scale) = scale_of(expr, schema, options).filter(|s| *s > 0)
                    {
                        let translated = expr.translate_with_warnings(schema, options, emit)?;
                        return Ok(crate::impls::shared_helpers::rescale_minor_units(
                            translated, scale, 0,
                        ));
                    }
                    // Cast to a float type, the value divides by its factor as
                    // a real: `1.50::float8` is 1.5, where casting the stored
                    // count gave 150.
                    if matches!(translated_type, sqlparser::ast::DataType::Real)
                        && let Some(scale) = scale_of(expr, schema, options).filter(|s| *s > 0)
                    {
                        let translated = expr.translate_with_warnings(schema, options, emit)?;
                        return Ok(Expr::Nested(Box::new(Expr::BinaryOp {
                            left: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
                                left: Box::new(translated),
                                op: BinaryOperator::Multiply,
                                right: Box::new(number_literal("1.0")),
                            }))),
                            op: BinaryOperator::Divide,
                            right: Box::new(number_literal(&10_i128.pow(scale).to_string())),
                        })));
                    }
                    // A boolean rendered as text reads `true` or `false` in
                    // PostgreSQL, and the translated integer would give `1`.
                    if matches!(translated_type, sqlparser::ast::DataType::Text)
                        && is_boolean_expression(expr, schema, options)?
                    {
                        return render_boolean_as_text(expr, schema, options, emit);
                    }
                    // A uuid stored as its 16 bytes renders its text, where
                    // the cast would answer the raw bytes.
                    if matches!(translated_type, sqlparser::ast::DataType::Text)
                        && let Some(text) = uuid_as_text(expr, schema, options, emit)?
                    {
                        return Ok(text);
                    }
                    // SQLite only accepts the `CAST(x AS type)` spelling, not
                    // PostgreSQL's `x::type` operator nor TRY_CAST / SAFE_CAST,
                    // so force `CastKind::Cast` regardless
                    // of how the source wrote it.
                    Ok(Expr::Cast {
                        expr: Box::new(expr.translate_with_warnings(schema, options, emit)?),
                        data_type: translated_type,
                        format: None,
                        kind: CastKind::Cast,
                    })
                })?;
                match type_kind {
                    TypeKind::Char { .. } => {
                        if let Some(length) =
                            crate::impls::character::declared_length(declared.as_ref(), schema)
                        {
                            crate::impls::character::padded(translated, length)
                        } else {
                            crate::impls::character::collated(translated)
                        }
                    }
                    _ => {
                        match character_limit {
                            Some(length) => {
                                simple_function_expr(
                                    "substr",
                                    vec![
                                        translated,
                                        number_literal("1"),
                                        number_literal(&length.to_string()),
                                    ],
                                    None,
                                )
                            }
                            None => translated,
                        }
                    }
                }
            }
            Expr::AtTimeZone { timestamp, time_zone } => {
                translate_at_time_zone(timestamp, time_zone, schema, options, emit)?
            }
            // UNKNOWN is rewritten as a NULL check on the boolean expression
            // result.
            Expr::IsUnknown(inner) => {
                is_null(inner.translate_with_warnings(schema, options, emit)?)
            }
            Expr::IsNotUnknown(inner) => {
                is_not_null(inner.translate_with_warnings(schema, options, emit)?)
            }
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                let is_not_distinct = matches!(self, Expr::IsNotDistinctFrom(..));
                if let (Some(left_row), Some(right_row)) =
                    (options.trigger_row(left), options.trigger_row(right))
                {
                    return left_row
                        .distinct(&right_row, is_not_distinct, schema)?
                        .translate_with_warnings(schema, options, emit);
                }
                translate_distinct_comparison(left, right, is_not_distinct, schema, options, emit)?
            }
            Expr::Like { negated, any, kind: LikeKind::Like, expr, pattern, escape_char } => {
                rebuild(|| -> Result<Expr, crate::errors::Error> {
                    let translated_escape = escape_char
                        .as_deref()
                        .map(|escape| escape.translate_with_warnings(schema, options, emit))
                        .transpose()?
                        .map(Box::new);
                    let escape = sqlite_like_escape(translated_escape);
                    reject_quantified_pattern_all(pattern, "LIKE")?;
                    if *any {
                        return quantified_pattern_match(
                            expr, pattern, escape, *negated, schema, options, emit,
                        );
                    }
                    Ok(Expr::Like {
                        negated: *negated,
                        any: *any,
                        kind: LikeKind::Like,
                        expr: Box::new(expr.translate_with_warnings(schema, options, emit)?),
                        pattern: Box::new(pattern.translate_with_warnings(schema, options, emit)?),
                        escape_char: escape,
                    })
                })?
            }
            Expr::ILike { negated, any, expr, pattern, escape_char } => {
                rebuild(|| -> Result<Expr, crate::errors::Error> {
                    let translated_expr = expr.translate_with_warnings(schema, options, emit)?;
                    let translated_pattern =
                        pattern.translate_with_warnings(schema, options, emit)?;
                    let escape = sqlite_like_escape(lowered_ilike_escape(escape_char.as_deref())?);
                    reject_quantified_pattern_all(pattern, "ILIKE")?;
                    let fold = case_fold::fold_function(
                        case_fold::Case::Lower,
                        self,
                        &[expr.as_ref(), pattern.as_ref()],
                        schema,
                        options,
                    )?;
                    let subject = simple_function_expr(fold, vec![translated_expr], None);
                    if *any {
                        return Ok(array::pattern_matches_any_element_folded(
                            subject,
                            translated_pattern,
                            escape,
                            *negated,
                            fold,
                        ));
                    }
                    Ok(Expr::Like {
                        negated: *negated,
                        any: false,
                        kind: LikeKind::Like,
                        expr: Box::new(subject),
                        pattern: Box::new(simple_function_expr(
                            fold,
                            vec![translated_pattern],
                            None,
                        )),
                        escape_char: escape,
                    })
                })?
            }
            Expr::Extract { field, expr, .. } => {
                translate_extract(field, expr, schema, options, emit)?
            }
            Expr::Trim { expr, trim_where, trim_what, trim_characters } => {
                translate_trim(
                    expr,
                    *trim_where,
                    trim_what.as_deref(),
                    trim_characters.as_deref(),
                    schema,
                    options,
                    emit,
                )?
            }
            Expr::Ceil { expr, .. } => {
                translate_integral_rounding(expr, RoundingDirection::Up, schema, options, emit)?
            }
            Expr::Floor { expr, .. } => {
                translate_integral_rounding(expr, RoundingDirection::Down, schema, options, emit)?
            }
            Expr::Position { expr, r#in } => translate_position(expr, r#in, schema, options, emit)?,
            Expr::Substring { expr, substring_from, substring_for, .. } => {
                translate_substring(
                    expr,
                    substring_from.as_deref(),
                    substring_for.as_deref(),
                    schema,
                    options,
                    emit,
                )?
            }
            Expr::Overlay { expr, overlay_what, overlay_from, overlay_for } => {
                translate_overlay(
                    expr,
                    overlay_what,
                    overlay_from,
                    overlay_for.as_deref(),
                    schema,
                    options,
                    emit,
                )?
            }
            Expr::TypedString(typed_string) => {
                rebuild(|| -> Result<Expr, crate::errors::Error> {
                    let declared =
                        crate::impls::type_kind::written_type(&typed_string.data_type, schema);
                    let type_kind = TypeKind::of(declared.as_ref(), schema);
                    if type_kind == TypeKind::Jsonb
                        && let Some(document) =
                            crate::impls::jsonb::document_literal(&typed_string.value.value)
                    {
                        return document;
                    }
                    // A literal of a named temporal type is the type's own
                    // value, so it takes the column-write normalisation.
                    if let Some(kind) =
                        crate::impls::temporal_literals::temporal_literal_kind(&type_kind)
                    {
                        return crate::impls::shared_helpers::normalize_temporal_literal_expr(
                            kind,
                            Expr::Value(typed_string.value.clone()),
                            Some(crate::impls::shared_helpers::ZoneSite { schema, options }),
                        );
                    }
                    Ok(Expr::Cast {
                        expr: Box::new(Expr::Value(typed_string.value.clone())),
                        data_type: typed_string
                            .data_type
                            .translate_with_warnings(schema, options, emit)?,
                        format: None,
                        kind: sqlparser::ast::CastKind::Cast,
                    })
                })?
            }
            Expr::Prefixed { value, .. } => value.translate_with_warnings(schema, options, emit)?,
            Expr::Collate { expr, collation } => {
                rebuild(|| -> Result<Expr, crate::errors::Error> {
                    Ok(Expr::Collate {
                        expr: Box::new(expr.translate_with_warnings(schema, options, emit)?),
                        collation: sqlite_collation(collation)?,
                    })
                })?
            }
            Expr::Interval(interval) => {
                let field_str =
                    interval.leading_field.as_ref().map_or(String::new(), |f| format!(" {f}"));
                return Err(crate::errors::Error::forward_refusal(format!(
                    "INTERVAL{field_str} expressions are not supported in SQLite. \
                         Use SQLite date modifiers instead: \
                         date('now', '-7 days'), datetime('now', '+1 hour'), etc."
                )));
            }
            Expr::IsNormalized { .. } => {
                return Err(crate::errors::Error::forward_refusal("IS NORMALIZED (Unicode normalization check) is not supported in SQLite. \
                         Consider using application-level normalization with ICU or a similar library."
                    .to_string()));
            }
            Expr::AnyOp { left, compare_op, right, .. } => {
                let left_interval =
                    crate::impls::expression_type::is_interval_typed(left, schema, options);
                if matches!(compare_op, BinaryOperator::Eq) && left_interval {
                    return interval_any_all(left, right, false, schema, options, emit);
                }
                if matches!(compare_op, BinaryOperator::Eq) {
                    return translate_any_all_to_in(left, right, false, schema, options, emit);
                }
                if left_interval && comparison_operator_display(compare_op).is_some() {
                    return interval_ordered_any_all(
                        left,
                        compare_op,
                        right,
                        Quantifier::Any,
                        schema,
                        options,
                        emit,
                    );
                }
                translate_quantified_operation(
                    left,
                    compare_op,
                    right,
                    Quantifier::Any,
                    schema,
                    options,
                    emit,
                )?
            }
            Expr::AllOp { left, compare_op, right } => {
                let left_interval =
                    crate::impls::expression_type::is_interval_typed(left, schema, options);
                if matches!(compare_op, BinaryOperator::NotEq) && left_interval {
                    return interval_any_all(left, right, true, schema, options, emit);
                }
                if matches!(compare_op, BinaryOperator::NotEq) {
                    return translate_any_all_to_in(left, right, true, schema, options, emit);
                }
                if left_interval && comparison_operator_display(compare_op).is_some() {
                    return interval_ordered_any_all(
                        left,
                        compare_op,
                        right,
                        Quantifier::All,
                        schema,
                        options,
                        emit,
                    );
                }
                translate_quantified_operation(
                    left,
                    compare_op,
                    right,
                    Quantifier::All,
                    schema,
                    options,
                    emit,
                )?
            }
            Expr::IsJson { expr, kind, unique_keys, negated } => {
                translate_is_json(expr, *kind, *unique_keys, *negated, schema, options, emit)?
            }
            Expr::Array(Array { elem, .. }) => {
                translate_array_literal(elem, schema, options, emit)?
            }
            Expr::CompoundFieldAccess { root, access_chain } => {
                translate_compound_field_access(root, access_chain, schema, options, emit)?
            }
            Expr::SimilarTo { .. } => {
                return Err(crate::errors::Error::forward_refusal("SIMILAR TO is not supported in SQLite. \
                         Consider using LIKE for simple patterns or application-level regex matching."
                    .to_string()));
            }
            Expr::Rollup(_) | Expr::Cube(_) | Expr::GroupingSets(_) => {
                return Err(crate::errors::Error::forward_refusal(
                    "ROLLUP / CUBE / GROUPING SETS are not supported in SQLite. \
                         Restructure as separate GROUP BY queries and UNION ALL the results."
                        .to_string(),
                ));
            }
            Expr::Subquery(subquery) => {
                match helper_value(subquery, schema, options, emit)? {
                    Some(value) => value,
                    None => translate_expr_recursive::<Forward, DB>(self, schema, options, emit)?,
                }
            }
            Expr::In { expr: operand, target: InTarget::Subquery(subquery), negated, global } => {
                if crate::impls::expression_type::is_interval_typed(operand, schema, options) {
                    return Err(crate::errors::Error::forward_refusal(
                        "IN (subquery) over an interval cannot be translated: the comparison \
                         runs on the comparison key, and the subquery's result column keeps the \
                         stored text. Compare the columns against each other, or list the values \
                         in an IN list."
                            .to_string(),
                    ));
                }
                if let Some(membership) = session_variable::json_set_membership(
                    || operand.translate_with_warnings(schema, options, emit),
                    subquery,
                    *negated,
                    schema,
                    options,
                )? {
                    return Ok(membership);
                }
                match helper_membership(subquery, schema, options, emit)? {
                    Some(set) => {
                        Expr::In {
                            expr: Box::new(operand.translate_with_warnings(schema, options, emit)?),
                            target: InTarget::Subquery(Box::new(set)),
                            negated: *negated,
                            global: *global,
                        }
                    }
                    None => translate_expr_recursive::<Forward, DB>(self, schema, options, emit)?,
                }
            }
            Expr::In { target: InTarget::Table { .. }, .. } => {
                return Err(crate::errors::Error::forward_refusal(
                    "IN table and IN table_function(...) are SQLite-only syntax. Use IN (SELECT ...) with explicit output columns.",
                ));
            }
            Expr::In { target: InTarget::Unnest(_), .. } => {
                return Err(crate::errors::Error::forward_refusal(
                    "IN UNNEST (array unnesting) is not supported in SQLite. \
                         Use a subquery with a VALUES clause or a temporary table instead."
                        .to_string(),
                ));
            }
            Expr::Lambda(_) => {
                return Err(crate::errors::Error::forward_refusal(
                    "Lambda expressions are not supported in SQLite.".to_string(),
                ));
            }
            Expr::MatchAgainst { .. } => {
                return Err(crate::errors::Error::forward_refusal(
                    "MATCH...AGAINST is MySQL-specific syntax and is not supported in SQLite. \
                         Use SQLite FTS5: table MATCH 'query'."
                        .to_string(),
                ));
            }
            Expr::OuterJoin(_) => {
                return Err(crate::errors::Error::forward_refusal(
                    "Oracle outer join syntax (+) is not supported in SQLite. \
                         Use standard SQL LEFT JOIN / RIGHT JOIN syntax."
                        .to_string(),
                ));
            }
            Expr::Prior(_) => {
                return Err(crate::errors::Error::forward_refusal(
                    "PRIOR (Oracle hierarchical query syntax) is not supported in SQLite. \
                         Use recursive CTEs (WITH RECURSIVE) for hierarchical queries."
                        .to_string(),
                ));
            }
            // Not, Minus, Plus and BitwiseNot fall through and keep the
            // operator.
            Expr::UnaryOp { op, expr } => {
                if (matches!(op, UnaryOperator::Minus | UnaryOperator::PGAbs))
                    && crate::impls::expression_type::is_interval_typed(expr, schema, options)
                {
                    if *op == UnaryOperator::PGAbs {
                        return Err(crate::errors::Error::forward_refusal(
                            "function abs(interval) does not exist. SQLite's abs has no interval \
                             form, and the replica refuses rather than run it on the stored \
                             text."
                                .to_string(),
                        ));
                    }
                    return crate::impls::interval::fields::negated(expr, schema, options, emit);
                }
                rebuild(|| {
                    Ok(match op {
                        UnaryOperator::PGSquareRoot => {
                            if !options.is_math_functions_available() {
                                return Err(crate::errors::Error::forward_refusal(
                                    "|/ (square root) requires SQLITE_ENABLE_MATH_FUNCTIONS. \
                                                 Enable with .with_math_functions_available()."
                                        .to_string(),
                                ));
                            }
                            simple_function_expr(
                                "sqrt",
                                vec![expr.translate_with_warnings(schema, options, emit)?],
                                None,
                            )
                        }
                        UnaryOperator::PGCubeRoot => {
                            if !options.is_math_functions_available() {
                                return Err(crate::errors::Error::forward_refusal(
                                    "||/ (cube root) requires SQLITE_ENABLE_MATH_FUNCTIONS. \
                                                 Enable with .with_math_functions_available()."
                                        .to_string(),
                                ));
                            }
                            if !is_replayable(expr, options) {
                                return Err(reject_duplicated_operand("||/", expr));
                            }
                            let x = expr.translate_with_warnings(schema, options, emit)?;
                            cube_root_closed_form(x)
                        }
                        UnaryOperator::PGAbs => {
                            simple_function_expr(
                                "abs",
                                vec![expr.translate_with_warnings(schema, options, emit)?],
                                None,
                            )
                        }
                        UnaryOperator::PGPostfixFactorial | UnaryOperator::PGPrefixFactorial => {
                            return Err(crate::errors::Error::forward_refusal(format!(
                                "the factorial operator {op} returns exact numeric results \
                                 beyond SQLite's 64-bit integers, and SQLite has no factorial"
                            )));
                        }
                        UnaryOperator::Hash
                        | UnaryOperator::AtDashAt
                        | UnaryOperator::DoubleAt
                        | UnaryOperator::QuestionDash
                        | UnaryOperator::QuestionPipe => {
                            return Err(crate::errors::Error::forward_refusal(format!(
                                "The {op} operator is a PostgreSQL geometric operator \
                                 with no SQLite translation"
                            )));
                        }
                        _ => translate_expr_recursive::<Forward, DB>(self, schema, options, emit)?,
                    })
                })?
            }
            Expr::Case { case_token, end_token, operand, conditions, else_result } => {
                // The widest scale its non-literal arms carry is the scale
                // the literal arms are written at.
                let widest_scale = conditions
                    .iter()
                    .map(|arm| &arm.result)
                    .chain(else_result.as_deref())
                    .filter_map(|arm| scale_of(arm, schema, options))
                    .filter(|scale| *scale > 0)
                    .max();
                let translated = if let Some(scale) = widest_scale {
                    rebuild(|| {
                        Ok::<Expr, crate::errors::Error>(Expr::Case {
                            case_token: case_token.clone(),
                            end_token: end_token.clone(),
                            operand: operand
                                .as_deref()
                                .map(|e| e.translate_with_warnings(schema, options, emit))
                                .transpose()?
                                .map(Box::new),
                            conditions: conditions
                                .iter()
                                .map(|cw| {
                                    Ok(CaseWhen {
                                        condition: cw
                                            .condition
                                            .translate_with_warnings(schema, options, emit)?,
                                        result: scale_or_translate(
                                            &cw.result,
                                            Some(scale),
                                            schema,
                                            options,
                                            emit,
                                        )?,
                                    })
                                })
                                .collect::<Result<Vec<_>, crate::errors::Error>>()?,
                            else_result: else_result
                                .as_deref()
                                .map(|e| scale_or_translate(e, Some(scale), schema, options, emit))
                                .transpose()?
                                .map(Box::new),
                        })
                    })?
                } else {
                    translate_expr_recursive::<Forward, DB>(self, schema, options, emit)?
                };
                let has_character_result = conditions
                    .iter()
                    .map(|condition| &condition.result)
                    .chain(else_result.as_deref())
                    .try_fold(false, |found, result| {
                        Ok::<_, crate::errors::Error>(
                            found
                                || crate::impls::character::is_character(result, schema, options)?,
                        )
                    })?;
                let result_type = if has_character_result {
                    crate::impls::expression_type::type_name(self, schema, options)?
                } else {
                    None
                };
                let text_result = result_type.as_deref().is_some_and(|name| {
                    name.eq_ignore_ascii_case("text") || name.eq_ignore_ascii_case("varchar")
                });
                let operand_character = operand
                    .as_deref()
                    .map(|operand| crate::impls::character::is_character(operand, schema, options))
                    .transpose()?
                    .unwrap_or(false);
                let has_character_condition = operand.is_some()
                    && conditions.iter().try_fold(false, |found, condition| {
                        Ok::<_, crate::errors::Error>(
                            found
                                || crate::impls::character::is_character(
                                    &condition.condition,
                                    schema,
                                    options,
                                )?,
                        )
                    })?;
                if !has_character_result && !operand_character && !has_character_condition {
                    return Ok(translated);
                }
                let operand_text = if has_character_condition && !operand_character {
                    operand
                        .as_deref()
                        .map(|operand| {
                            crate::impls::expression_type::type_name(operand, schema, options)
                        })
                        .transpose()?
                        .flatten()
                        .is_some_and(|name| name.eq_ignore_ascii_case("text"))
                } else {
                    false
                };
                let Expr::Case {
                    case_token,
                    end_token,
                    operand: translated_operand,
                    conditions: translated_conditions,
                    else_result: translated_else,
                } = translated
                else {
                    return Ok(translated);
                };
                let conditions = conditions
                    .iter()
                    .zip(translated_conditions)
                    .map(|(source, mut translated)| {
                        let condition_character = crate::impls::character::is_character(
                            &source.condition,
                            schema,
                            options,
                        )?;
                        let condition_text = operand_character
                            && crate::impls::expression_type::type_name(
                                &source.condition,
                                schema,
                                options,
                            )?
                            .is_some_and(|name| name.eq_ignore_ascii_case("text"));
                        if (operand_character && !condition_text)
                            || (operand_text && condition_character)
                        {
                            translated.condition =
                                crate::impls::character::text(translated.condition);
                        }
                        if text_result
                            && crate::impls::character::is_character(
                                &source.result,
                                schema,
                                options,
                            )?
                        {
                            translated.result = crate::impls::character::text(translated.result);
                        }
                        Ok::<_, crate::errors::Error>(translated)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let else_result = match (else_result.as_deref(), translated_else) {
                    (Some(source), Some(translated))
                        if text_result
                            && crate::impls::character::is_character(source, schema, options)? =>
                    {
                        Some(Box::new(crate::impls::character::text(*translated)))
                    }
                    (_, translated) => translated,
                };
                let translated = Expr::Case {
                    case_token,
                    end_token,
                    operand: translated_operand.map(|operand| {
                        if operand_character {
                            Box::new(crate::impls::character::text(*operand))
                        } else {
                            operand
                        }
                    }),
                    conditions,
                    else_result,
                };
                if result_type
                    .as_deref()
                    .is_some_and(crate::impls::character::is_character_type_name)
                {
                    crate::impls::character::collated(translated)
                } else {
                    translated
                }
            }
            // All remaining variants: delegate structural recursion to shared
            // helper.
            _ => translate_expr_recursive::<Forward, DB>(self, schema, options, emit)?,
        })
    }
}

/// Translates an operand into the requested minor-unit representation.
pub(crate) fn scale_or_translate<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    scale: Option<u32>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(scale) = scale {
        if let Some(scaled) = scale_decimal_literal(expr, scale)? {
            return Ok(scaled);
        }
        // Bound parameter: emit CAST(ROUND(?1 * 10^s) AS INTEGER) so the
        // caller binds a decimal and SQLite converts to minor units.
        if is_bound_parameter(expr) {
            let translated = expr.translate_with_warnings(schema, options, emit)?;
            return Ok(scale_parameter(translated, scale));
        }
        if let Some(held) = scale_of(expr, schema, options)
            && held < scale
        {
            let translated = expr.translate_with_warnings(schema, options, emit)?;
            return Ok(rescale_minor_units(translated, held, scale));
        }
    }
    expr.translate_with_warnings(schema, options, emit)
}

/// The single-quoted string an escape names, with any `Expr::Nested`
/// parentheses peeled off.
///
/// sqlparser parses `ESCAPE <expr>`, so `ESCAPE ('#')` reaches the translator
/// wrapped in parentheses and `ESCAPE chr(35)` as a function call. Only a
/// string literal, bare or parenthesized, names an escape character this
/// translator can reason about; anything else returns `None`.
fn escape_string_literal(escape: &Expr) -> Option<(&str, Span)> {
    let current = unnest(escape);
    match current {
        Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(text), span }) => {
            Some((text.as_str(), *span))
        }
        _ => None,
    }
}

/// Lowers an `ILIKE` escape character with the operands.
///
/// The `ILIKE` rewrite folds both operands through `lower()`, so a letter
/// escape left unfolded no longer occurs in the lowered pattern and stops
/// escaping: an escaped literal becomes a live wildcard and the reverse, with
/// no error anywhere, measured on both databases under `ESCAPE 'X'`. A
/// character whose lowering is not exactly one character would shift the
/// pattern instead of escaping in it, so it is refused.
///
/// The escape must be a string literal, bare or parenthesized. A non-literal
/// expression cannot be case-folded to stay consistent with the lowered
/// pattern, so it is refused rather than left to change the result silently.
/// An empty or multi-character literal is normalized (parentheses removed) and
/// left for [`sqlite_like_escape`], which drops the empty spelling.
fn lowered_ilike_escape(
    escape_char: Option<&Expr>,
) -> Result<Option<Box<Expr>>, crate::errors::Error> {
    let Some(escape) = escape_char else { return Ok(None) };
    let Some((original, span)) = escape_string_literal(escape) else {
        return Err(crate::errors::Error::forward_refusal(
            "ILIKE ... ESCAPE cannot be translated when the escape is a non-literal expression: \
             ILIKE becomes LIKE over lower()ed operands, and an expression escape cannot be \
             case-folded to stay consistent with the lowered pattern. Use a single-character \
             string literal such as a backslash."
                .to_string(),
        ));
    };
    let mut characters = original.chars();
    let (Some(_), None) = (characters.next(), characters.next()) else {
        return Ok(Some(Box::new(Expr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(original.to_string()),
            span,
        }))));
    };

    let lowered = original.to_lowercase();
    if lowered.chars().count() != 1 {
        return Err(crate::errors::Error::forward_refusal(format!(
            "ILIKE ... ESCAPE '{original}' cannot be translated: ILIKE becomes LIKE over \
             lower()ed operands, and lowercasing this escape character changes its length, \
             which would shift the pattern instead of escaping in it. Use a caseless escape \
             character such as a backslash."
        )));
    }

    Ok(Some(Box::new(Expr::Value(ValueWithSpan {
        value: Value::SingleQuotedString(lowered),
        span,
    }))))
}

/// The escape character a translated `LIKE` carries.
///
/// PostgreSQL's `LIKE` escapes with a backslash unless the statement names
/// another character, while SQLite's has no escape character at all until one
/// is named, so `'100%' LIKE '100\%'` is true on one engine and false on the
/// other. Naming the backslash restores the PostgreSQL reading and changes
/// nothing for a pattern that holds no backslash, and it does not cost the
/// index scan that `LIKE 'abc%'` gets, measured on 3.46.0 and 3.51.1.
///
/// PostgreSQL spells "no escape character" as `ESCAPE ''`, which is what
/// SQLite's bare `LIKE` already means, so that clause is dropped rather than
/// forwarded: SQLite refuses the empty spelling with `ESCAPE expression must
/// be a single character`. A parenthesized `ESCAPE ('')` means the same and is
/// dropped too. Any other escape, a non-empty literal or a translated
/// expression such as `char(35)`, is forwarded unchanged.
fn sqlite_like_escape(escape_char: Option<Box<Expr>>) -> Option<Box<Expr>> {
    match &escape_char {
        None => {
            Some(Box::new(Expr::Value(ValueWithSpan {
                value: Value::SingleQuotedString("\\".to_string()),
                span: Span::empty(),
            })))
        }
        Some(escape) if escape_string_literal(escape).is_some_and(|(text, _)| text.is_empty()) => {
            None
        }
        Some(_) => escape_char,
    }
}

/// Maps a PostgreSQL collation name onto the SQLite collation that orders the
/// same way, and reports the names that have none.
///
/// `C` and `POSIX` are byte order collations with no locale behind them.
/// Measured on PostgreSQL 16, both sort `A,B,Zz,_z,a,b`, which is what SQLite
/// `BINARY` gives, and `pg_collation` reports both as deterministic. Every
/// other PostgreSQL name is locale dependent, so it has no SQLite counterpart
/// and no ordering this can promise.
pub(crate) fn sqlite_collation(collation: &ObjectName) -> Result<ObjectName, crate::errors::Error> {
    let name = collation
        .0
        .last()
        .and_then(ObjectNamePart::as_ident)
        .map(|ident| ident.value.to_ascii_uppercase())
        .unwrap_or_default();

    match name.as_str() {
        "BINARY" | "NOCASE" | "RTRIM" => Ok(collation.clone()),
        "C" | "POSIX" => Ok(ObjectName(vec![ObjectNamePart::Identifier(Ident::new("BINARY"))])),
        _ => {
            Err(crate::errors::Error::forward_refusal(format!(
                "COLLATE {name} is not a valid SQLite collation. SQLite only supports BINARY \
                 (default), NOCASE, and RTRIM, and PostgreSQL C and POSIX map onto BINARY. \
                 Any other PostgreSQL collation name must be dropped or replaced before \
                 translation."
            )))
        }
    }
}

/// Translate `<expr> IS [NOT] JSON [VALUE|SCALAR|ARRAY|OBJECT]` onto json1.
///
/// `json_valid` answers the unqualified and `VALUE` forms directly. The shape
/// predicates need `json_type`, which raises on malformed input, so the
/// `json_valid` guard has to be a `CASE` rather than an `AND`: SQLite does not
/// promise to short-circuit `AND`.
///
/// `WITH`/`WITHOUT UNIQUE KEYS` has no json1 equivalent. json1 keeps the last
/// of a set of duplicate keys with no way to observe that it did, so the
/// predicate is rejected rather than answered wrongly.
fn translate_is_json<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    kind: Option<JsonPredicateType>,
    unique_keys: Option<JsonKeyUniqueness>,
    negated: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(unique_keys) = unique_keys {
        return Err(crate::errors::Error::forward_refusal(format!(
            "IS JSON ... {unique_keys} is not supported in SQLite. The json1 extension keeps the \
             last of a set of duplicate object keys and offers no way to detect that it did, so \
             the uniqueness constraint cannot be checked."
        )));
    }

    let translated = expr.translate_with_warnings(schema, options, emit)?;
    let is_valid = simple_function_expr("json_valid", vec![translated.clone()], None);

    let predicate = match kind {
        // `IS JSON` and `IS JSON VALUE` both ask whether the text parses.
        None | Some(JsonPredicateType::Value) => is_valid,
        Some(shape) => {
            let type_of = simple_function_expr("json_type", vec![translated], None);
            let shape_test = match shape {
                JsonPredicateType::Array | JsonPredicateType::Object => {
                    let name = if shape == JsonPredicateType::Array { "array" } else { "object" };
                    Expr::BinaryOp {
                        left: Box::new(type_of),
                        op: BinaryOperator::Eq,
                        right: Box::new(string_literal(name)),
                    }
                }
                // Anything that is neither a container nor absent is a scalar.
                JsonPredicateType::Scalar => {
                    Expr::In {
                        expr: Box::new(type_of),
                        target: InTarget::List(vec![
                            string_literal("array"),
                            string_literal("object"),
                        ]),
                        negated: true,
                        global: false,
                    }
                }
                JsonPredicateType::Value => unreachable!("handled above"),
            };
            case_when(is_valid, shape_test, Some(boolean_literal(false)))
        }
    };

    Ok(if negated { not_predicate(predicate) } else { predicate })
}

/// Translate a compound field access chain.
///
/// A single one-based array subscript maps onto a JSON path extraction. Slices
/// and multi-step chains do not: a slice would have to rebuild an array, and a
/// nested subscript would have to re-parse the JSON text `json_extract` returns
/// for a container element.
fn translate_compound_field_access<DB: sql_traits::traits::DatabaseLike>(
    root: &Expr,
    access_chain: &[AccessExpr],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    match access_chain {
        [AccessExpr::Subscript(Subscript::Index { index })] => {
            let translated_root = root.translate_with_warnings(schema, options, emit)?;
            translate_array_subscript(translated_root, index, schema, options, emit)
        }
        [AccessExpr::Subscript(Subscript::Slice { .. })] => {
            Err(crate::errors::Error::forward_refusal("Array slice subscripting (arr[lo:hi]) is not supported in SQLite. Rebuild the \
                     slice with json_each() and json_group_array(), or slice in the application."
                .to_string()))
        }
        // Plain `a.b.c` field paths carry no subscript and need no rewriting.
        _ if !access_chain.iter().any(|a| matches!(a, AccessExpr::Subscript(_))) => {
            translate_expr_recursive::<Forward, DB>(
                &Expr::CompoundFieldAccess {
                    root: Box::new(root.clone()),
                    access_chain: access_chain.to_vec(),
                },
                schema,
                options,
                emit,
            )
        }
        _ => {
            Err(crate::errors::Error::forward_refusal("Chained subscript access is not supported in SQLite. json_extract() returns a \
                     nested element as JSON text, so a second subscript would index the text rather \
                     than the element. Extract a single level at a time."
                .to_string()))
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sqlparser::ast::{
        AccessExpr, BinaryOperator, DateTimeField, Expr, Function, FunctionArg, FunctionArgExpr,
        FunctionArgOperator, FunctionArgumentList, FunctionArguments, Ident, InTarget,
        JsonPathElem, ObjectName, ObjectNamePart, Subscript,
    };

    use super::{
        extract_query_from_tsquery, is_sqlite_fixed_offset, is_string_literal_spelling,
        normalize_at_time_zone_modifier, translate_any_all_to_in, translate_extract,
        translate_trim,
    };
    use crate::{
        impls::test_fixtures::{empty_schema, parse_expr},
        prelude::{Pg2SqliteOptions, Translator},
    };

    #[test]
    fn character_in_groups_resolves_columns_without_a_query() {
        crate::impls::test_fixtures::with_scoped_options(
            "CREATE TABLE characters (value CHAR(3), other CHAR(3))",
            "SELECT value, other FROM characters",
            |schema, options| {
                let values = [parse_expr("'a'"), parse_expr("value"), parse_expr("other")];
                let (independent, dependent) = super::character_in_groups(&values, schema, options)
                    .expect("columns resolve in the supplied scope");
                assert_eq!(independent, [&values[0]]);
                assert_eq!(dependent, [&values[1], &values[2]]);
            },
        );
    }

    #[test]
    fn character_in_groups_refuses_ambiguous_relations() {
        use alloc::sync::Arc;

        use sql_traits::{
            prelude::ParserDBDialect,
            structs::{ParserDB, ParserDBBuilder, ViewMetadata},
            traits::DatabaseLike as _,
        };

        let written = ParserDB::parse(
            &sqlparser::dialect::PostgreSqlDialect {},
            "CREATE VIEW public.visible AS SELECT 'a'::CHAR(3) AS value",
        )
        .expect("declared character view");
        let view = Arc::new(written.views().next().expect("stored view").clone());
        let schema: ParserDB = ParserDBBuilder::new("test".to_owned(), ParserDBDialect::default())
            .add_view(Arc::clone(&view), ViewMetadata::default())
            .add_view(view, ViewMetadata::default())
            .into();
        let query = crate::impls::test_fixtures::parse_query("SELECT value FROM public.visible");
        let options = Pg2SqliteOptions::default();
        let context = crate::options::TranslationContext::new(&options);
        let context = context.with_query_boundary(&query);
        let values = [parse_expr("value")];
        let error = super::character_in_groups(&values, &schema, &context)
            .expect_err("an ambiguous catalog relation must be refused");
        assert!(
            matches!(
                error,
                crate::errors::Error::LookupError(
                    sql_traits::errors::LookupError::AmbiguousTableLookup { .. }
                )
            ),
            "{error}",
        );
    }

    #[test]
    fn a_cast_or_call_is_not_a_string_literal_spelling() {
        assert!(is_string_literal_spelling(&parse_expr("'1 day'")));
        assert!(!is_string_literal_spelling(&parse_expr("id::text")));
        assert!(!is_string_literal_spelling(&parse_expr("now()")));
    }

    #[test]
    fn tsquery_extract_and_timezone_helpers_cover_literal_and_invalid_paths() {
        let tsquery = Function {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("to_tsquery"))]),
            uses_odbc_syntax: false,
            keep: None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![FunctionArg::Named {
                    name: Ident::new("query"),
                    arg: FunctionArgExpr::Expr(Expr::Value(sqlparser::ast::ValueWithSpan::from(
                        sqlparser::ast::Value::SingleQuotedString("a & b".to_string()),
                    ))),
                    operator: FunctionArgOperator::RightArrow,
                }],
                clauses: vec![],
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: vec![],
            parameters: FunctionArguments::None,
        };
        assert_eq!(extract_query_from_tsquery(&tsquery).as_deref(), Some("a & b"));

        let non_literal = Function {
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![FunctionArg::Named {
                    name: Ident::new("query"),
                    arg: FunctionArgExpr::Expr(parse_expr("param")),
                    operator: FunctionArgOperator::RightArrow,
                }],
                clauses: vec![],
            }),
            ..tsquery.clone()
        };
        assert!(extract_query_from_tsquery(&non_literal).is_none());

        assert!(!is_sqlite_fixed_offset("+0x:00"));
        assert_eq!(normalize_at_time_zone_modifier("utc+05:30").as_deref(), Some("+05:30"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn translate_extract_trim_any_and_unimplemented_branches() {
        // An unsettled operand reads as a timestamptz, which needs the
        // request's zone, so the request logs in as `app` on a UTC server.
        let schema = sql_traits::structs::ParserDB::parse(
            &sqlparser::dialect::PostgreSqlDialect {},
            "CREATE ROLE app;",
        )
        .expect("the role parses");
        let deployment = sql_traits::structs::Deployment::new("app", ["app"], [])
            .expect("a valid deployment")
            .with_default_time_zone("UTC")
            .expect("PostgreSQL accepts UTC");
        let options = crate::options::TranslationContext::from_owned(
            Pg2SqliteOptions::default().with_deployment(deployment),
        );
        let emit = &mut |_| {};

        // EXTRACT(WEEK) is the ISO week, which SQLite spells %V. %W is the
        // Sunday based one and disagrees at every year boundary.
        let week = translate_extract(
            &DateTimeField::Week(None),
            &parse_expr("created_at"),
            &schema,
            &options,
            emit,
        )
        .expect("week extract should translate");
        assert!(week.to_string().contains("'%V'"), "week must use the ISO format: {week}");

        let extracted_day_of_year = translate_extract(
            &DateTimeField::Doy,
            &parse_expr("created_at"),
            &schema,
            &options,
            emit,
        )
        .expect("doy extract should translate");
        assert!(extracted_day_of_year.to_string().contains("strftime('%j'"));

        let extracted_day_of_week = translate_extract(
            &DateTimeField::Dow,
            &parse_expr("created_at"),
            &schema,
            &options,
            emit,
        )
        .expect("dow extract should translate");
        assert!(extracted_day_of_week.to_string().contains("strftime('%w'"));

        let trimmed = translate_trim(
            &parse_expr("body"),
            None,
            None,
            Some(&[parse_expr("'x'"), parse_expr("'y'")]),
            &schema,
            &options,
            emit,
        )
        .expect("trim should translate");
        assert!(trimmed.to_string().contains("TRIM"));

        // TRIM(LEADING 'x' FROM str) → LTRIM(str, 'x')
        let ltrimmed = translate_trim(
            &parse_expr("str"),
            Some(sqlparser::ast::TrimWhereField::Leading),
            Some(&parse_expr("'x'")),
            None,
            &schema,
            &options,
            emit,
        )
        .expect("leading trim should translate");
        assert_eq!(ltrimmed.to_string(), "LTRIM(str, 'x')");

        // TRIM(TRAILING 'x' FROM str) → RTRIM(str, 'x')
        let rtrimmed = translate_trim(
            &parse_expr("str"),
            Some(sqlparser::ast::TrimWhereField::Trailing),
            Some(&parse_expr("'x'")),
            None,
            &schema,
            &options,
            emit,
        )
        .expect("trailing trim should translate");
        assert_eq!(rtrimmed.to_string(), "RTRIM(str, 'x')");

        // TRIM(BOTH 'x' FROM str) → TRIM(str, 'x')
        let btrimmed = translate_trim(
            &parse_expr("str"),
            Some(sqlparser::ast::TrimWhereField::Both),
            Some(&parse_expr("'x'")),
            None,
            &schema,
            &options,
            emit,
        )
        .expect("both trim should translate");
        assert_eq!(btrimmed.to_string(), "TRIM(str, 'x')");

        // TRIM(LEADING FROM str) - no char → LTRIM(str)
        let ltrim_no_char = translate_trim(
            &parse_expr("str"),
            Some(sqlparser::ast::TrimWhereField::Leading),
            None,
            None,
            &schema,
            &options,
            emit,
        )
        .expect("leading trim without char should translate");
        assert_eq!(ltrim_no_char.to_string(), "LTRIM(str)");

        let in_tuple = translate_any_all_to_in(
            &parse_expr("id"),
            &Expr::Tuple(vec![parse_expr("1"), parse_expr("2")]),
            false,
            &schema,
            &options,
            emit,
        )
        .expect("ANY tuple should become IN list");
        assert!(matches!(in_tuple, Expr::In { target: InTarget::List(_), .. }));

        let err = translate_any_all_to_in(
            &parse_expr("id"),
            &parse_expr("other_col"),
            false,
            &schema,
            &options,
            emit,
        )
        .expect_err("ANY over an array value should need an array representation");
        assert!(err.to_string().contains("with_array_representation"), "got: {err}");

        let access = Expr::CompoundFieldAccess {
            root: Box::new(parse_expr("payload")),
            access_chain: vec![
                AccessExpr::Subscript(Subscript::Index { index: parse_expr("1") }),
                AccessExpr::Dot(parse_expr("value")),
            ],
        };
        let chained = access
            .translate(&schema, &options)
            .expect_err("chained subscript access should be rejected");
        assert!(chained.to_string().contains("Chained subscript access"), "got: {chained}");

        let unsupported = Expr::In {
            expr: Box::new(parse_expr("id")),
            target: InTarget::Unnest(Box::new(parse_expr("arr"))),
            negated: false,
            global: false,
        };
        let err =
            unsupported.translate(&schema, &options).expect_err("unsupported expr should error");
        assert!(
            err.to_string().contains("not supported")
                || err.to_string().contains("not yet implemented")
        );

        let any_expr = Expr::AnyOp {
            left: Box::new(parse_expr("id")),
            compare_op: BinaryOperator::Eq,
            right: Box::new(Expr::Tuple(vec![parse_expr("1"), parse_expr("2")])),
            is_some: true,
        };
        let translated_any = any_expr.translate(&schema, &options).expect("ANY should translate");
        assert!(matches!(translated_any, Expr::In { target: InTarget::List(_), .. }));
    }

    #[test]
    fn translate_json_access_expression() {
        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let json_access = Expr::JsonAccess {
            value: Box::new(parse_expr("payload")),
            path: sqlparser::ast::JsonPath {
                path: vec![
                    JsonPathElem::Dot { key: "author".to_string(), quoted: false },
                    JsonPathElem::Bracket { key: parse_expr("'name'") },
                ],
            },
        };

        let translated =
            json_access.translate(&schema, &options).expect("json access should translate");
        let rendered = translated.to_string();
        assert!(
            rendered.contains("payload"),
            "expected translated value expression, got: {rendered}"
        );
        assert!(rendered.contains("author"), "expected translated JSON path, got: {rendered}");
    }
}
