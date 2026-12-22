//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `Function` type.
use sql_values::postgres::ExtractField;
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, DuplicateTreatment, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentList, FunctionArguments, Ident, ObjectName, ObjectNamePart,
    UnaryOperator, Value, ValueWithSpan, helpers::attached_token::AttachedToken,
};

use super::{
    array::{self, ArrayFunction},
    case_fold,
    helpers::{Forward, translate_window_type},
    json_value::{json_argument, json_key, json_value},
    postgis,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        datetime_helpers::{
            build_date_trunc_quarter_call, build_date_trunc_week_call,
            build_date_trunc_year_span_call, build_strftime_call, reads_offset,
        },
        expr_helpers::{case_when, is_not_null, is_null},
        function_helpers::{
            extract_exactly, integer_literal, integer_literal_value, number_literal,
            positional_arity, simple_function_expr, single_quoted_literal, string_literal,
        },
        object_name::last_ident,
        replay::{is_replayable, reject_duplicated_operand},
        session_variable,
        shared_helpers::{
            GENERATE_SERIES_UNSUPPORTED_MESSAGE, declared_in_scope, declared_type_matches,
            function_argument_exprs, is_scale_preserving_call, referenced_column_name,
            rescale_minor_units, scale_of, translate_function_arguments,
            translate_function_arguments_with,
        },
        temporal_arithmetic::{
            TemporalKind, epoch_of_temporal_difference, subsecond_timestamp_from_epoch,
            temporal_kind_of, trim_trailing_zeros,
        },
        temporal_infinity::{InfiniteAnswer, guard},
        zone_clock::{
            unsettled_operand_refusal, zoned_date_part, zoned_offset_of, zoned_wall_clock,
        },
    },
    prelude::Pg2SqliteOptions,
    traits::translator::TranslatorWithContext,
};

/// Represents a function translation result.
enum FunctionTranslation {
    /// Simple name replacement (e.g., LEAST -> MIN)
    Rename(String),
    /// Function with modified arguments (e.g., NOW() -> datetime('now'))
    WithArgs { name: String, args: Vec<Expr> },
    /// Transform to concatenation operator (CONCAT -> ||)
    ToConcatenation,
    /// Transform to concatenation with separator (CONCAT_WS)
    ToConcatenationWithSeparator,
    /// Transform date_trunc to strftime equivalent
    DateTrunc,
    /// Transform date_part('field', expr) to CAST(strftime(format, expr) AS
    /// type)
    DatePart,
    /// Transform to_char(expr, format) to strftime(mapped_format, expr)
    ToChar,
    /// Unsupported function with error message
    Unsupported(String),
    /// Transform random() to ABS(random()) / 9223372036854775807.0
    ToRandomFloat,
    /// Transform left(s, n) to substr(s, 1, n)
    ToSubstrLeft,
    /// Transform right(s, n) to substr(s, -n)
    ToSubstrRight,
    /// Transform to_timestamp(epoch) to datetime(epoch, 'unixepoch')
    ToTimestampEpoch,
    /// Transform mod(a, b) to (a % b)
    ToModulo,
    /// Transform div(a, b) to CAST(a / b AS INTEGER)
    ToIntegerDiv,
    /// `trunc(x)` and `trunc(x, n)`, scale-aware for NUMERIC columns.
    ToTrunc,
    /// Transform `encode(x, 'hex')` to `lower(hex(x))`.
    ///
    /// The fold is not decoration: PostgreSQL answers lowercase and SQLite's
    /// `hex` answers uppercase, both measured, so the bare name would change
    /// the result.
    ToLowerHex,
    /// Transform `decode(x, 'hex')` to `unhex(x)`, which needs no fold since
    /// both engines read either case.
    ToUnhex,
    /// Transform make_date/make_time/make_timestamp to a printf over the parts.
    /// `format` covers every argument except a trailing fractional-seconds
    /// one, which `fractional_seconds` marks and which is rendered separately.
    ToMakePrintf {
        format: &'static str,
        arg_count: usize,
        func_label: &'static str,
        fractional_seconds: bool,
    },
    /// `json_extract_path` and `jsonb_extract_path`, read as the `#>` chain
    /// of SQLite arrows their path spells, and their `_text` forms, read as
    /// the text `#>>` extracts.
    JsonExtractPath {
        /// The PostgreSQL function's name.
        function: &'static str,
        /// Whether the function answers text, as `#>>` does.
        text: bool,
    },
    /// Transform `jsonb_set` and `jsonb_insert` to the `json_set`,
    /// `json_replace`, or `json_insert` that matches, converting the `text[]`
    /// path to JSONPath and keeping the value typed as JSON.
    JsonSet { insert: bool },
    /// Transform `to_json` and `to_jsonb` to `json_quote`, which CONVERTS a
    /// value to JSON, keeping SQL NULL and leaving an argument that is already
    /// JSON alone.
    ToJson {
        /// The constructor a trigger's whole `NEW` or `OLD` is rewritten
        /// into, over its columns.
        whole_row: &'static str,
    },
    /// `row_to_json`, which translates for a trigger's whole `NEW` or `OLD`
    /// alone, since SQLite has no other row value.
    RowToJson,
    /// No translation needed
    PassThrough,
    /// An array function whose body is rewritten over `json_each` /
    /// `json_group_array`. See [`super::array`].
    Array(ArrayFunction),
    /// `round` emits minor units at the requested scale.
    NumericRound,
    /// `nullif` compares aligned operands and retains the first operand's
    /// scale.
    NumericNullIf,
    /// `string_agg`, whose separator argument SQLite's `group_concat` refuses
    /// to take alongside DISTINCT.
    StringAgg,
    /// `char_length`/`character_length`, which PostgreSQL defines over text
    /// alone where SQLite's `length` also accepts a blob and counts bytes.
    CharLength {
        /// The spelling as written, so the error names the function the query
        /// used.
        label: &'static str,
    },
    /// `quote_literal`/`quote_nullable`, which agree on everything but NULL.
    Quote {
        /// True for `quote_nullable`, which answers the four characters `NULL`
        /// where `quote_literal` answers SQL NULL.
        nullable: bool,
    },
    /// `json_typeof`/`jsonb_typeof`, whose answers are renamed onto SQLite's
    /// `json_type` vocabulary.
    JsonTypeof,
    /// `json_agg`/`jsonb_agg`, which nest a JSON element where
    /// `json_group_array` would quote it, and answer NULL over no rows where it
    /// answers an empty array.
    JsonAgg,
    /// `json_object_agg`/`jsonb_object_agg`, which return NULL over no rows
    /// where `json_group_object` returns `'{}'`. Wrapped in
    /// `NULLIF(json_group_object(k, v), '{}')`.
    JsonObjectAgg,
    /// `greatest`/`least`, which ignore NULL arguments where SQLite's scalar
    /// `MAX`/`MIN` return NULL as soon as one argument is NULL.
    Extremum {
        /// `MAX` for `greatest`, `MIN` for `least`.
        greatest: bool,
    },
    /// `cbrt(x)` translated to `pow(x, (1.0 / 3.0))` when math functions are
    /// available.
    ToCbrt,
    /// A reading of the session, a role or a setting, answered from the
    /// deployment.
    SessionRead(session_variable::SessionRead),
    /// `array_agg`, which answers NULL over no rows where `json_group_array`
    /// answers `'[]'`. Wrapped in `NULLIF(json_group_array(...), '[]')`.
    /// The reverse translator restores `json_agg` from this shape since the
    /// two aggregates are indistinguishable in the emitted SQL without type
    /// information.
    ArrayAgg,
    /// `bool_or`, `bool_and` and `every`, which SQLite lacks, as `max` or `min`
    /// over the operand's
    /// [`boolean_truthiness`](crate::impls::idioms::boolean_truthiness).
    BooleanAggregate {
        /// True for `bool_and` and `every`, which take `min`.
        conjunction: bool,
    },
    /// `ascii`, which answers 0 for the empty string where SQLite's `unicode`
    /// answers NULL. Lowered onto the
    /// [`ascii_code_point`](crate::impls::idioms::ascii_code_point) shape.
    AsciiCodePoint,
    /// `chr`, whose code point 0 PostgreSQL refuses while SQLite's `char`
    /// answers a one-byte NUL string that `length` then reads as empty.
    Chr,
    /// `json_build_array`, whose arguments are converted by type.
    JsonBuildArray,
    /// `json_build_object`, whose keys and values are converted by type.
    JsonBuildObject,
    /// `json_array_length`, which PostgreSQL raises over a non-array where
    /// SQLite answers 0.
    JsonArrayLength,
    /// `ceiling(x)`, which sqlparser does not parse as `Expr::Ceil`.
    /// Scale-aware for NUMERIC columns; falls back to a gated-math passthrough.
    NumericCeil,
    /// `isfinite`, whose operand is infinite only as the stored text
    /// `infinity` or `-infinity`.
    IsFinite,
    /// The local clock of now, answered from the request's zone.
    LocalClock { which: crate::impls::zone_clock::LocalClock },
    /// `lower` and `upper`, which fold by the text's collation.
    CaseFold(case_fold::Case),
}

/// Simple name-only renames: `(pg_name, sqlite_name)`.
/// Checked before the main match for a compact fast path.
///
/// `pub(crate)` so the reverse direction's inversion pin can walk it.
pub(crate) const FORWARD_RENAMES: &[(&str, &str)] = &[
    // greatest and least are NOT renames: SQLite's scalar MAX and MIN return
    // NULL when any argument is NULL. See `FunctionTranslation::Extremum`.
    // json_agg and jsonb_agg are NOT renames: a JSON column is TEXT in SQLite
    // and would be quoted rather than nested. See
    // `FunctionTranslation::JsonAgg`. json_object_agg and jsonb_object_agg are
    // NOT renames: bare json_group_object returns '{}' over an empty set while
    // PostgreSQL returns NULL. See `FunctionTranslation::JsonObjectAgg`.
    // json_typeof and jsonb_typeof are NOT renames: json_type answers over a
    // different vocabulary. See `FunctionTranslation::JsonTypeof`.
    // quote_literal and quote_nullable are NOT renames: they differ on NULL,
    // and both quote a number where SQLite's quote does not. See
    // `FunctionTranslation::Quote`.
    // char_length and character_length are NOT renames: PostgreSQL defines them
    // over text alone, while SQLite's length accepts a blob and counts its
    // bytes. See `FunctionTranslation::CharLength`.
    // string_agg is NOT a rename: SQLite takes no separator argument beside
    // DISTINCT. See `FunctionTranslation::StringAgg`.
    ("strpos", "INSTR"),
    // chr is NOT a rename: PostgreSQL refuses code point 0 where SQLite's
    // char makes a one-byte NUL string. See `FunctionTranslation::Chr`.
    // The JSON constructors are NOT renames: each argument is converted by its
    // type first. See `json_value`.
    ("btrim", "trim"),
    // jsonb_array_length is NOT a rename: SQLite answers 0 for a non-array
    // where PostgreSQL raises. See `FunctionTranslation::JsonArrayLength`.
    ("version", "sqlite_version"),
    // to_json and to_jsonb are NOT renames: `json()` reads its argument as JSON
    // where they convert a value into JSON. See `FunctionTranslation::ToJson`.
    // jsonb_set and jsonb_insert are NOT renames: their path and value
    // arguments need translating too. See `FunctionTranslation::JsonSet`.
    // jsonb_each, json_each_text, and jsonb_each_text are NOT renames: SQLite's
    // json_each exists only as a table in FROM, so a scalar rename emits
    // `no such function` at run time. The whole family is refused in the main
    // match instead.
    // ascii is NOT a rename: unicode('') answers NULL where PostgreSQL
    // answers 0. See `FunctionTranslation::AsciiCodePoint`.
];

/// Builds a NULL-ignoring `MAX`/`MIN` over `arguments`.
///
/// Each slot is a `coalesce` starting at one argument and wrapping around, so
/// a slot is NULL only when every argument is, and slot `i` is `arguments[i]`
/// itself whenever that is not NULL. The values reaching `MAX` are therefore
/// exactly the non-NULL arguments, which is PostgreSQL's rule.
///
/// A `VALUES` subquery would be shorter but cannot see the outer query's
/// columns and is rejected inside an index expression, where this form works.
fn null_ignoring_extremum(
    arguments: &[Expr],
    greatest: bool,
    label: &str,
) -> Result<Expr, crate::errors::Error> {
    let Some((first, rest)) = arguments.split_first() else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "{label} needs at least one argument"
        )));
    };

    // A single argument is already its own extremum, and SQLite's one-argument
    // `MAX` is the AGGREGATE, which would collapse the rows instead.
    if rest.is_empty() {
        return Ok(first.clone());
    }

    Ok(crate::impls::expr_helpers::null_ignoring_extremum(arguments, greatest))
}

/// Refuses an `OVER` clause on a function that is neither a window function
/// nor an aggregate.
///
/// PostgreSQL rejects such input outright, so it is not PostgreSQL, and the
/// translated call would fail in SQLite as `may not be used as a window
/// function` long after translation reported success.
fn reject_over_on_scalar(func: &Function) -> Result<(), crate::errors::Error> {
    if func.over.is_some() {
        return Err(crate::errors::Error::forward_refusal(format!(
            "{}() cannot take an OVER clause: PostgreSQL accepts OVER only on a window or \
             aggregate function, and SQLite refuses the translated call the same way. Remove \
             the OVER clause.",
            func.name
        )));
    }
    Ok(())
}

/// Rebuilds `func` as a call to `name` with the given `args`, translating the
/// parameters and `OVER` clause and carrying the rest over from `func`.
///
/// # Errors
///
/// Propagates the error an argument, parameter or window translation answers.
fn rebuilt_function<DB: sql_traits::traits::DatabaseLike>(
    name: ObjectName,
    func: Function,
    args: FunctionArguments,
    filter: Option<Box<Expr>>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    Ok(Expr::Function(Function {
        name,
        parameters: translate_function_arguments::<Forward, DB>(
            &func.parameters,
            schema,
            options,
            emit,
        )?,
        args,
        over: translate_window_type(func.over.as_ref(), schema, options, emit)?,
        filter,
        ..func
    }))
}

/// The literal field argument of a two-argument temporal call, lowercased,
/// alongside the second argument left for translation.
///
/// # Errors
///
/// Propagates the arity refusal, and the refusal a field argument that is not
/// a string literal answers.
fn literal_field_argument<'a>(
    args: &'a FunctionArguments,
    function_name: &str,
    example: &str,
) -> Result<(String, &'a Expr), crate::errors::Error> {
    let exprs = extract_exactly(args, 2, function_name)?;
    let field_str = match exprs[0] {
        Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(s), .. }) => s.to_lowercase(),
        _ => {
            return Err(crate::errors::Error::forward_refusal(format!(
                "{function_name}: the field argument must be a string literal \
                 (e.g., {function_name}({example}, timestamp))"
            )));
        }
    };
    Ok((field_str, exprs[1]))
}

/// Builds PostgreSQL's `trunc(x, n)`, which truncates toward zero, out of
/// SQLite's parts.
///
/// The shape is `CAST(round(x * 10^n, 9) AS INTEGER) / 10^n`, since a CAST to
/// INTEGER truncates toward zero for both signs.
///
/// The inner `round` absorbs binary representation noise: without it
/// `1.15 * 100` is 114.99999999999999 and `trunc(1.15, 2)` answers 1.14.
///
/// A literal scale is folded into a literal factor, keeping `pow` out of the
/// emitted SQL. A computed scale needs `pow`, which ships only under
/// `SQLITE_ENABLE_MATH_FUNCTIONS`, and is refused without it.
fn truncate_to_scale<DB: sql_traits::traits::DatabaseLike>(
    x: Expr,
    scale: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    // A literal scale outside the foldable range is refused rather than sent
    // down the computed path: `pow(10, 400)` is infinity, which reaches the
    // same wrong answer by a longer route.
    let factor = match integer_literal_value(scale) {
        Some(places) => {
            let digits = i32::try_from(places)
                .ok()
                .filter(|digits| FOLDABLE_SCALES.contains(digits))
                .ok_or_else(|| unfoldable_scale_error(places))?;
            number_literal(&literal_power_of_ten(digits))
        }
        None if options.is_math_functions_available() => {
            simple_function_expr(
                "pow",
                vec![number_literal("10"), scale.translate_with_warnings(schema, options, emit)?],
                None,
            )
        }
        None => {
            return Err(crate::errors::Error::forward_refusal("trunc(x, n) with a computed scale needs pow(), which is a math function that \
                         ships only under SQLITE_ENABLE_MATH_FUNCTIONS. Declare that build, or write the \
                         scale as a literal."
                .to_string()));
        }
    };

    let scaled = Expr::BinaryOp {
        left: Box::new(x),
        op: BinaryOperator::Multiply,
        right: Box::new(factor.clone()),
    };
    let truncated = Expr::Cast {
        expr: Box::new(simple_function_expr("round", vec![scaled, number_literal("9")], None)),
        data_type: DataType::Integer(None),
        format: None,
        kind: CastKind::Cast,
    };

    Ok(Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(truncated),
        op: BinaryOperator::Divide,
        right: Box::new(factor),
    })))
}

/// Two operands of a scale-sensitive function, brought onto one minor-unit
/// scale.
///
/// `mod` and `div` read both operands as values, so a plain number beside a
/// column held as minor units has to be multiplied up: PostgreSQL answers
/// `mod(1.50, 2)` as `1.50`, which is the stored `150 % 200`, where `150 % 2`
/// answered zero. Neither operand carrying a scale leaves both alone.
fn aligned_minor_unit_operands<DB: sql_traits::traits::DatabaseLike>(
    left: &Expr,
    right: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Expr, Expr), crate::errors::Error> {
    let left_scale = scale_of(left, schema, options).unwrap_or(0);
    let right_scale = scale_of(right, schema, options).unwrap_or(0);
    let common = left_scale.max(right_scale);
    let translated_left = left.translate_with_warnings(schema, options, emit)?;
    let translated_right = right.translate_with_warnings(schema, options, emit)?;
    if common == 0 {
        return Ok((translated_left, translated_right));
    }
    Ok((
        rescale_minor_units(translated_left, left_scale, common),
        rescale_minor_units(translated_right, right_scale, common),
    ))
}

/// A value held at `scale` minor units, rounded to a multiple of `10^digits`
/// and answered at scale 0.
///
/// One rounding, not two: rounding to whole units first and to the multiple
/// afterwards would answer 1300 for `round(1249.60, -2)` where PostgreSQL
/// answers 1200. Dividing by `10^(scale + digits)` in one step and
/// multiplying the quotient back by `10^digits` rounds exactly once.
fn round_to_multiple_of_ten(value: Expr, scale: u32, digits: u32) -> Expr {
    let quotient = rescale_minor_units(value, scale + digits, 0);
    rescale_minor_units(quotient, 0, digits)
}

/// One argument of `concat` or `concat_ws`, with a value held as minor units
/// rendered as the decimal PostgreSQL renders, and a uuid stored as its 16
/// bytes as its text.
///
/// `concat(100.00, 'x')` answers `100.00x` on the server, where the stored
/// count concatenated as `10000x`.
fn concatenated_operand<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, crate::errors::Error> {
    if let Some(text) =
        crate::impls::translator_impls::uuid::uuid_as_text(expr, schema, options, emit)?
    {
        return Ok(text);
    }
    let translated = expr.translate_with_warnings(schema, options, emit)?;
    let Some(text) = crate::impls::shared_helpers::NumericText::of(expr, schema, options) else {
        return Ok(translated);
    };
    if !is_replayable(&translated, options) {
        return Err(reject_duplicated_operand("concat over a NUMERIC value", &translated));
    }
    Ok(text.render(&translated))
}

/// `floor` of a value held as minor units, using only integer arithmetic.
///
/// `(x - (x % f + f) % f) / f` where f = `factor`.
/// `x` appears at two AST positions — only call with a non-volatile operand.
/// Result at scale 0: `floor(amount) + 1` is plain integer addition.
fn floor_numeric_of(x: Expr, factor: i64) -> Expr {
    let f = || integer_literal(factor);
    let rem = Expr::BinaryOp {
        left: Box::new(x.clone()),
        op: BinaryOperator::Modulo,
        right: Box::new(f()),
    };
    let biased = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(rem),
        op: BinaryOperator::Plus,
        right: Box::new(f()),
    }));
    let adj_rem = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(biased),
        op: BinaryOperator::Modulo,
        right: Box::new(f()),
    }));
    let numer = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(x),
        op: BinaryOperator::Minus,
        right: Box::new(adj_rem),
    }));
    Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(numer),
        op: BinaryOperator::Divide,
        right: Box::new(f()),
    }))
}

/// `ceil` of a value held as minor units, as `-floor(-x)`.
///
/// `-x` appears at two AST positions inside `floor_numeric_of` — non-volatile
/// operand only.
fn ceil_numeric_of(x: Expr, factor: i64) -> Expr {
    let neg_x = Expr::UnaryOp { op: UnaryOperator::Minus, expr: Box::new(x) };
    let floor_neg = floor_numeric_of(neg_x, factor);
    Expr::UnaryOp { op: UnaryOperator::Minus, expr: Box::new(floor_neg) }
}

/// The scales `truncate_to_scale` can fold, which are properties of the
/// destination rather than a chosen comfort.
///
/// Above 18 the `CAST(... AS INTEGER)` cannot hold `10^n` times an operand of
/// magnitude one or more and saturates at the i64 maximum, measured:
/// `trunc(1.5, 18)` answers 1.5 while `trunc(1.5, 19)` answers
/// 0.9223372036854776. Below -323 the factor is zero as a double, `1e-323`
/// being the last nonzero one, so the shape would divide by zero.
const FOLDABLE_SCALES: core::ops::RangeInclusive<i32> = -323..=18;

/// The exact decimal text of `10^digits`, for a `digits` inside
/// [`FOLDABLE_SCALES`].
///
/// Built by hand rather than with `powi`, which is a `std` method on a
/// primitive and broke the no_std build (R92). It used to stop at ten
/// fractional places, reproducing what `format!("{:.10}", ...)` had printed,
/// which made every scale below -10 a literal zero and the emitted statement a
/// division by it.
fn literal_power_of_ten(digits: i32) -> String {
    debug_assert!(FOLDABLE_SCALES.contains(&digits), "caller bounds the scale: {digits}");
    if digits >= 0 {
        let mut text = String::from("1");
        for _ in 0..digits {
            text.push('0');
        }
        text.push_str(".0000000000");
        text
    } else {
        let mut text = String::from("0.");
        for _ in 1..digits.unsigned_abs() {
            text.push('0');
        }
        text.push('1');
        text
    }
}

/// Refuses a literal scale the fold cannot serve.
fn unfoldable_scale_error(places: i64) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "trunc(x, {places}) cannot be translated. The translation multiplies by 10^{places}, \
         cuts to a whole number and divides back, which holds only for {} to {} places: above \
         that the cut saturates at the largest 64-bit integer and answers a fraction of the \
         truncation, and below it the factor is zero as a double and the emitted statement \
         divides by it. Round the value in the application, or use fewer places.",
        FOLDABLE_SCALES.start(),
        FOLDABLE_SCALES.end(),
    ))
}

/// Refuses a display scale beyond the minor-unit representation.
fn minor_unit_scale_error(function: &str, places: i64) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "PostgreSQL returns {function} at scale {places}, beyond SQLite's 18-digit minor-unit limit."
    ))
}

/// What a written function name can name.
///
/// PostgreSQL keeps the capitals of a delimited identifier, so only a spelling
/// quoting leaves alone can name a catalogue entry, and a call it resolves
/// through another schema is a different function from the built-in whose name
/// it ends with.
enum WrittenName {
    /// A name PostgreSQL resolves to the catalogue, so this crate's tables
    /// apply to it.
    Catalog(String),
    /// Delimited with a capital, so PostgreSQL resolves it to a name of its
    /// own. SQLite folds it back onto the built-in, which is why passing it
    /// through would answer with the wrong function.
    OwnName(String),
    /// Prefixed with a schema other than `pg_catalog`.
    Prefixed,
}

/// Reads what `name` can name, applying PostgreSQL's own resolution.
fn classify_written_name(name: &ObjectName) -> WrittenName {
    if let Some(catalog) = crate::impls::object_name::postgres_catalog_function_name(name) {
        return WrittenName::Catalog(catalog);
    }
    match name.0.as_slice() {
        [part] => {
            part.as_ident()
                .map_or(WrittenName::Prefixed, |last| WrittenName::OwnName(last.value.clone()))
        }
        _ => WrittenName::Prefixed,
    }
}

/// Refuses a schema-qualified call, which SQLite has no syntax for.
///
/// Not a missing function but missing syntax: even `main.abs(-1)`, naming a
/// real attached database, is a syntax error, so there is nothing to emit and
/// nothing a declaration could license. Dropping the prefix instead would
/// point the call at whatever the destination happens to have under the bare
/// name.
fn qualified_call_message(name: &ObjectName) -> String {
    format!(
        "{name}() is a schema-qualified call and SQLite has no syntax for one, not even over a \
         real attached database. Write the call unqualified, and declare the bare name with \
         with_user_defined_functions([\"...\"]) if the destination registers it."
    )
}

/// Translates a call, deciding first whether this crate may claim the written
/// name as the catalogue's.
fn translate_function<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    args: &FunctionArguments,
    options: &crate::options::TranslationContext<'_, DB>,
) -> FunctionTranslation {
    match classify_written_name(name) {
        WrittenName::Catalog(catalog) => translate_catalog_function(&catalog, args, options),
        // SQLite folds a delimited name onto the built-in, so the only honest
        // answers are a refusal or a passthrough the caller has asked for by
        // declaring the name.
        WrittenName::OwnName(written) => classify_unrecognised_function(&written, args, options),
        WrittenName::Prefixed => FunctionTranslation::Unsupported(qualified_call_message(name)),
    }
}

/// Whether the call's numeric output is emitted as minor units.
pub(crate) fn uses_minor_units<DB: sql_traits::traits::DatabaseLike>(
    function: &Function,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    let arguments = function_argument_exprs(&function.args);
    match translate_function(&function.name, &function.args, options) {
        FunctionTranslation::NumericRound | FunctionTranslation::ToTrunc => {
            arguments.first().is_some_and(|operand| scale_of(operand, schema, options).is_some())
        }
        _ => {
            arguments
                .into_iter()
                .any(|operand| scale_of(operand, schema, options).is_some_and(|scale| scale > 0))
        }
    }
}

#[allow(clippy::too_many_lines)]
fn translate_catalog_function<DB: sql_traits::traits::DatabaseLike>(
    original_name: &str,
    args: &FunctionArguments,
    options: &crate::options::TranslationContext<'_, DB>,
) -> FunctionTranslation {
    // The roles and settings a statement reads, wherever they are named. The
    // deployment says what each holds, and it applies to a query exactly as
    // it applies to a policy predicate.
    if let Some(read) = session_variable::session_read_of(original_name, args) {
        return FunctionTranslation::SessionRead(read);
    }

    // Fast path: check static rename table first.
    if let Some(&(_, target)) = FORWARD_RENAMES.iter().find(|&&(pg, _)| pg == original_name) {
        return FunctionTranslation::Rename(target.to_string());
    }

    // Array functions needing a rewritten body over `json_each`.
    if let Some(kind) = ArrayFunction::from_name(original_name) {
        return FunctionTranslation::Array(kind);
    }

    match original_name {
    // MAX and MIN over the operand's truthiness skip a NULL and answer NULL
    // over no rows, as bool_or and bool_and do.
    "bool_and" | "every" => FunctionTranslation::BooleanAggregate { conjunction: true },
    "bool_or" => FunctionTranslation::BooleanAggregate { conjunction: false },
    "gen_random_uuid" | "uuid_generate_v4" | "uuidv4" => {
        FunctionTranslation::Rename(options.get_uuid_function_name().to_string())
    }
    "uuidv7" => uuid_v7_translation(options),
    "now" | "transaction_timestamp" | "statement_timestamp" | "clock_timestamp" => {
        canonical_now_translation()
    }
    "current_timestamp" => {
        match args {
            FunctionArguments::List(list) if !list.args.is_empty() => {
                FunctionTranslation::Unsupported(
                    "CURRENT_TIMESTAMP with a precision argument rounds the instant to that many \
                     digits, and SQLite's clock has no such rounding. Write CURRENT_TIMESTAMP \
                     without a precision."
                        .to_string(),
                )
            }
            _ => canonical_now_translation(),
        }
    }
    "ts_rank" | "ts_rank_cd" => FunctionTranslation::Unsupported(
        "ts_rank/ts_rank_cd are not directly translatable to SQLite. \
         FTS5 provides bm25() for ranking, but it requires a different query structure. \
         Consider querying the FTS5 table directly: \
         SELECT *, bm25(table_fts) AS rank FROM table_fts WHERE table_fts MATCH 'query' ORDER BY rank"
            .to_string(),
    ),
    "concat" => FunctionTranslation::ToConcatenation,
    "concat_ws" => FunctionTranslation::ToConcatenationWithSeparator,
    "date_trunc" => FunctionTranslation::DateTrunc,
    // array_agg wraps json_group_array in NULLIF(..., '[]') so an empty
    // set returns NULL (PostgreSQL) rather than the literal '[]'.
    "array_agg" => {
        if array::is_json_array_representation(options) {
            FunctionTranslation::ArrayAgg
        } else {
            FunctionTranslation::Unsupported(array::representation_required_message(
                "array_agg()",
            ))
        }
    }
    // cardinality is a pure rename: json_array_length also returns 0 for an
    // empty array, matching PostgreSQL cardinality.
    "cardinality" => {
        if array::is_json_array_representation(options) {
            FunctionTranslation::Rename("json_array_length".to_string())
        } else {
            FunctionTranslation::Unsupported(array::representation_required_message(
                "cardinality()",
            ))
        }
    }
    "bit_and" | "bit_or" => FunctionTranslation::Unsupported(format!(
        "{original_name} is not supported as an aggregate in SQLite. \
         Consider loading a custom extension or rewriting with bitwise expressions."
    )),
    "var_pop" | "var_samp" | "variance" | "stddev" | "stddev_pop" | "stddev_samp"
    | "covar_pop" | "covar_samp" | "corr" => {
        classify_statistical_aggregate(original_name, options)
    }
    "regr_slope" | "regr_intercept" | "regr_r2" | "regr_avgx" | "regr_avgy"
    | "regr_sxx" | "regr_syy" | "regr_sxy" | "regr_count" => {
        FunctionTranslation::Unsupported(
            "regr_* regression aggregate functions are not supported in SQLite. \
             Consider loading a custom extension or computing regression manually."
                .to_string(),
        )
    }
    "xmlagg" => FunctionTranslation::Unsupported(
        "xmlagg is not supported in SQLite, which has no native XML type.".to_string(),
    ),
    "range_agg" | "multirange_agg" => FunctionTranslation::Unsupported(format!(
        "{original_name} is not supported in SQLite, which has no range types."
    )),
    "percentile_cont" | "percentile_disc" => FunctionTranslation::Unsupported(
        "percentile_cont/percentile_disc are not supported in SQLite. \
         They use WITHIN GROUP (ORDER BY ...) syntax which has no SQLite equivalent."
            .to_string(),
    ),
    "mode" => FunctionTranslation::Unsupported(
        "mode() WITHIN GROUP (ORDER BY ...) is not supported in SQLite. \
         There is no built-in equivalent; consider computing the mode manually."
            .to_string(),
    ),
    "split_part" => FunctionTranslation::Unsupported(
        "split_part is not supported in SQLite. \
         Consider using INSTR() and SUBSTR() to manually split strings, \
         or restructure the query to avoid string splitting."
            .to_string(),
    ),
    "regexp_replace" => FunctionTranslation::Unsupported(
        "regexp_replace is not supported in SQLite without a PCRE extension. \
         For literal string replacement, use REPLACE(string, pattern, replacement). \
         For regex support, load the SQLite REGEXP extension."
            .to_string(),
    ),
    "to_char" => FunctionTranslation::ToChar,
    "json_build_array" | "jsonb_build_array" => FunctionTranslation::JsonBuildArray,
    "chr" => FunctionTranslation::Chr,
    "json_build_object" | "jsonb_build_object" => FunctionTranslation::JsonBuildObject,
    "json_array_length" | "jsonb_array_length" => FunctionTranslation::JsonArrayLength,
    "localtimestamp" => FunctionTranslation::LocalClock {
        which: crate::impls::zone_clock::LocalClock::Timestamp,
    },
    "localtime" => FunctionTranslation::LocalClock {
        which: crate::impls::zone_clock::LocalClock::Time,
    },
    "current_date" => FunctionTranslation::LocalClock {
        which: crate::impls::zone_clock::LocalClock::Date,
    },
    "current_time" => FunctionTranslation::LocalClock {
        which: crate::impls::zone_clock::LocalClock::TimeWithZone,
    },
    "mod" => FunctionTranslation::ToModulo,
    "div" => FunctionTranslation::ToIntegerDiv,
    "trunc" | "truncate" => FunctionTranslation::ToTrunc,
    // ceiling(x) is a function call (sqlparser parses only CEIL/FLOOR as Expr variants).
    "ceiling" => FunctionTranslation::NumericCeil,
    "make_date" => FunctionTranslation::ToMakePrintf {
        format: "%04d-%02d-%02d",
        arg_count: 3,
        func_label: "make_date",
        fractional_seconds: false,
    },
    "make_time" => FunctionTranslation::ToMakePrintf {
        format: "%02d:%02d:",
        arg_count: 3,
        func_label: "make_time",
        fractional_seconds: true,
    },
    "make_timestamp" => FunctionTranslation::ToMakePrintf {
        format: "%04d-%02d-%02d %02d:%02d:",
        arg_count: 6,
        func_label: "make_timestamp",
        fractional_seconds: true,
    },
    // round over a NUMERIC needs the column's scale, so it is decided at
    // emission where the schema is in hand.
    "round" => FunctionTranslation::NumericRound,
    "nullif" => FunctionTranslation::NumericNullIf,
    // string_agg: SQLite takes no separator argument beside DISTINCT.
    "string_agg" => FunctionTranslation::StringAgg,
    // char_length / character_length: text only in PostgreSQL.
    "char_length" => FunctionTranslation::CharLength { label: "char_length" },
    "character_length" => FunctionTranslation::CharLength { label: "character_length" },
    // quote_literal / quote_nullable: they differ only on NULL.
    "quote_literal" => FunctionTranslation::Quote { nullable: false },
    "quote_nullable" => FunctionTranslation::Quote { nullable: true },
    // json_typeof / jsonb_typeof: json_type names the types differently.
    "json_typeof" | "jsonb_typeof" => FunctionTranslation::JsonTypeof,
    // json_agg / jsonb_agg: a JSON element needs parsing, not quoting.
    "json_agg" | "jsonb_agg" => FunctionTranslation::JsonAgg,
    // json_object_agg: PostgreSQL preserves duplicate keys in JSON text output,
    // matching json_group_object's behaviour. Wrapped in NULLIF(..., '{}').
    "json_object_agg" => FunctionTranslation::JsonObjectAgg,
    // jsonb_object_agg keeps the last value per duplicate key (JSONB normalises
    // to a unique-key object). SQLite's json_group_object keeps every value,
    // producing invalid JSON. No single-pass aggregate reproduces last-value
    // semantics without naming each argument twice (unsafe for volatile exprs).
    // Deduplicate before aggregating: SELECT json_group_object(k, v) FROM
    // (SELECT DISTINCT ON (k) k, v FROM t ORDER BY k) s
    "jsonb_object_agg" => FunctionTranslation::Unsupported(
        "jsonb_object_agg keeps the last value per duplicate key; SQLite's \
         json_group_object keeps every value, producing invalid JSON with duplicate \
         keys. Deduplicate the input first: SELECT json_group_object(k, v) FROM \
         (SELECT DISTINCT ON (k) k, v FROM t ORDER BY k) s"
            .to_string(),
    ),
    // greatest / least ignore NULLs, MAX / MIN do not.
    "greatest" => FunctionTranslation::Extremum { greatest: true },
    "least" => FunctionTranslation::Extremum { greatest: false },
    "lower" => FunctionTranslation::CaseFold(case_fold::Case::Lower),
    "upper" => FunctionTranslation::CaseFold(case_fold::Case::Upper),
    // ascii agrees with unicode everywhere but the empty string, where
    // PostgreSQL answers 0 and unicode answers NULL.
    "ascii" => FunctionTranslation::AsciiCodePoint,
    // to_json / to_jsonb: a conversion, not a reinterpretation.
    "to_json" => FunctionTranslation::ToJson { whole_row: "json_build_object" },
    "to_jsonb" => FunctionTranslation::ToJson { whole_row: "jsonb_build_object" },
    // jsonb_set / jsonb_insert: path and value both need converting.
    "jsonb_set" => FunctionTranslation::JsonSet { insert: false },
    "jsonb_insert" => FunctionTranslation::JsonSet { insert: true },
    // json(b)_extract_path(j, keys...) -> j -> '$."k1"' -> '$."k2"'
    "json_extract_path" => {
        FunctionTranslation::JsonExtractPath { function: "json_extract_path", text: false }
    }
    "jsonb_extract_path" => {
        FunctionTranslation::JsonExtractPath { function: "jsonb_extract_path", text: false }
    }
    // json(b)_extract_path_text(j, keys...) -> text(j -> '$."k1"' -> '$."k2"')
    "json_extract_path_text" => {
        FunctionTranslation::JsonExtractPath { function: "json_extract_path_text", text: true }
    }
    "jsonb_extract_path_text" => {
        FunctionTranslation::JsonExtractPath { function: "jsonb_extract_path_text", text: true }
    }
    // date_part('field', expr) -> CAST(strftime(format, expr) AS type)
    "date_part" => FunctionTranslation::DatePart,
    // lpad / rpad: not in standard SQLite
    "lpad" | "rpad" => FunctionTranslation::Unsupported(
        "lpad/rpad are not available in standard SQLite. \
         Consider using the printf() function or application-side string formatting."
            .to_string(),
    ),
    // initcap: not in standard SQLite
    "initcap" => FunctionTranslation::Unsupported(
        "initcap is not available in standard SQLite. \
         Consider using application-level capitalization or the ICU extension."
            .to_string(),
    ),
    // nextval: PostgreSQL sequence function, not available in SQLite
    "nextval" => FunctionTranslation::Unsupported(
        "nextval() is a PostgreSQL sequence function and is not available in SQLite. \
         Use INTEGER PRIMARY KEY (ROWID alias) or a trigger-based sequence instead."
            .to_string(),
    ),
    // generate_series: not in standard SQLite (available via an extension or recursive CTE)
    "generate_series" => {
        FunctionTranslation::Unsupported(GENERATE_SERIES_UNSUPPORTED_MESSAGE.to_string())
    }
    // random(): PG returns [0.0, 1.0) float; SQLite returns signed 64-bit int.
    // Map to (CAST(random() AS REAL) + 2^63) / 2^64 → [0.0, 1.0) without ABS overflow.
    "random" => FunctionTranslation::ToRandomFloat,
    // left(s, n) -> substr(s, 1, n)
    "left" => FunctionTranslation::ToSubstrLeft,
    // right(s, n) -> substr(s, -n)
    "right" => FunctionTranslation::ToSubstrRight,
    // to_timestamp(epoch) -> datetime(val, 'unixepoch') (single-arg form)
    // to_timestamp(text, format) -> Unsupported (two-arg form)
    "to_timestamp" => {
        match args {
            FunctionArguments::List(list) if list.args.len() == 1 => {
                FunctionTranslation::ToTimestampEpoch
            }
            _ => FunctionTranslation::Unsupported(
                "to_timestamp with format string is not supported in SQLite. \
                 Only the single-argument epoch form (to_timestamp(epoch_seconds)) \
                 can be translated."
                    .to_string(),
            ),
        }
    }
    // Sequence functions: no SQLite equivalent
    "currval" | "lastval" | "setval" => FunctionTranslation::Unsupported(
        "currval/lastval/setval are PostgreSQL sequence functions and are not available \
         in SQLite. Use INTEGER PRIMARY KEY (ROWID alias) or application-level sequences."
            .to_string(),
    ),
    // reverse: not in standard SQLite; passing through would cause a runtime
    // crash on "no such function: reverse".
    "reverse" => FunctionTranslation::Unsupported(
        "reverse is not available in standard SQLite. \
         Consider using application-level string reversal or a custom extension."
            .to_string(),
    ),
    // repeat: no simple SQLite equivalent
    "repeat" => FunctionTranslation::Unsupported(
        "repeat is not available in standard SQLite. \
         Consider using application-level string repetition or a recursive CTE."
            .to_string(),
    ),
    // translate: character-level replacement, no SQLite equivalent
    "translate" => FunctionTranslation::Unsupported(
        "translate (character-level replacement) is not available in SQLite. \
         Consider using nested REPLACE() calls or application-level processing."
            .to_string(),
    ),
    // md5: no hash function in core SQLite
    "md5" => FunctionTranslation::Unsupported(
        "md5 is not available in standard SQLite. \
         Consider loading a custom extension for hashing."
            .to_string(),
    ),
    // to_date: format-based date parsing not available in SQLite
    "to_date" => FunctionTranslation::Unsupported(
        "to_date is not supported in SQLite. \
         Date strings must be in ISO 8601 format (YYYY-MM-DD) for SQLite date functions."
            .to_string(),
    ),
    // age: returns interval type, no SQLite equivalent
    "age" => FunctionTranslation::Unsupported(
        "age is not supported in SQLite, which has no interval type. \
         Consider using julianday() subtraction for day-level differences."
            .to_string(),
    ),
    // regexp_match / regexp_matches: no built-in regex in SQLite
    "regexp_match" | "regexp_matches" => FunctionTranslation::Unsupported(
        "regexp_match/regexp_matches are not supported in SQLite without a REGEXP extension. \
         For basic pattern matching use LIKE or GLOB."
            .to_string(),
    ),
    // format: PG format specifiers incompatible with SQLite printf
    "format" => FunctionTranslation::Unsupported(
        "format() with PostgreSQL format specifiers (%I, %L, %s) is not supported in SQLite. \
         For simple string formatting use printf() with standard C-style specifiers."
            .to_string(),
    ),
    // PG-specific system/introspection functions - no SQLite equivalent
    "current_database" | "current_schema" | "pg_typeof" => FunctionTranslation::Unsupported(
        "current_database/current_schema/pg_typeof are PostgreSQL system functions \
         with no SQLite equivalent."
            .to_string(),
    ),
    // unnest: a set-returning function, valid only in a FROM clause, where
    // `shared_helpers` rewrites it to `json_each`.
    "unnest" => FunctionTranslation::Unsupported(
        "unnest() is only translatable in a FROM clause, where it becomes json_each(). \
         In a SELECT list it returns a set, which SQLite cannot express as a scalar."
            .to_string(),
    ),
    // The JSON set-returning family, valid only in a FROM clause, where
    // `array::translate_set_returning_factor` maps it over `json_each`.
    // The arm also catches `json_each` itself, which would otherwise pass
    // through as a SQLite builtin and fail identically at run time.
    srf if array::is_json_set_returning(srf) => FunctionTranslation::Unsupported(format!(
        "{srf}() returns a set of rows, which a SELECT list cannot hold, and SQLite provides \
         json_each only as a table. Move the call into the FROM clause, which this crate \
         translates for a self-contained document, or write `FROM t, json_each(t.col) AS e` \
         for a column argument."
    )),
    "encode" | "decode" => classify_bytea_encoding(original_name, args),
    // to_number: PG pattern-based number parsing
    "to_number" => FunctionTranslation::Unsupported(
        "to_number() with PostgreSQL format patterns is not supported in SQLite. \
         Use CAST(expr AS REAL) or CAST(expr AS INTEGER) for simple conversions."
            .to_string(),
    ),

    // Names with no SQLite equivalent at all, string and numeric alike. The
    // gated maths names are not here: theirs is a fact about the build,
    // decided by the option below. Nor is `sign`, which SQLite answers with
    // no flag at all, so the inventory passes it through.
    "regexp_split_to_array" | "regexp_split_to_table" | "string_to_array" | "factorial"
    | "gcd" | "lcm" | "setseed" | "width_bucket" => {
        FunctionTranslation::Unsupported(format!(
            "{original_name}() is not available in standard SQLite."
        ))
    }
    "quote_ident" => FunctionTranslation::Unsupported(
        "quote_ident() is not available in SQLite. Use application-level quoting.".to_string(),
    ),
    "convert" | "convert_from" | "convert_to" => FunctionTranslation::Unsupported(format!(
        "{original_name}() character encoding conversion is not available in SQLite."
    )),

    // Math functions that require SQLITE_ENABLE_MATH_FUNCTIONS. When the
    // option is declared, scalars pass through and power/cbrt get faithful
    // translations. When it is not declared, all are rejected with a clear
    // message pointing to the opt-in.
    //
    // `cbrt` is here for its translation rather than its name: SQLite has no
    // cube root even with the build flag, so it is rewritten over `pow`.
    "log" | "ln" | "exp" | "sqrt" | "log10" | "pow" | "power" | "cbrt" | "pi" | "degrees"
    | "radians" => {
        if options.is_math_functions_available() {
            match original_name {
                "power" => FunctionTranslation::Rename("pow".to_string()),
                "cbrt" => FunctionTranslation::ToCbrt,
                _ => FunctionTranslation::PassThrough,
            }
        } else {
            FunctionTranslation::Unsupported(math_not_declared(original_name))
        }
    }

    // Date/time and JSON functions with no equivalent
    "make_timestamptz" | "make_interval" | "json_strip_nulls" | "jsonb_strip_nulls" => {
        FunctionTranslation::Unsupported(format!("{original_name}() is not available in SQLite."))
    }
    "isfinite" => FunctionTranslation::IsFinite,
    "justify_days" | "justify_hours" | "justify_interval" => {
        FunctionTranslation::Unsupported(format!(
            "{original_name}() is not available in SQLite (no interval type)."
        ))
    }
    "timeofday" => FunctionTranslation::Unsupported(
        "timeofday() is not available in SQLite. Use now() instead.".to_string(),
    ),
    "json_populate_record" | "jsonb_populate_record" => {
        FunctionTranslation::Unsupported(format!(
            "{original_name}() is not available in SQLite (no record types)."
        ))
    }
    "json_to_record" | "jsonb_to_record" => {
        FunctionTranslation::Unsupported(format!(
            "{original_name}() is not available in SQLite (no record/row types)."
        ))
    }
    "row_to_json" => FunctionTranslation::RowToJson,
    // ROW(a, b) is a row-value constructor. SQLite has no row type.
    // Tuple comparison (a, b) = (c, d) is supported via Expr::Tuple and already works.
    "row" => FunctionTranslation::Unsupported(
        "ROW(a, b) as a standalone value is not supported in SQLite (no row type). \
         For tuple comparison, use (a, b) = (c, d) instead."
            .to_string(),
    ),

    // Array functions with no faithful json1 form. `json_each` hands a
    // nested element back as JSON text, so anything that inspects or
    // rebuilds dimensions cannot be answered correctly.
    "array_dims" | "array_ndims" => {
        FunctionTranslation::Unsupported(array::no_json_message(
            &format!("{original_name}()"),
            "A JSON array carries no dimension metadata; only one-dimensional arrays are \
             represented.",
        ))
    }
    "array_fill" => FunctionTranslation::Unsupported(array::no_json_message(
        "array_fill()",
        "Filling an array needs a row generator, and SQLite has no generate_series() in the \
         core build. Build the array in the application.",
    )),

    // Network functions
    "host" | "abbrev" | "broadcast" | "family" | "hostmask" | "masklen" | "netmask"
    | "network" | "set_masklen" => FunctionTranslation::Unsupported(format!(
        "{original_name}() is not available in SQLite (no network address types)."
    )),

    // System catalog functions
    "current_schemas" | "has_table_privilege" | "has_schema_privilege"
    | "has_column_privilege" | "has_database_privilege" | "has_function_privilege"
    | "has_sequence_privilege" => FunctionTranslation::Unsupported(format!(
        "{original_name}() is a PostgreSQL catalog function not available in SQLite."
    )),
    "obj_description" | "col_description" | "shobj_description" | "pg_get_expr"
    | "pg_get_constraintdef" | "pg_get_indexdef" | "pg_get_viewdef" => {
        FunctionTranslation::Unsupported(format!(
            "{original_name}() is a PostgreSQL catalog function not available in SQLite."
        ))
    }
    "pg_table_size" | "pg_total_relation_size" | "pg_relation_size" | "pg_column_size"
    | "pg_database_size" | "pg_tablespace_size" => FunctionTranslation::Unsupported(format!(
        "{original_name}() is a PostgreSQL size function not available in SQLite."
    )),

    _ => classify_unrecognised_function(original_name, args, options),
}
}

/// Classifies one of PostgreSQL's nine statistical aggregates.
///
/// SQLite has none of them, and none can be assembled out of the aggregates it
/// does have. The closed forms this replaced, `avg(x*x) - avg(x)*avg(x)` and
/// its relatives, cancel catastrophically: over ten money values one cent
/// apart around 123456789.01 the population variance came out 2.0 where
/// PostgreSQL answers 0.000824999, and over fifty values just above 1e9 it
/// went negative, so the standard deviation over them was NULL. A single pass
/// cannot do better, because the accumulator has to carry a running mean,
/// which is a stateful aggregate rather than an expression.
///
/// So the call passes through to whatever the destination registered under
/// that name, and refuses when the caller has not said there is one. The
/// declaration is per name rather than one switch over the family, because the
/// family does not arrive as one: an off-the-shelf extension supplies the six
/// univariate spellings and nothing supplies `covar_pop`, `covar_samp` or
/// `corr`.
fn classify_statistical_aggregate(name: &str, options: &Pg2SqliteOptions) -> FunctionTranslation {
    if options.declares_user_defined_function(name) {
        return FunctionTranslation::PassThrough;
    }
    FunctionTranslation::Unsupported(format!(
        "{name}() is a PostgreSQL statistical aggregate and SQLite has no equivalent. It cannot be \
         rewritten over avg, sum and count without losing precision: a running mean is stateful, \
         and the closed form is wrong by orders of magnitude once the values are large and close \
         together. Register an implementation on the destination, through diesel's #[aggregate] \
         #[window] or rusqlite's create_window_function, and declare it with \
         with_user_defined_functions([\"{name}\"])."
    ))
}

/// What `now()` and its aliases become: the current instant as the replica's
/// `timestamptz` text.
fn canonical_now_translation() -> FunctionTranslation {
    FunctionTranslation::WithArgs {
        name: "strftime".to_string(),
        args: vec![
            string_literal(crate::impls::datetime_helpers::TIMESTAMPTZ_FORMAT),
            string_literal("now"),
        ],
    }
}

/// What `uuidv7()` becomes.
///
/// A version 7 UUID carries the millisecond it was made in its first 48 bits,
/// so its byte order is a creation order, which is the whole reason a schema
/// asks for one. Answering it with the random generator would keep the type
/// and lose that, silently, so the name is refused until the caller says the
/// destination has one and what it is called there.
fn uuid_v7_translation(options: &Pg2SqliteOptions) -> FunctionTranslation {
    match options.get_uuid_v7_function_name() {
        Some(name) => FunctionTranslation::Rename(name.to_string()),
        None => FunctionTranslation::Unsupported(uuid_v7_not_declared()),
    }
}

/// The refusal `uuidv7()` carries, shared with the PL/pgSQL body path.
pub(crate) fn uuid_v7_not_declared() -> String {
    "uuidv7() makes a UUID ordered by creation time, and SQLite has no such function: the \
     uuid.c extension SQLite itself ships generates version 4 only. Translating it to the \
     random generator would keep the type and silently drop the ordering the schema is \
     asking for. Name the destination's version 7 function with \
     with_uuid_v7_function_name(\"uuid7\"), which is what SQLean's uuid module calls its own."
        .to_string()
}

/// The refusal a gated maths name carries when the caller has not declared the
/// build, shared by the arm that translates some of them and the catch-all that
/// passes the rest through.
pub(crate) fn math_not_declared(name: &str) -> String {
    format!(
        "{name}() is not available in standard SQLite. Call \
         with_math_functions_available() on Pg2SqliteOptions when your SQLite build includes \
         SQLITE_ENABLE_MATH_FUNCTIONS."
    )
}

/// Classifies `encode(x, encoding)` and `decode(x, encoding)`.
///
/// Only hexadecimal crosses. SQLite has `hex` and `unhex` and no name at all
/// for base64 or PostgreSQL's `escape`, so those keep a refusal that names the
/// encoding it could not carry.
///
/// The encoding must be a literal. PostgreSQL takes a computed one, measured,
/// and reading hexadecimal into an expression this crate cannot evaluate would
/// be a guess that is wrong whenever the value is anything else. The spelling
/// is compared without regard to case because PostgreSQL accepts `'HEX'`, also
/// measured.
fn classify_bytea_encoding(name: &str, args: &FunctionArguments) -> FunctionTranslation {
    let exprs = function_argument_exprs(args);
    let [_, encoding] = exprs.as_slice() else {
        return FunctionTranslation::Unsupported(format!(
            "{name}() takes a value and an encoding, and this call has {} argument(s).",
            exprs.len()
        ));
    };

    let Some(encoding) = single_quoted_literal(encoding) else {
        return FunctionTranslation::Unsupported(format!(
            "{name}() needs its encoding as a literal. PostgreSQL accepts a computed one, and \
             only hexadecimal has a SQLite counterpart, so reading this as hex would answer the \
             wrong thing for any other value."
        ));
    };

    if !encoding.eq_ignore_ascii_case("hex") {
        return FunctionTranslation::Unsupported(format!(
            "{name}(x, '{encoding}') has no SQLite counterpart: SQLite provides hex and unhex, \
             and nothing for {encoding}."
        ));
    }

    if name == "encode" { FunctionTranslation::ToLowerHex } else { FunctionTranslation::ToUnhex }
}

/// Classifies a name no earlier arm recognised.
///
/// The default is a hard error. Emitting an unrecognised name produces SQL
/// that fails at run time with `no such function`, long after translation
/// reported success, so the four ways a name earns a passthrough are all
/// evidence the destination has it: SQLite provides it unconditionally, the
/// caller declared the maths build and the name is in it, the SQLiteGIS catalog
/// lists it and the caller enabled SQLiteGIS, or the caller declared it.
///
/// The maths clause is what makes the option mean what it says. Without it only
/// the gated names with a translation arm of their own got through, so `sqrt`
/// passed while `acos` was refused with the same message a name nobody had ever
/// taught the crate receives.
///
/// When SQLiteGIS is on, an `ST_`-shaped name is additionally checked for
/// arity, since the catalog records which arities the extension implements.
fn classify_unrecognised_function<DB: sql_traits::traits::DatabaseLike>(
    name: &str,
    args: &FunctionArguments,
    options: &crate::options::TranslationContext<'_, DB>,
) -> FunctionTranslation {
    let class = crate::impls::sqlite_functions::classify(name);
    if class.sqlite_builtin
        || (options.is_math_functions_available() && class.gated_math)
        || options.declares_user_defined_function(name)
        || declares_function_by_option(name, options)
    {
        return FunctionTranslation::PassThrough;
    }

    // Reached only with the option off, since the clause above returns when it
    // is on. The advice has to name the build rather than send the caller off
    // to register a function SQLite would already have.
    if class.gated_math {
        return FunctionTranslation::Unsupported(math_not_declared(name));
    }

    if options.is_sqlitegis_enabled() {
        if let Some(arity) = positional_arity(args) {
            if postgis::is_sqlitegis_function(name, arity) {
                return FunctionTranslation::PassThrough;
            }
            let known_arities = postgis::sqlitegis_function_arities(name);
            if !known_arities.is_empty() {
                return FunctionTranslation::Unsupported(format!(
                    "{name}/{arity} is not in the SQLiteGIS catalog; SQLiteGIS implements arities \
                 {known_arities:?} for this name."
                ));
            }
        }
        if postgis::is_postgis_shaped_name(name) {
            return FunctionTranslation::Unsupported(format!(
                "{name}() looks like a PostGIS function but is not implemented by the SQLiteGIS \
             extension, see https://github.com/connetto-rs/sqlitegis for the supported \
             list."
            ));
        }
    }

    FunctionTranslation::Unsupported(format!(
        "{name}() is not a SQLite function and has no translation. Emitting it would produce SQL \
     that fails with `no such function`. If the destination registers it, declare it with \
     with_user_defined_functions([\"{name}\"])."
    ))
}

/// Whether an option that names a function names this one.
///
/// The UUID options exist precisely to point at a host-registered function, so
/// setting one is a declaration that the destination has it. A session
/// variable mapping is the same declaration: its target function is what the
/// mapping tells this crate to emit, so the destination must register it.
fn declares_function_by_option(name: &str, options: &Pg2SqliteOptions) -> bool {
    let matches = |declared: &str| declared.to_ascii_lowercase() == name;
    matches(options.get_uuid_function_name())
        || options.get_uuid_v7_function_name().is_some_and(matches)
        || options.get_uuid_text_to_blob_function_name().is_some_and(matches)
        || options
            .get_time_zone_functions()
            .is_some_and(|functions| matches(&functions.local_clock) || matches(&functions.instant))
        || options.get_session_variables().iter().any(|m| matches(&m.sqlite_function))
        || options
            .get_case_fold_functions()
            .is_some_and(|functions| matches(&functions.lower) || matches(&functions.upper))
        || options.get_character_functions().is_some_and(|functions| matches(&functions.assign))
}

/// True when `expr` already carries JSON, so `to_json` has nothing to convert.
///
/// Recognised syntactically, so a column's document is found by `json_value`
/// from its type.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn is_already_json<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
) -> bool {
    const JSON_VALUED: [&str; 10] = [
        "json",
        "jsonb",
        "json_array",
        "json_object",
        "json_group_array",
        "json_group_object",
        "json_quote",
        "to_json",
        "json_agg",
        "jsonb_agg",
    ];

    match expr {
        Expr::Array(_) => true,
        // `'{"a":1}'::jsonb` is a document as much as `json('{"a":1}')` is,
        // and reading it as text made `d - 1` subtract and `d || d` glue two
        // documents together.
        Expr::Cast { data_type, .. } => {
            matches!(
                crate::impls::type_kind::TypeKind::of(
                    crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                    schema
                ),
                crate::impls::type_kind::TypeKind::Json | crate::impls::type_kind::TypeKind::Jsonb
            )
        }
        Expr::Function(func) => {
            func.name.0.last().and_then(ObjectNamePart::as_ident).is_some_and(|name| {
                JSON_VALUED.iter().any(|json| name.value.eq_ignore_ascii_case(json))
            })
        }
        Expr::Nested(inner) => is_already_json(inner, schema),
        _ => false,
    }
}

/// Renames SQLite's `json_type` answer onto PostgreSQL's `json_typeof` one.
///
/// Those eight names are the whole of SQLite's domain, so all are listed and
/// the `CASE` needs no `ELSE`. The missing `ELSE` yields NULL, which is also
/// the right answer for a NULL argument. Falling through to an `ELSE` instead
/// would have to name the argument twice, since a `CASE` with an operand
/// cannot refer to it again.
fn postgres_json_type_name(sqlite_type: Expr) -> Expr {
    const VOCABULARY: [(&str, &str); 8] = [
        ("text", "string"),
        ("integer", "number"),
        ("real", "number"),
        ("true", "boolean"),
        ("false", "boolean"),
        ("null", "null"),
        ("object", "object"),
        ("array", "array"),
    ];

    Expr::Case {
        case_token: AttachedToken::empty(),
        end_token: AttachedToken::empty(),
        operand: Some(Box::new(sqlite_type)),
        conditions: VOCABULARY
            .iter()
            .map(|&(sqlite, postgres)| {
                CaseWhen { condition: string_literal(sqlite), result: string_literal(postgres) }
            })
            .collect(),
        else_result: None,
    }
}

/// Swaps the positional argument at `index` of an already translated argument
/// list, leaving `ORDER BY`, `DISTINCT`, and the rest of the clauses in place.
fn replace_argument(args: &mut FunctionArguments, index: usize, replacement: Expr) {
    if let FunctionArguments::List(list) = args
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))) =
            list.args.get_mut(index)
    {
        *argument = replacement;
    }
}

/// True when `expr` names a column whose declared type is not a text type.
///
/// False for anything with no declared type to consult, a literal or a computed
/// expression, since those are not the case this guards and refusing them would
/// refuse valid PostgreSQL.
fn resolves_to_non_textual_column<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    const TEXTUAL: [&str; 7] =
        ["text", "varchar", "character varying", "char", "bpchar", "citext", "name"];

    declared_type_matches(expr, schema, options, |declared| {
        let lowered = declared.to_ascii_lowercase();
        !TEXTUAL.iter().any(|textual| lowered.starts_with(textual))
    })
}

/// True when `expr` carries a JSON document, by its shape, by the declared
/// type of the column it names, or by the `jsonb` type PostgreSQL settles for
/// anything else, such as a call to `to_jsonb`.
///
/// A `json` or `jsonb` column becomes TEXT in SQLite, and an array column
/// under the JSON representation does too, so the declared type is the only
/// thing that separates a document from its own text. An unqualified name is
/// accepted only when every column with that name in the schema agrees, since
/// guessing between the two is wrong half the time in either direction.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn carries_json<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    if is_already_json(expr, schema) {
        return Ok(true);
    }
    if referenced_column_name(expr).is_some() {
        return Ok(declared_in_scope(
            expr,
            schema,
            options,
            |column| is_json_document_type(column.data_type(), schema, options).then_some(()),
            |expression, schema, options| {
                Ok(carries_json(expression, schema, options)?.then_some(()))
            },
        )?
        .is_some());
    }
    Ok(crate::impls::jsonb::is_jsonb_typed(expr, schema, options))
}

/// Whether a declared type holds a JSON document once translated.
fn is_json_document_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> bool {
    use crate::impls::type_kind::TypeKind;
    match TypeKind::of(data_type, schema) {
        TypeKind::Json | TypeKind::Jsonb => true,
        TypeKind::Array(_) => array::is_json_array_representation(options),
        _ => false,
    }
}

/// The SQLite function that matches PostgreSQL's fourth argument.
///
/// Measured against both databases rather than assumed. `jsonb_set`'s
/// `create_if_missing` defaults to true and maps to `json_set`, while `false`
/// maps to `json_replace`, which leaves a missing path untouched exactly as
/// PostgreSQL does. `jsonb_insert`'s fourth argument is `insert_after` rather
/// than `create_if_missing`, and it places the value after an array element,
/// which SQLite cannot express at all.
fn json_set_target_function(
    insert: bool,
    flag: Option<&Expr>,
    label: &str,
) -> Result<&'static str, crate::errors::Error> {
    let flag = match flag {
        None => None,
        Some(Expr::Value(ValueWithSpan { value: Value::Boolean(flag), .. })) => Some(*flag),
        Some(other) => {
            return Err(crate::errors::Error::forward_refusal(format!(
                "{label} needs its fourth argument to be a literal true or false to choose the \
                 matching SQLite function, and {other} is decided at run time."
            )));
        }
    };

    match (insert, flag) {
        (false, None | Some(true)) => Ok("json_set"),
        (false, Some(false)) => Ok("json_replace"),
        (true, None | Some(false)) => Ok("json_insert"),
        (true, Some(true)) => Err(crate::errors::Error::forward_refusal(
            "jsonb_insert with insert_after cannot be translated: it places the value after an \
             array element, and SQLite's json_insert only fills a path that is absent."
                .to_string(),
        )),
    }
}

/// The keys of PostgreSQL's `text[]` path, from `'{a,b}'` or `ARRAY['a','b']`.
fn json_keys_from_text_array(
    path: &Expr,
    label: &str,
) -> Result<Vec<String>, crate::errors::Error> {
    let text_path = crate::impls::translator_impls::expr::text_array_path_elements(path)
        .ok_or_else(|| json_path_not_literal(label, path))?;
    crate::impls::translator_impls::expr::json_update_keys(label, text_path)
}

fn json_path_not_literal(label: &str, path: &Expr) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "{label} needs a literal text[] path such as '{{a,b}}' or ARRAY['a','b'] so it can be \
         converted to the JSONPath SQLite takes, and {path} cannot be converted at translation \
         time."
    ))
}

/// `make_date`, `make_time` and `make_timestamp` over their already-translated
/// parts.
///
/// Two things `printf` alone gets wrong. It renders a NULL argument as zero,
/// so any NULL used to produce a plausible wrong string where PostgreSQL
/// answers NULL, which the guard fixes. And `%02d` truncates the seconds,
/// which is this item: the seconds are formatted to six decimal places and
/// trimmed instead, so a whole second reads `07` and a fractional one keeps
/// every digit PostgreSQL keeps.
fn make_closed_form(format: &str, parts: &[Expr], fractional_seconds: bool) -> Expr {
    let (head, seconds) = if fractional_seconds {
        let (last, rest) = parts.split_last().expect("a fractional-seconds make has parts");
        (rest, Some(last))
    } else {
        (parts, None)
    };

    let mut printf_args = vec![string_literal(format)];
    printf_args.extend(head.iter().cloned());
    let mut body = simple_function_expr("printf", printf_args, None);

    if let Some(seconds) = seconds {
        body = Expr::BinaryOp {
            left: Box::new(body),
            op: BinaryOperator::StringConcat,
            right: Box::new(rendered_seconds(seconds)),
        };
    }

    let present = parts
        .iter()
        .map(|part| is_not_null(part.clone()))
        .reduce(|left, right| {
            Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
        })
        .expect("a make function has at least one argument");
    case_when(present, body, None)
}

/// The seconds slot: `07` when whole, `00.5` and `00.000001` when not.
fn rendered_seconds(seconds: &Expr) -> Expr {
    let is_whole = Expr::BinaryOp {
        left: Box::new(seconds.clone()),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::Cast {
            expr: Box::new(seconds.clone()),
            data_type: DataType::Integer(None),
            format: None,
            kind: CastKind::Cast,
        }),
    };
    let whole = simple_function_expr("printf", vec![string_literal("%02d"), seconds.clone()], None);
    let fractional = trim_trailing_zeros(simple_function_expr(
        "printf",
        vec![string_literal("%09.6f"), seconds.clone()],
        None,
    ));
    case_when(is_whole, whole, Some(fractional))
}

/// `left(s, n)`: the first `n` characters, or all but the last `|n|` when `n`
/// is negative.
///
/// SQLite's `substr(s, 1, n)` returns the empty string for a negative length,
/// so the negative case has to be converted into a length measured from the
/// front. `n` is read twice, which is only observable for a volatile count.
fn left_closed_form(s: Expr, n: Expr) -> Expr {
    let from_end = simple_function_expr(
        "max",
        vec![
            Expr::BinaryOp {
                left: Box::new(simple_function_expr("length", vec![s.clone()], None)),
                op: BinaryOperator::Plus,
                right: Box::new(n.clone()),
            },
            integer_literal(0),
        ],
        None,
    );
    let length = case_when(
        Expr::BinaryOp {
            left: Box::new(n.clone()),
            op: BinaryOperator::Lt,
            right: Box::new(integer_literal(0)),
        },
        from_end,
        Some(n),
    );
    simple_function_expr("substr", vec![s, integer_literal(1), length], None)
}

/// `cbrt(x)`: the real cube root, which is negative for a negative operand.
///
/// `pow(x, 1.0/3.0)` answers NaN for a negative base, and SQLite surfaces NaN
/// as NULL, so the whole negative half of the domain came back empty. Rooting
/// the magnitude and putting the sign back covers both halves and keeps NULL
/// propagating through both calls. `x` is read twice, once for its sign and
/// once for its magnitude, which is only observable for a volatile operand.
///
/// Not bit-exact against PostgreSQL, whose `cbrt` is the correctly rounded C
/// function where `pow` is not, so a value that is not a perfect cube agrees
/// to about fifteen significant figures.
pub(crate) fn cube_root_closed_form(x: Expr) -> Expr {
    let one_third = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(number_literal("1.0")),
        op: BinaryOperator::Divide,
        right: Box::new(number_literal("3.0")),
    }));
    let magnitude = simple_function_expr(
        "pow",
        vec![simple_function_expr("abs", vec![x.clone()], None), one_third],
        None,
    );
    Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(simple_function_expr("sign", vec![x], None)),
        op: BinaryOperator::Multiply,
        right: Box::new(magnitude),
    }))
}

/// `right(s, n)`: the last `n` characters, or all but the first `|n|` when `n`
/// is negative.
///
/// SQLite's `substr(s, -n)` gives the last `n` characters only for a positive
/// `n`. For a negative `n` it reads as a positive offset from the start, which
/// is off by one from PostgreSQL, and for `n = 0` it returns the whole string
/// rather than nothing, so both cases are computed as an explicit start offset.
fn right_closed_form(s: Expr, n: Expr) -> Expr {
    let drop_from_front = Expr::BinaryOp {
        left: Box::new(integer_literal(1)),
        op: BinaryOperator::Minus,
        right: Box::new(n.clone()),
    };
    let last_n = simple_function_expr(
        "max",
        vec![
            Expr::BinaryOp {
                left: Box::new(Expr::BinaryOp {
                    left: Box::new(simple_function_expr("length", vec![s.clone()], None)),
                    op: BinaryOperator::Minus,
                    right: Box::new(n.clone()),
                }),
                op: BinaryOperator::Plus,
                right: Box::new(integer_literal(1)),
            },
            integer_literal(1),
        ],
        None,
    );
    let start = case_when(
        Expr::BinaryOp {
            left: Box::new(n),
            op: BinaryOperator::Lt,
            right: Box::new(integer_literal(0)),
        },
        drop_from_front,
        Some(last_n),
    );
    simple_function_expr("substr", vec![s, start], None)
}

/// Wrap an expression with COALESCE(expr, '') to handle NULL semantics.
///
/// PostgreSQL's CONCAT ignores NULL arguments. SQLite's `||` propagates them.
fn wrap_with_coalesce(expr: Expr) -> Expr {
    simple_function_expr("COALESCE", vec![expr, string_literal("")], None)
}

/// Build a concatenation expression from a list of expressions using ||.
fn build_concatenation(exprs: Vec<Expr>) -> Option<Expr> {
    if exprs.is_empty() {
        return None;
    }
    if exprs.len() == 1 {
        return Some(exprs.into_iter().next().unwrap());
    }

    let mut iter = exprs.into_iter();
    let first = iter.next().unwrap();

    Some(iter.fold(first, |acc, expr| {
        Expr::BinaryOp {
            left: Box::new(acc),
            op: BinaryOperator::StringConcat,
            right: Box::new(expr),
        }
    }))
}

fn any_not_null_condition(exprs: &[Expr]) -> Option<Expr> {
    let mut iter = exprs.iter();
    let first = iter.next()?.clone();
    let mut condition = is_not_null(first);
    for expr in iter {
        condition = Expr::BinaryOp {
            left: Box::new(condition),
            op: BinaryOperator::Or,
            right: Box::new(is_not_null(expr.clone())),
        };
    }
    Some(condition)
}

fn build_concat_ws_piece(value: Expr, separator: &Expr, prior_values: &[Expr]) -> Expr {
    let prefixed_value = if let Some(has_prior_non_null) = any_not_null_condition(prior_values) {
        let prefix = case_when(has_prior_non_null, separator.clone(), Some(string_literal("")));
        Expr::BinaryOp {
            left: Box::new(prefix),
            op: BinaryOperator::StringConcat,
            right: Box::new(value.clone()),
        }
    } else {
        value.clone()
    };

    // PostgreSQL CONCAT_WS skips NULL values entirely.
    case_when(is_null(value), string_literal(""), Some(prefixed_value))
}

fn build_concat_ws_expression(separator: &Expr, values: Vec<Expr>) -> Option<Expr> {
    if values.is_empty() {
        return None;
    }

    let mut pieces = Vec::with_capacity(values.len());
    let mut prior_values = Vec::with_capacity(values.len());

    for value in values {
        let piece = build_concat_ws_piece(value.clone(), separator, &prior_values);
        pieces.push(piece);
        prior_values.push(value);
    }

    // PostgreSQL answers NULL whenever the separator is NULL, whatever the
    // values are, and the piecewise rewrite answered an empty string once
    // every value was NULL too.
    let concatenated = build_concatenation(pieces)?;
    Some(crate::impls::expr_helpers::case_when(
        is_null(separator.clone()),
        Expr::Value(sqlparser::ast::ValueWithSpan {
            value: Value::Null,
            span: sqlparser::tokenizer::Span::empty(),
        }),
        Some(concatenated),
    ))
}

fn map_expression_argument<Error>(
    argument: &FunctionArg,
    transform: impl FnOnce(&Expr) -> Result<Expr, Error>,
) -> Result<FunctionArg, Error> {
    let payload = match argument {
        FunctionArg::Named { arg, .. }
        | FunctionArg::ExprNamed { arg, .. }
        | FunctionArg::Unnamed(arg) => arg,
    };
    let payload = match payload {
        FunctionArgExpr::Expr(expression) => FunctionArgExpr::Expr(transform(expression)?),
        wildcard => wildcard.clone(),
    };
    Ok(match argument {
        FunctionArg::Named { name, operator, .. } => {
            FunctionArg::Named { name: name.clone(), arg: payload, operator: operator.clone() }
        }
        FunctionArg::ExprNamed { name, operator, .. } => {
            FunctionArg::ExprNamed { name: name.clone(), arg: payload, operator: operator.clone() }
        }
        FunctionArg::Unnamed(_) => FunctionArg::Unnamed(payload),
    })
}

/// Resolves character conversions while preserving scoped operands.
fn character_argument_conversions<DB: sql_traits::traits::DatabaseLike>(
    function: &Function,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Function>, crate::errors::Error> {
    use crate::impls::{character, expression_type};

    if function.name.0.len() == 1
        && options.get_character_functions().is_some_and(|functions| {
            last_ident(&function.name)
                .is_some_and(|name| name.value.eq_ignore_ascii_case(&functions.assign))
        })
    {
        return Ok(None);
    }
    let FunctionArguments::List(arguments) = &function.args else {
        return Ok(None);
    };
    let characters = arguments
        .args
        .iter()
        .map(|argument| {
            crate::impls::shared_helpers::function_arg_expr(argument)
                .map_or(Ok(false), |expression| {
                    character::is_character(expression, schema, options)
                })
        })
        .collect::<Vec<_>>();
    if !characters.iter().any(|character| matches!(character, Ok(true))) {
        return Ok(None);
    }
    let characters = characters.into_iter().collect::<Result<Vec<_>, _>>()?;

    let unavailable = || {
        crate::errors::Error::forward_refusal(format!(
            "Cannot resolve character argument conversions for {}",
            function.name
        ))
    };
    let conversions = match classify_written_name(&function.name) {
        WrittenName::Catalog(name)
            if matches!(name.as_str(), "coalesce" | "greatest" | "least") =>
        {
            let target = expression_type::common_type(
                function_argument_exprs(&function.args),
                schema,
                options,
            )?
            .ok_or_else(&unavailable)?;
            let textual = is_text_argument_type(&target);
            characters.into_iter().map(|character| character && textual).collect()
        }
        WrittenName::Catalog(name) if name == "nullif" => {
            let operands = function_argument_exprs(&function.args);
            let types = operands
                .iter()
                .map(|operand| expression_type::type_name(operand, schema, options))
                .collect::<Result<Vec<_>, _>>()?;
            if types.iter().any(Option::is_none) {
                return Err(unavailable());
            }
            characters
                .iter()
                .enumerate()
                .map(|(position, character)| {
                    *character
                        && types.iter().enumerate().any(|(other, target)| {
                            position != other
                                && target
                                    .as_deref()
                                    .is_some_and(|target| target.eq_ignore_ascii_case("text"))
                        })
                })
                .collect()
        }
        _ => resolved_character_conversions(function, arguments, characters, schema, options)?,
    };
    if !conversions.iter().any(|conversion| *conversion) {
        return Ok(None);
    }
    Ok(Some(coerce_character_arguments(function, arguments, conversions)))
}

fn coerce_character_arguments(
    function: &Function,
    arguments: &FunctionArgumentList,
    conversions: Vec<bool>,
) -> Function {
    let coerced_arguments = arguments
        .args
        .iter()
        .zip(conversions)
        .map(|(argument, convert)| {
            let mapped = map_expression_argument(argument, |expression| {
                Ok::<_, core::convert::Infallible>(if convert {
                    Expr::Cast {
                        kind: CastKind::Cast,
                        expr: Box::new(expression.clone()),
                        data_type: DataType::Text,
                        format: None,
                    }
                } else {
                    expression.clone()
                })
            });
            match mapped {
                Ok(argument) => argument,
                Err(impossible) => match impossible {},
            }
        })
        .collect();
    Function {
        name: function.name.clone(),
        uses_odbc_syntax: function.uses_odbc_syntax,
        parameters: function.parameters.clone(),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: arguments.duplicate_treatment,
            args: coerced_arguments,
            clauses: arguments.clauses.clone(),
        }),
        within_group: function.within_group.clone(),
        keep: function.keep.clone(),
        filter: function.filter.clone(),
        null_treatment: function.null_treatment,
        over: function.over.clone(),
    }
}

fn is_text_argument_type(type_name: &str) -> bool {
    type_name.eq_ignore_ascii_case("text")
        || type_name.eq_ignore_ascii_case("varchar")
        || type_name.eq_ignore_ascii_case("character varying")
}

fn resolved_character_conversions<DB: sql_traits::traits::DatabaseLike>(
    function: &Function,
    arguments: &FunctionArgumentList,
    characters: Vec<bool>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<bool>, crate::errors::Error> {
    use sql_traits::{
        structs::{CallResolution, ExpressionContext, ExpressionScope, IdentifierCase},
        traits::FunctionLike as _,
    };

    use crate::impls::expression_type;

    let unavailable = || {
        crate::errors::Error::forward_refusal(format!(
            "Cannot resolve character argument conversions for {}",
            function.name
        ))
    };
    let signature_arguments = arguments
        .args
        .iter()
        .map(|argument| {
            map_expression_argument(argument, |expression| {
                let type_name = expression_type::type_name(expression, schema, options)?
                    .ok_or_else(&unavailable)?;
                Ok::<_, crate::errors::Error>(
                    if type_name.eq_ignore_ascii_case(expression_type::UNKNOWN) {
                        Expr::Value(Value::Null.into())
                    } else {
                        Expr::Cast {
                            kind: CastKind::Cast,
                            expr: Box::new(Expr::Value(Value::Null.into())),
                            data_type: expression_type::parse_type_name(&type_name)
                                .ok_or_else(&unavailable)?,
                            format: None,
                        }
                    },
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let signature = Expr::Function(Function {
        name: function.name.clone(),
        uses_odbc_syntax: function.uses_odbc_syntax,
        parameters: function.parameters.clone(),
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: arguments.duplicate_treatment,
            args: signature_arguments,
            clauses: arguments.clauses.clone(),
        }),
        within_group: function.within_group.clone(),
        keep: function.keep.clone(),
        filter: None,
        null_treatment: function.null_treatment,
        over: None,
    });
    let context = ExpressionContext::for_expression(
        &signature,
        &ExpressionScope::Empty,
        schema,
        IdentifierCase::AsWritten,
    )?;
    let application = context.call(&signature)?.ok_or_else(&unavailable)?;
    let CallResolution::Selected(selected) = application.resolution() else {
        return Err(unavailable());
    };
    let selected_function = selected.function();
    let character_length = selected_function
        .target_name()
        .schema()
        .is_some_and(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
        && matches!(selected_function.name(), "length" | "char_length" | "character_length");
    Ok(selected
        .arguments()
        .iter()
        .zip(characters)
        .map(|(argument, character)| {
            character
                && (character_length || is_text_argument_type(argument.evidence().target().name()))
        })
        .collect())
}

impl crate::traits::translator::TranslatorWithContext for Function {
    type SQLiteEntry = Expr;

    #[cfg_attr(feature = "std", recursive::recursive)]
    #[allow(clippy::too_many_lines)]
    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        if self.uses_odbc_syntax {
            return Err(crate::errors::Error::forward_refusal(format!(
                "ODBC function escape syntax around {} is not supported in SQLite",
                self.name
            )));
        }

        if let Some(coerced) = character_argument_conversions(self, schema, options)? {
            return coerced.translate_with_warnings(schema, options, emit);
        }

        // A call to a SQL function the schema declares stands for its body.
        if let Some(inlined) = super::sql_helper::inlined_call(self, schema, options, emit)? {
            return match inlined {
                super::sql_helper::Inlined::Postgres(expression) => {
                    expression.translate_with_warnings(schema, options, emit)
                }
                super::sql_helper::Inlined::Sqlite(expression) => Ok(expression),
            };
        }

        // SQLite 3.25 added native FILTER (WHERE ...) for aggregates; our floor
        // is 3.47, so CASE lowering is never needed. Translate the filter
        // expression now so every arm can keep it natively.
        let translated_filter = self
            .filter
            .as_ref()
            .map(|f| f.translate_with_warnings(schema, options, emit).map(Box::new))
            .transpose()?;
        let func = Function { filter: translated_filter, ..self.clone() };
        let numeric_scale = is_scale_preserving_call(self)
            .then(|| scale_of(&Expr::Function(self.clone()), schema, options))
            .flatten()
            .filter(|scale| *scale > 0);
        let numeric_argument = |expression: &Expr, emit: crate::warnings::WarningSink<'_>| {
            super::expr::scale_or_translate(expression, numeric_scale, schema, options, emit)
        };

        // WITHIN GROUP is ordered-set aggregate syntax (percentile_cont, mode,
        // ...). SQLite has no equivalent; reject early with a clear
        // error.
        if !func.within_group.is_empty() {
            return Err(crate::errors::Error::forward_refusal(format!(
                "{} with WITHIN GROUP (ORDER BY ...) is not supported in SQLite. \
                 Ordered-set aggregates have no SQLite equivalent.",
                func.name
            )));
        }

        // IGNORE NULLS and RESPECT NULLS are the standard's null treatment for
        // window functions, and neither engine implements it: PostgreSQL 17.3
        // and SQLite 3.51.1 both answer a syntax error at NULLS. sqlparser
        // parses the clause for every dialect, with nothing on
        // `PostgreSqlDialect` gating it, so it arrives here on names SQLite
        // does provide (`lag`, `lead`, `first_value`, `last_value`,
        // `nth_value`) and would ride out through the builtin passthrough
        // below, which rebuilds with `..func`.
        if let Some(null_treatment) = func.null_treatment {
            return Err(crate::errors::Error::forward_refusal(format!(
                "{} with {null_treatment} is not supported in SQLite, which has no null treatment \
                 for window functions. PostgreSQL does not accept it either, so the input is not \
                 valid on the source side.",
                func.name
            )));
        }

        // Oracle's `KEEP (DENSE_RANK FIRST | LAST ORDER BY ...)` reaches here
        // only on a caller-built tree, since `PostgreSqlDialect` does not parse
        // it, and the builtin passthrough below would carry it out.
        if func.keep.is_some() {
            return Err(crate::errors::Error::forward_refusal(format!(
                "{} with KEEP (DENSE_RANK ...) is not supported in SQLite. PostgreSQL does not \
                 accept it either, so the input is not valid on the source side.",
                func.name
            )));
        }

        // A measurement over a geography column is curved-earth in PostgreSQL,
        // so it reaches SQLiteGIS under a different name. Decided here rather
        // than in `translate_function`, which sees no schema and so cannot tell
        // the two spatial types apart.
        if options.is_sqlitegis_enabled()
            && let Some(name) = last_ident(&func.name)
            && let Some(routed) = postgis::geography_measure_name(
                &name.value,
                function_argument_exprs(&func.args).first().copied(),
                schema,
                options,
            )?
        {
            return Ok(Expr::Function(Function {
                name: ObjectName::from(vec![Ident::new(routed)]),
                args: translate_function_arguments::<Forward, DB>(
                    &func.args, schema, options, emit,
                )?,
                ..func
            }));
        }

        // ST_Buffer on a geography column refuses: PostGIS buffers geography in
        // metres on the WGS84 ellipsoid, but the SQLiteGIS passthrough is
        // planar and reads the radius in degrees - wrong by ~111000.
        // See postgis.rs.
        if options.is_sqlitegis_enabled()
            && let Some(fname) = last_ident(&func.name)
            && let Some(msg) = postgis::geography_buffer_refusal(
                &fname.value,
                function_argument_exprs(&func.args).first().copied(),
                schema,
                options,
            )?
        {
            return Err(crate::errors::Error::forward_refusal(msg));
        }

        match translate_function(&func.name, &func.args, options) {
            FunctionTranslation::Rename(new_name) => {
                let args = translate_function_arguments_with::<Forward, DB>(
                    &func.args,
                    schema,
                    options,
                    emit,
                    &numeric_argument,
                )?;
                rebuilt_function(
                    ObjectName::from(vec![Ident::new(new_name)]),
                    func,
                    args,
                    None,
                    schema,
                    options,
                    emit,
                )
            }
            FunctionTranslation::WithArgs { name, args } => {
                reject_over_on_scalar(&func)?;
                Ok(simple_function_expr(&name, args, None))
            }
            FunctionTranslation::ToConcatenation => {
                // CONCAT(a, b, c) -> COALESCE(a, '') || COALESCE(b, '') ||
                // COALESCE(c, '') PostgreSQL's CONCAT ignores
                // NULLs; SQLite's || propagates them.
                let exprs: Vec<Expr> = function_argument_exprs(&func.args)
                    .into_iter()
                    .map(|e| concatenated_operand(e, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .map(wrap_with_coalesce)
                    .collect();
                build_concatenation(exprs).ok_or_else(|| {
                    crate::errors::Error::forward_refusal(
                        "CONCAT requires at least one argument".to_string(),
                    )
                })
            }
            FunctionTranslation::ToConcatenationWithSeparator => {
                // CONCAT_WS(sep, a, b, c) skips NULL value args and only
                // inserts the separator between non-NULL
                // values.
                let mut exprs: Vec<Expr> = function_argument_exprs(&func.args)
                    .into_iter()
                    .map(|e| concatenated_operand(e, schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?;
                if exprs.len() < 2 {
                    return Err(crate::errors::Error::forward_refusal(
                        "CONCAT_WS requires at least two arguments (separator and one value)"
                            .to_string(),
                    ));
                }
                let separator = exprs.remove(0);
                build_concat_ws_expression(&separator, exprs).ok_or_else(|| {
                    crate::errors::Error::forward_refusal(
                        "CONCAT_WS requires at least one value argument".to_string(),
                    )
                })
            }
            FunctionTranslation::DateTrunc => {
                reject_over_on_scalar(&func)?;
                // The written arguments, whose subqueries the scope finds by
                // address.
                let (field_str, ts_expr) =
                    literal_field_argument(&self.args, "date_trunc", "'day'")?;
                let operation = format!("date_trunc('{field_str}', {ts_expr})");
                // A timestamptz truncates the zone's wall clock and answers
                // an instant.
                let kind = temporal_kind_of(ts_expr, schema, options);
                if kind.is_none() {
                    unsettled_operand_refusal(&operation, ts_expr, schema, options)?;
                }
                let zoned = match kind {
                    Some(TemporalKind::TimestampTz) => {
                        Some(zoned_wall_clock(
                            &operation,
                            "truncate the wall clock of",
                            schema,
                            options,
                        )?)
                    }
                    _ => None,
                };
                let translated_ts = ts_expr.translate_with_warnings(schema, options, emit)?;
                guard(
                    &operation,
                    ts_expr,
                    translated_ts,
                    InfiniteAnswer::Same,
                    schema,
                    options,
                    |translated_ts| {
                        let wall_clock = match zoned {
                            Some(zoned) => {
                                let reads_twice =
                                    matches!(field_str.as_str(), "quarter" | "quarters")
                                        || zoned.local_reads_twice()
                                        || zoned.instant_reads_twice();
                                if reads_twice && !is_replayable(ts_expr, options) {
                                    return Err(reject_duplicated_operand(&operation, ts_expr));
                                }
                                zoned.local(translated_ts)
                            }
                            None => translated_ts,
                        };
                        let call = match field_str.as_str() {
                            // A full timestamp, the sub-granularity components
                            // zeroed rather than dropped, so the result
                            // compares against a stored value.
                            "second" | "seconds" => {
                                build_strftime_call("%Y-%m-%d %H:%M:%S", wall_clock)
                            }
                            "millisecond" | "milliseconds" => {
                                // SQLite %f prints three digits where
                                // PostgreSQL drops trailing zeros.
                                trim_trailing_zeros(build_strftime_call(
                                    "%Y-%m-%d %H:%M:%f",
                                    wall_clock,
                                ))
                            }
                            "minute" | "minutes" => {
                                build_strftime_call("%Y-%m-%d %H:%M:00", wall_clock)
                            }
                            "hour" | "hours" => {
                                build_strftime_call("%Y-%m-%d %H:00:00", wall_clock)
                            }
                            "day" | "days" => build_strftime_call("%Y-%m-%d 00:00:00", wall_clock),
                            "month" | "months" => {
                                build_strftime_call("%Y-%m-01 00:00:00", wall_clock)
                            }
                            "year" | "years" => {
                                build_strftime_call("%Y-01-01 00:00:00", wall_clock)
                            }
                            // Calendar arithmetic, not a format.
                            "week" | "weeks" => build_date_trunc_week_call(wall_clock),
                            "quarter" | "quarters" => build_date_trunc_quarter_call(wall_clock),
                            "decade" | "decades" => {
                                build_date_trunc_year_span_call(wall_clock, 10, 0)
                            }
                            "century" | "centuries" => {
                                build_date_trunc_year_span_call(wall_clock, 100, 1)
                            }
                            "millennium" | "millennia" => {
                                build_date_trunc_year_span_call(wall_clock, 1000, 1)
                            }
                            other => {
                                return Err(crate::errors::Error::forward_refusal(format!(
                                    "date_trunc('{other}', ...) is not supported by this translation. \
                            Supported: millisecond, second, minute, hour, day, week, month, \
                            quarter, year, decade, century, millennium, and their plurals."
                                )));
                            }
                        };
                        match zoned {
                            // The result is a timestamptz in every zone.
                            Some(zoned) => Ok(zoned.instant(call)),
                            None => Ok(call),
                        }
                    },
                )
            }
            FunctionTranslation::DatePart => {
                // date_part('field', expr) -> CAST(strftime(format, expr) AS
                // INTEGER/REAL)
                reject_over_on_scalar(&func)?;
                let (field_str, ts_expr) =
                    literal_field_argument(&self.args, "date_part", "'year'")?;
                let field = ExtractField::parse(&field_str).ok_or_else(|| {
                    crate::errors::Error::forward_refusal(format!(
                        "date_part('{field_str}', ...): PostgreSQL answers \
                         `unit \"{field_str}\" not recognized`"
                    ))
                })?;
                let operation = format!("date_part('{field_str}', {ts_expr})");
                // The offset fields answer the instant's UTC offset.
                if reads_offset(field) {
                    return zoned_offset_of(field, ts_expr, &operation, schema, options, emit);
                }
                // The same composite `extract(epoch from (a - b))` takes,
                // spelled as a function.
                if field == ExtractField::Epoch
                    && let Some(result) =
                        epoch_of_temporal_difference(ts_expr, schema, options, emit)
                {
                    return result;
                }
                zoned_date_part(field, ts_expr, &operation, schema, options, emit)
            }
            FunctionTranslation::ToChar => {
                reject_over_on_scalar(&func)?;
                let exprs = extract_exactly(&self.args, 2, "to_char")?;
                let ts_expr = exprs[0];
                let format_expr = exprs[1];
                let format_str = match format_expr {
                    Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(s), .. }) => {
                        s.clone()
                    }
                    _ => {
                        return Err(crate::errors::Error::forward_refusal("to_char: format argument must be a string literal known at \
                                         translation time (e.g., to_char(col, 'YYYY-MM-DD')). Dynamic \
                                         formats cannot be translated."
                            .to_string()));
                    }
                };
                let operation = format!("to_char({ts_expr}, '{format_str}')");
                crate::impls::zone_clock::zoned_to_char(
                    ts_expr,
                    &format_str,
                    &operation,
                    schema,
                    options,
                    emit,
                )
            }
            FunctionTranslation::ToRandomFloat => Ok(crate::impls::idioms::uniform_random_float()),
            FunctionTranslation::ToSubstrLeft => {
                let exprs = extract_exactly(&func.args, 2, "left")?;
                let s = exprs[0].translate_with_warnings(schema, options, emit)?;
                let n = exprs[1].translate_with_warnings(schema, options, emit)?;
                if !is_replayable(&n, options) {
                    return Err(reject_duplicated_operand("left", &n));
                }
                if !is_replayable(&s, options) {
                    return Err(reject_duplicated_operand("left", &s));
                }
                Ok(left_closed_form(s, n))
            }
            FunctionTranslation::ToSubstrRight => {
                let exprs = extract_exactly(&func.args, 2, "right")?;
                let s = exprs[0].translate_with_warnings(schema, options, emit)?;
                let n = exprs[1].translate_with_warnings(schema, options, emit)?;
                if !is_replayable(&n, options) {
                    return Err(reject_duplicated_operand("right", &n));
                }
                if !is_replayable(&s, options) {
                    return Err(reject_duplicated_operand("right", &s));
                }
                Ok(right_closed_form(s, n))
            }
            FunctionTranslation::ToTimestampEpoch => {
                let exprs = extract_exactly(&func.args, 1, "to_timestamp")?;
                subsecond_timestamp_from_epoch(
                    exprs[0],
                    exprs[0].translate_with_warnings(schema, options, emit)?,
                    schema,
                    options,
                )
            }
            FunctionTranslation::ToModulo => {
                // mod(a, b) → (a % b), with a plain operand brought onto the
                // other's minor-unit scale: mod(1.50, 2) is 1.50 in
                // PostgreSQL, and `150 % 2` answered 0.
                let exprs = extract_exactly(&func.args, 2, "mod")?;
                let (left, right) =
                    aligned_minor_unit_operands(exprs[0], exprs[1], schema, options, emit)?;
                Ok(Expr::Nested(Box::new(Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::Modulo,
                    right: Box::new(right),
                })))
            }
            FunctionTranslation::ToIntegerDiv => {
                // div(a, b) → CAST(a / b AS INTEGER), on operands at one
                // scale: div(1.50, 2) is 0 in PostgreSQL, and `CAST(150 / 2)`
                // answered 75, which reads as 0.75.
                let exprs = extract_exactly(&func.args, 2, "div")?;
                let (left, right) =
                    aligned_minor_unit_operands(exprs[0], exprs[1], schema, options, emit)?;
                Ok(Expr::Cast {
                    expr: Box::new(Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Divide,
                        right: Box::new(right),
                    }),
                    data_type: DataType::Integer(None),
                    format: None,
                    kind: CastKind::Cast,
                })
            }
            FunctionTranslation::ToTrunc => {
                let exprs = function_argument_exprs(&func.args);
                match exprs.len() {
                    1 => {
                        let operand = exprs[0];
                        match scale_of(operand, schema, options) {
                            Some(scale) if scale > 0 => {
                                // scale ≤ 18 by DDL enforcement; 10^18 <
                                // i64::MAX
                                debug_assert!(scale <= 18);
                                let translated =
                                    operand.translate_with_warnings(schema, options, emit)?;
                                // Integer division truncates toward zero,
                                // matching trunc semantics.
                                // Result at scale 0: trunc(amount) + 1 and
                                // WHERE trunc(amount) = 1
                                // work as plain integers.
                                let factor = integer_literal(10_i64.pow(scale));
                                Ok(Expr::Nested(Box::new(Expr::BinaryOp {
                                    left: Box::new(translated),
                                    op: BinaryOperator::Divide,
                                    right: Box::new(factor),
                                })))
                            }
                            _ => {
                                let expr =
                                    operand.translate_with_warnings(schema, options, emit)?;
                                Ok(Expr::Cast {
                                    expr: Box::new(expr),
                                    data_type: DataType::Integer(None),
                                    format: None,
                                    kind: CastKind::Cast,
                                })
                            }
                        }
                    }
                    2 => {
                        let operand = exprs[0];
                        let places_expr = exprs[1];
                        if let Some(source_scale) = scale_of(operand, schema, options) {
                            let Some(places) = integer_literal_value(places_expr) else {
                                return Err(crate::errors::Error::forward_refusal(format!(
                                    "trunc({operand}, n) over NUMERIC requires a literal n."
                                )));
                            };
                            let target = u32::try_from(places.max(0))
                                .ok()
                                .filter(|target| *target <= 18)
                                .ok_or_else(|| minor_unit_scale_error("trunc", places))?;
                            let translated =
                                operand.translate_with_warnings(schema, options, emit)?;
                            if places >= i64::from(source_scale) {
                                return super::expr::rescale_numeric_result(
                                    operand,
                                    translated,
                                    (source_scale, target),
                                    schema,
                                    options,
                                );
                            }
                            let discarded = i64::from(source_scale).saturating_sub(places);
                            if discarded >= 19 {
                                return Ok(Expr::Nested(Box::new(Expr::BinaryOp {
                                    left: Box::new(translated),
                                    op: BinaryOperator::Multiply,
                                    right: Box::new(integer_literal(0)),
                                })));
                            }
                            let discarded = u32::try_from(discarded)
                                .map_err(|_| minor_unit_scale_error("trunc", places))?;
                            let truncated = Expr::Nested(Box::new(Expr::BinaryOp {
                                left: Box::new(translated),
                                op: BinaryOperator::Divide,
                                right: Box::new(integer_literal(10_i64.pow(discarded))),
                            }));
                            Ok(if places < 0 {
                                rescale_minor_units(truncated, 0, discarded - source_scale)
                            } else {
                                truncated
                            })
                        } else {
                            let x = operand.translate_with_warnings(schema, options, emit)?;
                            truncate_to_scale(x, places_expr, schema, options, emit)
                        }
                    }
                    _ => {
                        Err(crate::errors::Error::forward_refusal(
                            "trunc() requires 1 or 2 arguments".to_string(),
                        ))
                    }
                }
            }
            FunctionTranslation::ToMakePrintf {
                format,
                arg_count,
                func_label,
                fractional_seconds,
            } => {
                let exprs = extract_exactly(&func.args, arg_count, func_label)?;
                let translated = exprs
                    .iter()
                    .map(|e| e.translate_with_warnings(schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?;
                for part in &translated {
                    if !is_replayable(part, options) {
                        return Err(reject_duplicated_operand(func_label, part));
                    }
                }
                Ok(make_closed_form(format, &translated, fractional_seconds))
            }
            FunctionTranslation::JsonExtractPath { function, text } => {
                let exprs = function_argument_exprs(&func.args);
                let Some((document, path)) =
                    exprs.split_first().filter(|(_, path)| !path.is_empty())
                else {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "{function} requires at least 2 arguments"
                    )));
                };
                let Some(elements) = path
                    .iter()
                    .map(|element| crate::impls::function_helpers::single_quoted_literal(element))
                    .collect::<Option<Vec<_>>>()
                else {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "{function} requires string literal keys for SQLite translation"
                    )));
                };
                crate::impls::translator_impls::expr::translate_json_extract_path(
                    function, document, &elements, text, schema, options, emit,
                )
            }
            FunctionTranslation::JsonSet { insert } => {
                let exprs = function_argument_exprs(&func.args);
                let label = if insert { "jsonb_insert" } else { "jsonb_set" };
                let ([target, path, value] | [target, path, value, _]) = exprs.as_slice() else {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "{label} takes a document, a path, a value, and optionally a flag, so {} \
                                 arguments cannot be translated.",
                        exprs.len()
                    )));
                };

                let sqlite_name = json_set_target_function(insert, exprs.get(3).copied(), label)?;
                let keys = json_keys_from_text_array(path, label)?;
                if !crate::impls::replay::is_replayable(target, options) {
                    return Err(crate::impls::replay::reject_duplicated_operand(label, target));
                }
                // A literal is never NULL here, so only another value needs
                // the NULL answer PostgreSQL's strict function gives, which
                // names the value twice.
                let strict = !matches!(
                    value,
                    Expr::Value(ValueWithSpan { value: literal, .. }) if *literal != Value::Null
                );
                if strict && !crate::impls::replay::is_replayable(value, options) {
                    return Err(crate::impls::replay::reject_duplicated_operand(label, value));
                }
                let value = value.translate_with_warnings(schema, options, emit)?;
                // The value is `jsonb` in PostgreSQL, so `'2'` means the number
                // 2. SQLite reads a bare text argument as a string, which would
                // store `"2"`, so it is wrapped rather than passed along.
                let json_value = simple_function_expr("json", vec![value.clone()], None);
                let written = crate::impls::translator_impls::expr::guarded_json_write(
                    &target.translate_with_warnings(schema, options, emit)?,
                    &keys,
                    "cannot set path in scalar",
                    |document, path| {
                        simple_function_expr(
                            sqlite_name,
                            vec![document, string_literal(&path), json_value],
                            None,
                        )
                    },
                );
                Ok(if strict { case_when(is_not_null(value), written, None) } else { written })
            }
            FunctionTranslation::Chr => {
                let exprs = extract_exactly(&func.args, 1, "chr")?;
                if crate::impls::function_helpers::integer_literal_value(exprs[0]) == Some(0) {
                    return Err(crate::errors::Error::forward_refusal(
                        "chr(0) has no answer: PostgreSQL refuses it with `null character not \
                         permitted`, since a NUL cannot live in a text value there, while \
                         SQLite's char(0) makes a one-byte string that length() then reads as \
                         empty. Write the code point you meant."
                            .to_string(),
                    ));
                }
                Ok(simple_function_expr(
                    "char",
                    vec![exprs[0].translate_with_warnings(schema, options, emit)?],
                    translate_window_type(func.over.as_ref(), schema, options, emit)?,
                ))
            }
            FunctionTranslation::JsonBuildArray => {
                let arguments = function_argument_exprs(&func.args)
                    .into_iter()
                    .map(|argument| json_value(argument, "json_build_array", schema, options, emit))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(simple_function_expr(
                    "json_array",
                    arguments,
                    translate_window_type(func.over.as_ref(), schema, options, emit)?,
                ))
            }
            FunctionTranslation::JsonBuildObject => {
                let exprs = function_argument_exprs(&func.args);
                if !exprs.len().is_multiple_of(2) {
                    return Err(crate::errors::Error::forward_refusal(
                        "json_build_object takes an even number of arguments, a key and a value \
                         for each pair, which PostgreSQL enforces too."
                            .to_string(),
                    ));
                }
                let mut arguments = Vec::with_capacity(exprs.len());
                for [key, value] in exprs.as_chunks::<2>().0 {
                    arguments.push(json_key(key, "json_build_object", schema, options, emit)?);
                    arguments.push(json_value(value, "json_build_object", schema, options, emit)?);
                }
                Ok(simple_function_expr(
                    "json_object",
                    arguments,
                    translate_window_type(func.over.as_ref(), schema, options, emit)?,
                ))
            }
            FunctionTranslation::JsonArrayLength => {
                // PostgreSQL answers `cannot get array length of a non-array`
                // where SQLite's json_array_length answers 0. SQLite cannot
                // raise inside an expression, so the guard answers NULL,
                // which is the shape division by zero already takes.
                let exprs = extract_exactly(&func.args, 1, "json_array_length")?;
                let translated = exprs[0].translate_with_warnings(schema, options, emit)?;
                if !is_replayable(&translated, options) {
                    return Err(reject_duplicated_operand("json_array_length", &translated));
                }
                let is_array = Expr::BinaryOp {
                    left: Box::new(simple_function_expr(
                        "json_type",
                        vec![translated.clone()],
                        None,
                    )),
                    op: BinaryOperator::Eq,
                    right: Box::new(string_literal("array")),
                };
                Ok(crate::impls::expr_helpers::case_when(
                    is_array,
                    simple_function_expr("json_array_length", vec![translated], None),
                    None,
                ))
            }
            FunctionTranslation::ToJson { whole_row } => {
                let exprs = extract_exactly(&func.args, 1, "to_json")?;
                let argument = exprs[0];
                if let Some(row) = options.trigger_row(argument) {
                    return row
                        .json_object(whole_row, schema)?
                        .translate_with_warnings(schema, options, emit);
                }

                // PostgreSQL answers `could not determine polymorphic type
                // because input has type unknown` for an untyped literal, so
                // `to_jsonb('x')` and `to_jsonb(NULL)` are not statements it
                // runs at all.
                if matches!(
                    argument,
                    Expr::Value(ValueWithSpan {
                        value: Value::SingleQuotedString(_) | Value::Null,
                        ..
                    })
                ) {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "to_json({argument}) has no type to convert: PostgreSQL answers `could \
                         not determine polymorphic type because input has type unknown` for an \
                         untyped literal, so this is not a statement the server runs. Write the \
                         type, as {argument}::text."
                    )));
                }
                Ok(json_argument(argument, "to_json", schema, options, emit)?.into_to_json())
            }
            FunctionTranslation::RowToJson => {
                let exprs = function_argument_exprs(&func.args);
                let row = match exprs.as_slice() {
                    [argument] => options.trigger_row(argument),
                    _ => None,
                };
                let Some(row) = row else {
                    return Err(crate::errors::Error::forward_refusal(
                        "row_to_json() is not available in SQLite (no record/row types). Inside a \
                         row trigger, row_to_json(NEW) and row_to_json(OLD) translate."
                            .to_string(),
                    ));
                };
                row.json_object("json_build_object", schema)?
                    .translate_with_warnings(schema, options, emit)
            }
            FunctionTranslation::Extremum { greatest } => {
                let exprs = function_argument_exprs(&func.args);
                let character =
                    crate::impls::expression_type::call_type_name(self, schema, options)?
                        .is_some_and(|name| crate::impls::character::is_character_type_name(&name));
                let arguments = exprs
                    .iter()
                    .map(|expr| {
                        let translated = numeric_argument(expr, emit)?;
                        Ok(if character {
                            crate::impls::character::collated(translated)
                        } else {
                            translated
                        })
                    })
                    .collect::<Result<Vec<_>, crate::errors::Error>>()?;
                let label = if greatest { "greatest" } else { "least" };
                if arguments.len() >= 2 {
                    for arg in &arguments {
                        if !is_replayable(arg, options) {
                            return Err(reject_duplicated_operand(label, arg));
                        }
                    }
                }
                null_ignoring_extremum(&arguments, greatest, label)
            }
            FunctionTranslation::NumericNullIf => {
                reject_over_on_scalar(&func)?;
                let arguments = extract_exactly(&func.args, 2, "nullif")?;
                let storage = arguments
                    .iter()
                    .filter_map(|argument| scale_of(argument, schema, options))
                    .max()
                    .unwrap_or(0);
                let result_scale =
                    crate::impls::shared_helpers::numeric_scale(arguments[0], schema, options)?;
                let Some(result_scale) = result_scale.filter(|_| storage > 0) else {
                    let translated = arguments
                        .iter()
                        .map(|argument| argument.translate_with_warnings(schema, options, emit))
                        .collect::<Result<Vec<_>, _>>()?;
                    return Ok(simple_function_expr("nullif", translated, None));
                };
                let comparison_scale = arguments
                    .iter()
                    .filter_map(|argument| {
                        crate::impls::shared_helpers::numeric_scale(argument, schema, options)
                            .ok()
                            .flatten()
                    })
                    .fold(storage, u32::max);
                let translated = arguments
                    .iter()
                    .map(|argument| {
                        super::expr::scale_or_translate(
                            argument,
                            Some(comparison_scale),
                            schema,
                            options,
                            emit,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let compared = simple_function_expr("nullif", translated, None);
                Ok(if comparison_scale > result_scale {
                    Expr::Nested(Box::new(Expr::BinaryOp {
                        left: Box::new(compared),
                        op: BinaryOperator::Divide,
                        right: Box::new(integer_literal(
                            10_i64.pow(comparison_scale - result_scale),
                        )),
                    }))
                } else {
                    compared
                })
            }
            FunctionTranslation::NumericRound => {
                let exprs = function_argument_exprs(&func.args);
                // `round(x)` and `round(x, n)` over anything that is not minor
                // units are SQLite's own round, which already agrees with
                // PostgreSQL on a float.
                // `round(v)` over minor units is `round(v, 0)`: SQLite's own
                // round is the identity on the stored integer, so it answered
                // the unrounded value.
                if let [value] = exprs.as_slice()
                    && let Some(scale) = scale_of(value, schema, options).filter(|s| *s > 0)
                {
                    let translated = value.translate_with_warnings(schema, options, emit)?;
                    return Ok(rescale_minor_units(translated, scale, 0));
                }
                let [value, places] = exprs.as_slice() else {
                    return Ok(simple_function_expr(
                        "round",
                        exprs
                            .iter()
                            .map(|arg| arg.translate_with_warnings(schema, options, emit))
                            .collect::<Result<Vec<_>, _>>()?,
                        translate_window_type(func.over.as_ref(), schema, options, emit)?,
                    ));
                };
                // `round(x, -k)` over a plain number rounds to a multiple of
                // `10^k`, which PostgreSQL answers at scale 0: round(123, -1)
                // is 120. The places argument being negative used to take the
                // refusal meant for a non-literal one.
                if scale_of(value, schema, options).is_none_or(|scale| scale == 0)
                    && let Some(negative) = integer_literal_value(places).filter(|n| *n < 0)
                    && let Ok(digits) = u32::try_from(-negative)
                {
                    let translated = value.translate_with_warnings(schema, options, emit)?;
                    return Ok(round_to_multiple_of_ten(translated, 0, digits));
                }
                let Some(scale) = scale_of(value, schema, options) else {
                    return Ok(simple_function_expr(
                        "round",
                        vec![
                            value.translate_with_warnings(schema, options, emit)?,
                            places.translate_with_warnings(schema, options, emit)?,
                        ],
                        translate_window_type(func.over.as_ref(), schema, options, emit)?,
                    ));
                };
                let Some(written) = integer_literal_value(places) else {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "round({value}, {places}) over a NUMERIC needs the number of places as a \
                         literal, since the value is held as minor units and the rounding is \
                         integer arithmetic decided at translation time."
                    )));
                };
                let translated = value.translate_with_warnings(schema, options, emit)?;
                // Rounding to no places, or to a multiple of ten, answers a
                // whole number, which is scale 0 here as it is for `floor`,
                // `ceil` and `trunc`.
                if written <= 0 {
                    let digits = u32::try_from(-written).unwrap_or(0);
                    return Ok(round_to_multiple_of_ten(translated, scale, digits));
                }
                let target = u32::try_from(written)
                    .ok()
                    .filter(|target| *target <= 18)
                    .ok_or_else(|| minor_unit_scale_error("round", written))?;
                super::expr::rescale_numeric_result(
                    value,
                    translated,
                    (scale, target),
                    schema,
                    options,
                )
            }
            FunctionTranslation::StringAgg => {
                let mut args =
                    translate_function_arguments::<Forward, DB>(&func.args, schema, options, emit)?;
                if let FunctionArguments::List(list) = &mut args
                    && list.duplicate_treatment == Some(DuplicateTreatment::Distinct)
                    && list.args.len() == 2
                {
                    // SQLite answers `DISTINCT aggregates must have exactly one
                    // argument`, in every version, so the separator has to go.
                    // The one group_concat then uses is a comma, which is the
                    // separator nearly every caller passes, and any other has
                    // no faithful form: replacing commas in the joined result
                    // would corrupt any value that contains one.
                    let comma_separated = matches!(
                        list.args.last(),
                        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(
                            ValueWithSpan { value: Value::SingleQuotedString(separator), .. },
                        )))) if separator == ","
                    );
                    if !comma_separated {
                        return Err(crate::errors::Error::forward_refusal("string_agg(DISTINCT x, sep) has no SQLite form unless the separator \
                                         is a comma: group_concat takes no separator argument beside \
                                         DISTINCT, and it joins with a comma. Drop the DISTINCT and \
                                         de-duplicate in a subquery, or use a comma."
                            .to_string()));
                    }
                    list.args.truncate(1);
                }

                let filter = func.filter.clone();
                Ok(rebuilt_function(
                    ObjectName::from(vec![Ident::new("group_concat")]),
                    func,
                    args,
                    filter,
                    schema,
                    options,
                    emit,
                )?)
            }
            FunctionTranslation::CharLength { label } => {
                let exprs = extract_exactly(&func.args, 1, label)?;
                let argument = exprs[0];
                // PostgreSQL has no char_length over anything but text:
                // `char_length(u)` on a uuid column answers `function
                // char_length(uuid) does not exist`. SQLite's length takes the
                // column anyway and counts a blob's bytes, so a UUID stored as
                // one answered 16 for a query PostgreSQL never runs.
                if resolves_to_non_textual_column(argument, schema, options)? {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "{label}({argument}) has no PostgreSQL meaning: {label} is defined over \
                                 text, and this column is not. PostgreSQL answers `function {label}(...) \
                                 does not exist`. Use length() for a binary column, or cast the operand \
                                 to text."
                    )));
                }
                Ok(simple_function_expr(
                    "length",
                    vec![argument.translate_with_warnings(schema, options, emit)?],
                    translate_window_type(func.over.as_ref(), schema, options, emit)?,
                ))
            }
            FunctionTranslation::Quote { nullable } => {
                let label = if nullable { "quote_nullable" } else { "quote_literal" };
                let exprs = extract_exactly(&func.args, 1, label)?;
                // PostgreSQL casts to text before quoting, so
                // `quote_literal(42)` is the four characters
                // `'42'`. SQLite's `quote` renders a
                // number as a bare numeric literal instead, which is different
                // SQL from a function whose whole purpose is building SQL.
                let quoted = simple_function_expr(
                    "quote",
                    vec![Expr::Cast {
                        expr: Box::new(exprs[0].translate_with_warnings(schema, options, emit)?),
                        data_type: DataType::Text,
                        format: None,
                        kind: CastKind::Cast,
                    }],
                    None,
                );
                if nullable {
                    return Ok(quoted);
                }
                // `quote` answers the bare word NULL for a NULL argument, which
                // is what quote_nullable wants and quote_literal does not. Any
                // other argument comes back wrapped in apostrophes, so the
                // string `NULL` quotes to a six character `'NULL'` and this
                // comparison cannot mistake it for the absent value.
                Ok(simple_function_expr("NULLIF", vec![quoted, string_literal("NULL")], None))
            }
            FunctionTranslation::JsonTypeof => {
                let exprs = extract_exactly(&func.args, 1, "json_typeof")?;
                let document = exprs[0].translate_with_warnings(schema, options, emit)?;
                Ok(postgres_json_type_name(simple_function_expr("json_type", vec![document], None)))
            }
            FunctionTranslation::JsonAgg => {
                let exprs = function_argument_exprs(&func.args);
                let [argument] = exprs.as_slice() else {
                    return Err(crate::errors::Error::forward_refusal(
                        "json_agg takes exactly one argument".to_string(),
                    ));
                };
                let element = json_value(argument, "json_agg", schema, options, emit)?;
                let mut args =
                    translate_function_arguments::<Forward, DB>(&func.args, schema, options, emit)?;
                replace_argument(&mut args, 0, element);
                let filter = func.filter.clone();
                let aggregate = rebuilt_function(
                    ObjectName::from(vec![Ident::new("json_group_array")]),
                    func,
                    args,
                    filter,
                    schema,
                    options,
                    emit,
                )?;

                // PostgreSQL answers NULL over no rows where json_group_array
                // answers an empty array. An aggregate over one row or more
                // always has an element, so `[]` can only mean no rows.
                Ok(crate::impls::idioms::nullif_empty_json_array(aggregate))
            }
            FunctionTranslation::JsonObjectAgg => {
                let exprs = function_argument_exprs(&func.args);
                let [key, value] = exprs.as_slice() else {
                    return Err(crate::errors::Error::forward_refusal(
                        "json_object_agg takes exactly two arguments, a key and a value"
                            .to_string(),
                    ));
                };
                let key = json_key(key, "json_object_agg", schema, options, emit)?;
                let value = json_value(value, "json_object_agg", schema, options, emit)?;
                let mut args =
                    translate_function_arguments::<Forward, DB>(&func.args, schema, options, emit)?;
                replace_argument(&mut args, 0, key);
                replace_argument(&mut args, 1, value);
                let filter = func.filter.clone();
                let aggregate = rebuilt_function(
                    ObjectName::from(vec![Ident::new("json_group_object")]),
                    func,
                    args,
                    filter,
                    schema,
                    options,
                    emit,
                )?;
                // PostgreSQL returns NULL over no rows; json_group_object
                // returns '{}'. An aggregate over one or more
                // rows always has at least one key, so '{}' can
                // only mean no rows.
                Ok(crate::impls::idioms::nullif_empty_json_object(aggregate))
            }
            FunctionTranslation::ArrayAgg => {
                // Same NULLIF wrapper as JsonAgg, but without the json()
                // wrapping since array_agg accumulates regular
                // scalar values, not JSON documents. The filter
                // is kept natively (3.47 floor).
                array::refuse_blob_element(
                    extract_exactly(&func.args, 1, "array_agg")?[0],
                    schema,
                    options,
                )?;
                let translated_args_list =
                    translate_function_arguments::<Forward, DB>(&func.args, schema, options, emit)?;
                let filter = func.filter.clone();
                let aggregate = rebuilt_function(
                    ObjectName::from(vec![Ident::new("json_group_array")]),
                    func,
                    translated_args_list,
                    filter,
                    schema,
                    options,
                    emit,
                )?;
                // PostgreSQL returns NULL over no rows; json_group_array
                // returns '[]'. The reverse translator restores
                // json_agg from this shape (indistinguishable
                // without type information, documented in the
                // reverse arm comment).
                Ok(crate::impls::idioms::nullif_empty_json_array(aggregate))
            }
            FunctionTranslation::BooleanAggregate { conjunction } => {
                extract_exactly(&func.args, 1, &func.name.to_string())?;
                let mut args =
                    translate_function_arguments::<Forward, DB>(&func.args, schema, options, emit)?;
                if let FunctionArguments::List(list) = &mut args
                    && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(operand))) =
                        list.args.first_mut()
                {
                    let read = core::mem::replace(operand, Expr::Value(Value::Null.into()));
                    *operand = crate::impls::idioms::boolean_truthiness(read);
                }
                let mut func = func;
                let filter = func.filter.take();
                rebuilt_function(
                    ObjectName::from(vec![Ident::new(if conjunction { "min" } else { "max" })]),
                    func,
                    args,
                    filter,
                    schema,
                    options,
                    emit,
                )
            }
            FunctionTranslation::AsciiCodePoint => {
                let exprs = extract_exactly(&func.args, 1, "ascii")?;
                if !is_replayable(exprs[0], options) {
                    return Err(reject_duplicated_operand("ascii", exprs[0]));
                }
                Ok(crate::impls::idioms::ascii_code_point(
                    exprs[0].translate_with_warnings(schema, options, emit)?,
                ))
            }
            FunctionTranslation::CaseFold(case) => {
                let exprs = extract_exactly(&func.args, 1, &func.name.to_string())?;
                reject_over_on_scalar(&func)?;
                let function = case_fold::fold_function(case, &func, &exprs, schema, options)?;
                Ok(simple_function_expr(
                    function,
                    vec![exprs[0].translate_with_warnings(schema, options, emit)?],
                    None,
                ))
            }
            FunctionTranslation::NumericCeil => {
                let exprs = extract_exactly(&func.args, 1, "ceiling")?;
                reject_over_on_scalar(&func)?;
                let operand = exprs[0];
                match scale_of(operand, schema, options) {
                    Some(scale) if scale > 0 => {
                        // scale ≤ 18 by DDL enforcement; 10^scale fits i64
                        debug_assert!(scale <= 18);
                        let x = operand.translate_with_warnings(schema, options, emit)?;
                        Ok(ceil_numeric_of(x, 10_i64.pow(scale)))
                    }
                    _ => {
                        let translated = operand.translate_with_warnings(schema, options, emit)?;
                        if options.is_math_functions_available() {
                            Ok(simple_function_expr("ceiling", vec![translated], None))
                        } else {
                            Err(crate::errors::Error::forward_refusal(math_not_declared("ceiling")))
                        }
                    }
                }
            }
            FunctionTranslation::ToCbrt => {
                let exprs = extract_exactly(&func.args, 1, "cbrt")?;
                let x = exprs[0].translate_with_warnings(schema, options, emit)?;
                if !is_replayable(&x, options) {
                    return Err(reject_duplicated_operand("cbrt", &x));
                }
                Ok(cube_root_closed_form(x))
            }
            FunctionTranslation::IsFinite => {
                reject_over_on_scalar(&func)?;
                let exprs = extract_exactly(&func.args, 1, "isfinite")?;
                let untyped = single_quoted_literal(exprs[0]).is_some()
                    || matches!(exprs[0], Expr::Value(ValueWithSpan { value: Value::Null, .. }));
                if untyped {
                    return Err(crate::errors::Error::forward_refusal(
                        "function isfinite(unknown) is not unique: PostgreSQL cannot choose \
                         between its date, timestamp, timestamptz and interval forms for an \
                         untyped literal. Cast the literal to the type it stands for."
                            .to_string(),
                    ));
                }
                let operand = exprs[0].translate_with_warnings(schema, options, emit)?;
                Ok(Expr::In {
                    expr: Box::new(operand),
                    target: sqlparser::ast::InTarget::List(vec![
                        string_literal(crate::impls::temporal_literals::INFINITY),
                        string_literal(crate::impls::temporal_literals::NEGATIVE_INFINITY),
                    ]),
                    negated: true,
                    global: false,
                })
            }
            FunctionTranslation::LocalClock { which } => {
                reject_over_on_scalar(&func)?;
                // The clock holds whole seconds, so a precision narrows
                // nothing.
                let name = which.name();
                let precision_form = match &func.args {
                    FunctionArguments::None => None,
                    FunctionArguments::List(_) => {
                        Some(matches!(
                            function_argument_exprs(&func.args).as_slice(),
                            [
                                Expr::Value(ValueWithSpan {
                                    value: Value::Number(digits, ..),
                                    ..
                                })
                            ] if !digits.contains(['.', 'e', 'E'])
                        ))
                    }
                    FunctionArguments::Subquery(_) => Some(false),
                };
                let invalid = match precision_form {
                    None => false,
                    Some(precision) => {
                        which == crate::impls::zone_clock::LocalClock::Date || !precision
                    }
                };
                if invalid {
                    return Err(crate::errors::Error::forward_refusal(format!(
                        "PostgreSQL answers a syntax error for this argument form of {name}, \
                         which takes no argument or one integer-constant precision in \
                         parentheses."
                    )));
                }
                crate::impls::zone_clock::local_clock_clock(which, schema, options)
            }
            FunctionTranslation::ToLowerHex => {
                let exprs = extract_exactly(&func.args, 2, "encode")?;
                crate::impls::translator_impls::blob_operator::lower_hex(
                    "encode",
                    exprs[0],
                    exprs[0].translate_with_warnings(schema, options, emit)?,
                    options,
                )
            }
            FunctionTranslation::ToUnhex => {
                let exprs = extract_exactly(&func.args, 2, "decode")?;
                Ok(simple_function_expr(
                    "unhex",
                    vec![exprs[0].translate_with_warnings(schema, options, emit)?],
                    None,
                ))
            }
            FunctionTranslation::Array(kind) => {
                array::translate_array_function(kind, &func.args, schema, options, emit)
            }
            FunctionTranslation::Unsupported(msg) => {
                Err(crate::errors::Error::forward_refusal(msg))
            }
            FunctionTranslation::SessionRead(read) => {
                session_variable::translate_session_read(&read, schema, options)
            }
            FunctionTranslation::PassThrough => {
                if last_ident(&func.name)
                    .is_some_and(|name| name.value.eq_ignore_ascii_case("coalesce"))
                    && let [argument] = function_argument_exprs(&func.args).as_slice()
                {
                    return numeric_argument(argument, emit);
                }
                let translated_args = translate_function_arguments_with::<Forward, DB>(
                    &func.args,
                    schema,
                    options,
                    emit,
                    &numeric_argument,
                )?;
                let mut func = func;
                let filter = core::mem::take(&mut func.filter);
                rebuilt_function(
                    func.name.clone(),
                    func,
                    translated_args,
                    filter,
                    schema,
                    options,
                    emit,
                )
            }
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sqlparser::ast::{
        Function, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArgumentList,
        FunctionArguments, Ident, ObjectName, ObjectNamePart,
    };

    use super::{build_concat_ws_expression, map_expression_argument, wrap_with_coalesce};
    use crate::{
        impls::{
            shared_helpers::function_argument_exprs,
            test_fixtures::{empty_schema, parse_expr},
        },
        prelude::{Pg2SqliteOptions, Translator},
    };

    #[test]
    fn expression_argument_mapping_preserves_names_and_operators()
    -> Result<(), crate::errors::Error> {
        let original = FunctionArgExpr::Expr(parse_expr("character_column"));
        let converted = FunctionArgExpr::Expr(parse_expr("CAST(character_column AS TEXT)"));
        let arguments = [
            (
                FunctionArg::Named {
                    name: Ident::with_quote('"', "Argument"),
                    arg: original.clone(),
                    operator: FunctionArgOperator::RightArrow,
                },
                FunctionArg::Named {
                    name: Ident::with_quote('"', "Argument"),
                    arg: converted.clone(),
                    operator: FunctionArgOperator::RightArrow,
                },
            ),
            (
                FunctionArg::ExprNamed {
                    name: parse_expr("argument_name + 1"),
                    arg: original.clone(),
                    operator: FunctionArgOperator::Assignment,
                },
                FunctionArg::ExprNamed {
                    name: parse_expr("argument_name + 1"),
                    arg: converted.clone(),
                    operator: FunctionArgOperator::Assignment,
                },
            ),
            (FunctionArg::Unnamed(original), FunctionArg::Unnamed(converted)),
        ];
        for (argument, expected) in arguments {
            let actual = map_expression_argument(&argument, |expression| {
                assert_eq!(*expression, parse_expr("character_column"));
                Ok::<_, crate::errors::Error>(sqlparser::ast::Expr::Cast {
                    kind: sqlparser::ast::CastKind::Cast,
                    expr: Box::new(expression.clone()),
                    data_type: sqlparser::ast::DataType::Text,
                    format: None,
                })
            })?;
            assert_eq!(actual, expected);
        }
        Ok(())
    }

    fn refuse_expression_conversion(
        _: &sqlparser::ast::Expr,
    ) -> Result<sqlparser::ast::Expr, crate::errors::Error> {
        Err(crate::errors::Error::forward_refusal("Conversion refused".to_owned()))
    }

    #[test]
    fn expression_argument_mapping_preserves_wildcards() -> Result<(), crate::errors::Error> {
        let arguments = [
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard),
            FunctionArg::Named {
                name: Ident::new("columns"),
                arg: FunctionArgExpr::QualifiedWildcard(ObjectName(vec![
                    ObjectNamePart::Identifier(Ident::new("source")),
                ])),
                operator: FunctionArgOperator::Equals,
            },
        ];
        for argument in arguments {
            let actual = map_expression_argument(&argument, refuse_expression_conversion)?;
            assert_eq!(actual, argument);
        }
        Ok(())
    }

    #[test]
    fn expression_argument_mapping_propagates_conversion_errors() {
        let argument = FunctionArg::Unnamed(FunctionArgExpr::Expr(parse_expr("character_column")));
        let refusal = || crate::errors::Error::forward_refusal("Conversion refused".to_owned());
        let actual = map_expression_argument(&argument, refuse_expression_conversion);
        assert_eq!(actual.map_err(|error| error.to_string()), Err(refusal().to_string()));
    }

    #[test]
    fn helper_functions_cover_none_args_passthrough_and_separator_builder() {
        let no_arguments = function_argument_exprs(&FunctionArguments::None);
        assert!(no_arguments.is_empty(), "a bare call carries no argument, got {no_arguments:?}");

        let concatenated = build_concat_ws_expression(
            &parse_expr("','"),
            vec![parse_expr("a"), parse_expr("b"), parse_expr("c")],
        )
        .expect("concat_ws helper should return expression");
        let sql = concatenated.to_string();
        assert!(sql.contains("CASE WHEN"), "expected CASE-based concat_ws expression: {sql}");
        assert!(
            sql.contains("||"),
            "expected concatenation operators in concat_ws expression: {sql}"
        );
    }

    #[test]
    fn concat_ws_supports_expr_named_arguments() {
        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let func = Function {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("concat_ws"))]),
            uses_odbc_syntax: false,
            keep: None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![
                    FunctionArg::ExprNamed {
                        name: parse_expr("sep"),
                        arg: FunctionArgExpr::Expr(parse_expr("','")),
                        operator: FunctionArgOperator::Equals,
                    },
                    FunctionArg::ExprNamed {
                        name: parse_expr("lhs"),
                        arg: FunctionArgExpr::Expr(parse_expr("first_name")),
                        operator: FunctionArgOperator::Equals,
                    },
                    FunctionArg::ExprNamed {
                        name: parse_expr("rhs"),
                        arg: FunctionArgExpr::Expr(parse_expr("last_name")),
                        operator: FunctionArgOperator::Equals,
                    },
                ],
                clauses: vec![],
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: vec![],
            parameters: FunctionArguments::None,
        };

        let translated = func.translate(&schema, &options).expect("concat_ws should translate");
        assert!(
            translated.to_string().contains("CASE WHEN"),
            "concat_ws should use CASE expressions to skip NULL values: {}",
            translated
        );
        assert!(
            translated.to_string().contains("first_name"),
            "concat_ws should preserve column names: {}",
            translated
        );
    }

    #[test]
    fn wrap_with_coalesce_wraps_expr_with_empty_string_default() {
        let expr = parse_expr("col");
        let wrapped = wrap_with_coalesce(expr);
        assert_eq!(wrapped.to_string(), "COALESCE(col, '')");
    }

    /// Flipped F35 pin. This asserted that the factor's *text* matched
    /// `format!("{:.10}", 10f64.powi(digits))` down to -12, which pinned a
    /// rendering rather than a number and which is exactly the clamp that made
    /// every scale below -10 a literal zero.
    #[test]
    fn literal_power_of_ten_writes_the_exact_factor() {
        for digits in -323..=18 {
            let written: f64 =
                super::literal_power_of_ten(digits).parse().expect("the factor parses");
            // Against the decimal rather than `powi`, which underflows to zero
            // at -323 where the written literal is exact. That limit is what
            // the clamp inherited.
            let expected: f64 = format!("1e{digits}").parse().expect("the reference parses");
            // Bit identity: the two spellings must denote the same double, not
            // merely a close one.
            assert_eq!(written.to_bits(), expected.to_bits(), "digits = {digits}");
        }

        // The clamp used to round this one away entirely.
        assert_eq!(super::literal_power_of_ten(-11), "0.00000000001");
        assert_eq!(format!("{:.10}", 10f64.powi(-11)), "0.0000000000");
    }
}
