//! Translation of PostgreSQL arrays onto the SQLite `json1` extension.
//!
//! SQLite has no array type. Under
//! [`crate::traits::ArrayRepresentation::Json`] an array column becomes a
//! `TEXT` column holding a JSON array and every array operation is rewritten
//! against `json_array`, `json_array_length`, `json_insert`, `json_each`, and
//! `json_group_array`. With no representation configured every array construct
//! is rejected instead, so a schema that silently loses its arrays cannot be
//! emitted by accident.
//!
//! # Limits of the mapping
//!
//! * Only one-dimensional arrays of scalars round-trip. `json_each` returns a
//!   nested array or object as JSON text, which `json_group_array` re-encodes
//!   as a plain string, so `array_ndims`, `array_dims`, and slice subscripts
//!   stay errors.
//! * The forms that rebuild an array (`array_to_string`, `array_positions`,
//!   `array_remove`, `array_replace`) need SQLite 3.44 or newer for `ORDER BY`
//!   inside an aggregate.
//! * `unnest` translates only over a self-contained array. PostgreSQL reads
//!   `FROM t, unnest(t.col)` as an implicit LATERAL, which SQLite has no
//!   equivalent for.
//! * An element stored as a BLOB is refused, because SQLite's JSON functions
//!   take no BLOB argument. The element's type is read from a column, a cast, a
//!   literal, a call, a `CASE` or a scalar subquery, so a call to a function
//!   the schema does not declare still fails in SQLite.

use core::ops::ControlFlow;

use sql_traits::{traits::DataTypeLike as _, utils::walk::walk_expressions};
use sqlparser::ast::{
    BinaryOperator, CastKind, DataType, Expr, FunctionArg, FunctionArgExpr, FunctionArgumentClause,
    FunctionArguments, Ident, InTarget, LikeKind, ObjectName, OrderByExpr, OrderByOptions, Query,
    SelectItem, SetExpr, SetOperator, SetQuantifier, TableAlias, TableFactor, TableWithJoins,
    Value, ValueWithSpan, WindowSpec, WindowType,
};
use sqlparser_expr_eval::syntax::unnest;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expr_helpers::{case_when, is_not_null, is_null, null_safe_eq, null_safe_neq},
        function_helpers::{
            extract_exactly, integer_literal, integer_literal_value, positional_arity,
            simple_function_expr, string_literal,
        },
        query_builder::{
            from_relation, make_query, make_simple_select, single_expr_query, table_function_factor,
        },
        replay::{is_replayable, reject_duplicated_operand},
        translator_impls::{check_triggers::and, definer_helper::helper_rows},
    },
    prelude::Pg2SqliteOptions,
    traits::{ArrayRepresentation, translator::TranslatorWithContext},
};

/// Column of `json_each` holding the element value.
const VALUE_COLUMN: &str = "value";
/// Column of `json_each` holding the zero-based element index.
const KEY_COLUMN: &str = "key";
/// Column of `json_tree` numbering the elements in document order.
const ID_COLUMN: &str = "id";
/// Column of `json_tree` naming the JSON type of the element.
const TYPE_COLUMN: &str = "type";

/// Which half of a concatenation a row came from, so the two orderings do not
/// interleave once both `key` sequences restart at zero.
const SIDE_COLUMN: &str = "pg2sqlite_side";

/// Alias for the derived table holding both halves.
const HALVES_ALIAS: &str = "pg2sqlite_halves";

/// Alias of the one-row derived table binding the operands a walk over
/// `json_each` reads.
const OPERANDS_ALIAS: &str = "pg2sqlite_operands";

/// Alias for the derived table pairing each key with its value.
const PAIRS_ALIAS: &str = "pg2sqlite_pairs";

/// Column of [`PAIRS_ALIAS`] holding the value of the key in the same row.
const PAIRED_COLUMN: &str = "pg2sqlite_paired";

/// Prefix of the columns of [`OPERANDS_ALIAS`], one per bound operand.
const OPERAND_COLUMN: &str = "pg2sqlite_operand";

/// True when the caller opted into the JSON array representation.
#[must_use]
pub(crate) fn is_json_array_representation(options: &Pg2SqliteOptions) -> bool {
    matches!(options.get_array_representation(), Some(ArrayRepresentation::Json))
}

/// Message explaining that an array construct needs a storage representation
/// before it can be translated.
#[must_use]
pub(crate) fn representation_required_message(construct: &str) -> String {
    format!(
        "{construct} needs an array representation: SQLite has no array type, so pg2sqlite only \
         emits array translations when the caller declares how arrays are stored. Call \
         `Pg2SqliteOptions::with_array_representation(ArrayRepresentation::Json)` to store arrays \
         as JSON array text and translate array operations through the json1 extension."
    )
}

/// [`representation_required_message`] as an error.
#[must_use]
pub(crate) fn representation_required(construct: &str) -> Error {
    Error::forward_refusal(representation_required_message(construct))
}

/// Message for an array construct with no faithful `json1` form, even under
/// [`ArrayRepresentation::Json`].
#[must_use]
pub(crate) fn no_json_message(construct: &str, hint: &str) -> String {
    format!("{construct} has no equivalent over SQLite's JSON arrays. {hint}")
}

/// [`no_json_message`] as an error.
#[must_use]
pub(crate) fn no_json_equivalent(construct: &str, hint: &str) -> Error {
    Error::forward_refusal(no_json_message(construct, hint))
}

/// The refusal a column argument answers, which PostgreSQL reads as an
/// implicit LATERAL and SQLite has no equivalent for. `kept` says which
/// column the alias cannot keep named.
#[must_use]
fn implicit_lateral_refusal(construct: &str, kept: &str) -> Error {
    no_json_equivalent(
        construct,
        &format!(
            "PostgreSQL reads it as an implicit LATERAL, which SQLite has no equivalent for, and \
             SQLite accepts no column list on a table alias, so {kept}. Write `FROM t, \
             json_each(t.col) AS e` and read `e.value`."
        ),
    )
}

/// True when a value of `data_type` lands as a BLOB on the replica.
#[must_use]
pub(crate) fn stored_as_blob<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> bool {
    matches!(
        super::data_type::translate_data_type(data_type, schema, options),
        Ok(DataType::Blob(_))
    )
}

/// The refusal an array of `element` earns when `element` lands as a BLOB.
///
/// The replica builds every array with `json_array` or `json_group_array`, and
/// both answer `JSON cannot hold BLOB values` at run time for a BLOB argument.
#[must_use]
pub(crate) fn blob_element_refusal<DB: sql_traits::traits::DatabaseLike>(
    element: &DB::DataType,
    schema: &DB,
) -> Error {
    let uuid_hint = if super::uuid::is_uuid_data_type(element, schema) {
        ", or store UUIDs as text with UuidRepresentation::Text"
    } else {
        ""
    };
    let element = element.spelled(schema);
    Error::forward_refusal(format!(
        "{element}[] cannot be translated: the replica stores every array as JSON, and a JSON \
         array cannot hold the BLOB {element} is stored as. Keep the elements in rows of their \
         own, or convert each one to text first{uuid_hint}."
    ))
}

/// Refuses `element` as an array element when its type lands as a BLOB.
///
/// # Errors
///
/// Returns [`blob_element_refusal`] for a BLOB-stored element, and propagates
/// what [`crate::impls::expression_type::type_name`] fails with.
pub(crate) fn refuse_blob_element<DB: sql_traits::traits::DatabaseLike>(
    element: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(element_type) = crate::impls::expression_type::type_name(element, schema, options)?
        .and_then(|name| crate::impls::expression_type::parse_type_name(&name))
    else {
        return Ok(());
    };
    if stored_as_blob(
        crate::impls::type_kind::written_type(&element_type, schema).as_ref(),
        schema,
        options,
    ) {
        return Err(blob_element_refusal(
            crate::impls::type_kind::written_type(&element_type, schema).as_ref(),
            schema,
        ));
    }
    Ok(())
}

/// `json_each(<array>)` as a `FROM` item.
#[must_use]
fn json_each_factor(array: Expr) -> TableFactor {
    table_function_factor("json_each", vec![array], None, false)
}

/// A bare `value` / `key` reference to the current `json_each` row.
#[must_use]
fn json_each_column(name: &str) -> Expr {
    Expr::Identifier(Ident::new(name))
}

/// Adds `operand` to the columns [`bound_operands`] takes, and answers how it
/// is read from there.
fn bind_operand(operand: Expr, bound: &mut Vec<SelectItem>) -> Expr {
    let column = format!("{OPERAND_COLUMN}_{}", bound.len());
    bound.push(aliased(operand, &column));
    Expr::CompoundIdentifier(vec![Ident::new(OPERANDS_ALIAS), Ident::new(column)])
}

/// The one-row derived table [`OPERANDS_ALIAS`] holding `bound`.
fn bound_operands(bound: Vec<SelectItem>) -> TableFactor {
    derived(
        make_query(None, SetExpr::Select(Box::new(make_simple_select(bound, Vec::new(), None)))),
        OPERANDS_ALIAS,
    )
}

/// The `FROM` of a walk over `array` reading `operands`, and what each operand
/// is read as there.
///
/// A name in an operand written beside `json_each` resolves to its column of
/// that name first, `id`, `key`, `value` and the rest, where PostgreSQL reads
/// the row the operand was written in. An operand naming a column is bound
/// in a one-row derived table ahead of `json_each`, which sees only the
/// enclosing rows, and is read from there.
fn json_each_beside<const N: usize>(
    array: Expr,
    operands: [Expr; N],
) -> (Vec<TableWithJoins>, [Expr; N]) {
    let mut bound = Vec::new();
    let read = operands.map(|operand| {
        if !references_a_column(&operand) {
            return operand;
        }
        bind_operand(operand, &mut bound)
    });
    let mut from = Vec::with_capacity(2);
    if !bound.is_empty() {
        from.extend(from_relation(bound_operands(bound)));
    }
    from.extend(from_relation(json_each_factor(array)));
    (from, read)
}

/// `(SELECT <projection> FROM <from> [WHERE <selection>])`.
#[must_use]
fn scalar_subquery(projection: Expr, from: Vec<TableWithJoins>, selection: Option<Expr>) -> Expr {
    Expr::Subquery(Box::new(single_expr_query(projection, from, selection)))
}

/// `NULL` when either of two arrays is, and otherwise what `compare` answers
/// for them, each array evaluated once.
fn unless_either_is_null(
    left: Expr,
    right: Expr,
    compare: impl FnOnce(Expr, Expr) -> Expr,
) -> Expr {
    let mut bound = Vec::with_capacity(2);
    let left = bind_operand(left, &mut bound);
    let right = bind_operand(right, &mut bound);
    let both_held = and(is_not_null(left.clone()), is_not_null(right.clone()));
    scalar_subquery(
        case_when(both_held, compare(left, right), None),
        from_relation(bound_operands(bound)),
        None,
    )
}

/// `value IN (SELECT value FROM json_each(<array>))`, the inner `value` being
/// the inner walk's and the outer one the enclosing walk's.
fn element_is_in(array: Expr) -> Expr {
    Expr::In {
        expr: Box::new(json_each_column(VALUE_COLUMN)),
        target: InTarget::Subquery(Box::new(single_expr_query(
            json_each_column(VALUE_COLUMN),
            from_relation(json_each_factor(array)),
            None,
        ))),
        negated: false,
        global: false,
    }
}

/// `a && b`, whether some element of `a` is in `b`.
pub(crate) fn array_overlap(left: Expr, right: Expr) -> Expr {
    unless_either_is_null(left, right, |left, right| {
        Expr::Exists {
            subquery: Box::new(single_expr_query(
                integer_literal(1),
                from_relation(json_each_factor(left)),
                Some(element_is_in(right)),
            )),
            negated: false,
        }
    })
}

/// `haystack @> needle`, whether no element of `needle` is missing from
/// `haystack`.
///
/// PostgreSQL finds a `NULL` element in no array, so an element whose search
/// answers `NULL` is missing too.
pub(crate) fn array_containment(haystack: Expr, needle: Expr) -> Expr {
    unless_either_is_null(haystack, needle, |haystack, needle| {
        let missing = Expr::IsNotTrue(Box::new(Expr::Nested(Box::new(element_is_in(haystack)))));
        Expr::Exists {
            subquery: Box::new(single_expr_query(
                integer_literal(1),
                from_relation(json_each_factor(needle)),
                Some(missing),
            )),
            negated: true,
        }
    })
}

/// `subject LIKE ANY (array)`, see [`quantified_answer`].
///
/// `negated` carries `NOT LIKE ANY`, which PostgreSQL reads as "some element
/// does not match", so the negation belongs to each comparison.
pub(crate) fn pattern_matches_any_element(
    subject: Expr,
    array: Expr,
    escape_char: Option<Box<Expr>>,
    negated: bool,
) -> Expr {
    let (from, [subject]) = quantified_elements(array, subject);
    let matches_element = Expr::Like {
        negated,
        any: false,
        kind: LikeKind::Like,
        expr: Box::new(subject),
        pattern: Box::new(json_each_column(VALUE_COLUMN)),
        escape_char,
    };
    quantified_answer(matches_element, from, Quantifier::Any)
}

/// `subject ILIKE ANY (array)`, with each element folded through
/// `fold_function` as the subject was.
pub(crate) fn pattern_matches_any_element_folded(
    subject: Expr,
    array: Expr,
    escape_char: Option<Box<Expr>>,
    negated: bool,
    fold_function: &str,
) -> Expr {
    let (from, [subject]) = quantified_elements(array, subject);
    let element = simple_function_expr(fold_function, vec![json_each_column(VALUE_COLUMN)], None);
    let matches_element = Expr::Like {
        negated,
        any: false,
        kind: LikeKind::Like,
        expr: Box::new(subject),
        pattern: Box::new(element),
        escape_char,
    };
    quantified_answer(matches_element, from, Quantifier::Any)
}

/// `a || b` over arrays, as
/// `(SELECT json_group_array(value ORDER BY side, key) FROM (SELECT 0 AS side,
/// key, value FROM json_each(a) UNION ALL SELECT 1 AS side, key, value FROM
/// json_each(b)))`.
///
/// `side` keeps the halves in order once both `key` sequences restart at zero,
/// and ordering inside the aggregate rather than the subquery is what binds it.
///
/// A NULL operand expands to no rows, which is PostgreSQL's answer as well. Two
/// NULLs give an empty array where PostgreSQL gives NULL, so the caller guards
/// that case.
pub(crate) fn array_concat(left: Expr, right: Expr) -> Expr {
    Expr::Subquery(Box::new(single_expr_query(
        ordered_aggregate_by(
            "json_group_array",
            vec![json_each_column(VALUE_COLUMN)],
            vec![SIDE_COLUMN, KEY_COLUMN],
        ),
        from_relation(array_halves(left, right)),
        None,
    )))
}

/// The elements of both arrays as rows of [`SIDE_COLUMN`], `key` and `value`.
fn array_halves(left: Expr, right: Expr) -> TableFactor {
    let half = |side: i64, array: Expr| {
        Box::new(SetExpr::Select(Box::new(make_simple_select(
            vec![
                aliased(integer_literal(side), SIDE_COLUMN),
                SelectItem::UnnamedExpr(json_each_column(KEY_COLUMN)),
                SelectItem::UnnamedExpr(json_each_column(VALUE_COLUMN)),
            ],
            from_relation(json_each_factor(array)),
            None,
        ))))
    };

    let union = make_query(
        None,
        SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier: SetQuantifier::All,
            left: half(0, left),
            right: half(1, right),
        },
    );

    derived(union, HALVES_ALIAS)
}

/// `(<query>) AS <alias>`.
fn derived(query: Query, alias: &str) -> TableFactor {
    TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias: Some(TableAlias {
            explicit: true,
            name: Ident::new(alias),
            columns: Vec::new(),
            at: None,
        }),
        sample: None,
    }
}

/// Attach `ORDER BY key` to an aggregate call so the rebuilt array preserves
/// element order instead of relying on whatever scan order `json_each` happens
/// to produce.
#[must_use]
fn ordered_aggregate(name: &str, args: Vec<Expr>) -> Expr {
    ordered_aggregate_by(name, args, vec![KEY_COLUMN])
}

/// Attach `ORDER BY <columns>` to an aggregate call.
#[must_use]
fn ordered_aggregate_by(name: &str, args: Vec<Expr>, columns: Vec<&str>) -> Expr {
    let Expr::Function(mut func) = simple_function_expr(name, args, None) else {
        unreachable!("simple_function_expr always builds Expr::Function")
    };
    if let FunctionArguments::List(list) = &mut func.args {
        list.clauses.push(FunctionArgumentClause::OrderBy(
            columns
                .into_iter()
                .map(|column| {
                    OrderByExpr {
                        expr: json_each_column(column),
                        options: OrderByOptions::default(),
                        with_fill: None,
                    }
                })
                .collect(),
        ));
    }
    Expr::Function(func)
}

/// `json_array(<elements>)`, the translation of an `ARRAY[...]` literal.
#[must_use]
pub(crate) fn json_array_call(elements: Vec<Expr>) -> Expr {
    simple_function_expr("json_array", elements, None)
}

/// `json_array_length(<array>)`.
#[must_use]
fn json_array_length_call(array: Expr) -> Expr {
    simple_function_expr("json_array_length", vec![array], None)
}

/// `ARRAY[a, b]::T[]` as `ARRAY[a::T, b::T]`, which is how PostgreSQL applies
/// the cast, or `None` when `expr` is no constructor or `data_type` names no
/// element type.
///
/// PostgreSQL ignores an array type's declared dimensions, so a nested
/// constructor takes the whole array type even where `data_type` declares one
/// dimension.
#[must_use]
pub(crate) fn distribute_array_cast<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    data_type: &DataType,
    schema: &DB,
) -> Option<Expr> {
    let declared = crate::impls::type_kind::written_type(data_type, schema);
    let element_type =
        super::data_type::array_element_type(declared.as_ref(), schema)?.spelled(schema);
    let peeled = unnest(expr);
    let Expr::Array(array) = peeled else { return None };
    let cast = |element: &Expr| {
        let target =
            if matches!(element, Expr::Array(_)) { data_type } else { element_type.as_ref() };
        Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(element.clone()),
            data_type: target.clone(),
            format: None,
        }
    };
    Some(Expr::Array(sqlparser::ast::Array {
        elem: array.elem.iter().map(cast).collect(),
        named: array.named,
    }))
}

/// Translate an `ARRAY[...]` (or bare `[...]`) literal.
pub(crate) fn translate_array_literal<DB: sql_traits::traits::DatabaseLike>(
    elements: &[Expr],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    if !is_json_array_representation(options) {
        return Err(representation_required("An ARRAY[...] literal"));
    }
    let translated = elements
        .iter()
        .map(|e| {
            refuse_blob_element(e, schema, options)?;
            e.translate_with_warnings(schema, options, emit)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(json_array_call(translated))
}

/// Translate a one-based array subscript `arr[index]` into a `json_extract`
/// against the equivalent zero-based JSON path.
///
/// A literal index folds into a constant path. Any other index expression is
/// concatenated into the path at runtime and guarded so a subscript below one
/// yields NULL, as PostgreSQL does, instead of tripping SQLite's malformed JSON
/// path error. The guard reads the index expression a second time, so a
/// volatile index is refused.
pub(crate) fn translate_array_subscript<DB: sql_traits::traits::DatabaseLike>(
    root: Expr,
    index: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    if !is_json_array_representation(options) {
        return Err(representation_required("Array subscripting"));
    }

    if let Some(literal) = integer_literal_value(index) {
        // PostgreSQL reads a subscript below the array's lower bound as a miss.
        if literal < 1 {
            return Ok(Expr::Value(ValueWithSpan::from(Value::Null)));
        }
        return Ok(json_extract_call(root, string_literal(&format!("$[{}]", literal - 1))));
    }

    if !is_replayable(index, options) {
        return Err(reject_duplicated_operand("array subscript", index));
    }
    let translated_index = index.translate_with_warnings(schema, options, emit)?;
    let zero_based = Expr::Nested(Box::new(Expr::BinaryOp {
        left: Box::new(translated_index.clone()),
        op: BinaryOperator::Minus,
        right: Box::new(integer_literal(1)),
    }));
    let path = Expr::BinaryOp {
        left: Box::new(Expr::BinaryOp {
            left: Box::new(string_literal("$[")),
            op: BinaryOperator::StringConcat,
            right: Box::new(zero_based),
        }),
        op: BinaryOperator::StringConcat,
        right: Box::new(string_literal("]")),
    };
    Ok(case_when(
        Expr::BinaryOp {
            left: Box::new(translated_index),
            op: BinaryOperator::GtEq,
            right: Box::new(integer_literal(1)),
        },
        json_extract_call(root, path),
        None,
    ))
}

/// `json_extract(<document>, <path>)`.
#[must_use]
fn json_extract_call(document: Expr, path: Expr) -> Expr {
    simple_function_expr("json_extract", vec![document, path], None)
}

/// A PostgreSQL array function whose body has to be rewritten rather than
/// renamed. `array_agg` and `cardinality` are absent because they map onto
/// `json_group_array` and `json_array_length` by name alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArrayFunction {
    /// `array_length(a, dim)`.
    Length,
    /// `array_lower(a, dim)`.
    Lower,
    /// `array_upper(a, dim)`.
    Upper,
    /// `array_to_string(a, sep)`.
    ToString,
    /// `array_append(a, v)`.
    Append,
    /// `array_position(a, v)`.
    Position,
    /// `array_positions(a, v)`.
    Positions,
    /// `array_remove(a, v)`.
    Remove,
    /// `array_replace(a, from, to)`.
    Replace,
    /// `array_cat(a, b)`: concatenate two arrays.
    Cat,
    /// `array_prepend(v, a)`: prepend a scalar element to an array.
    Prepend,
    /// `json_object(pairs)`, `json_object(keys, values)` and their `jsonb`
    /// twins: an object read from text arrays.
    JsonObject,
}

impl ArrayFunction {
    /// Match a lowercased PostgreSQL function name.
    #[must_use]
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "array_length" => Self::Length,
            "array_lower" => Self::Lower,
            "array_upper" => Self::Upper,
            "array_to_string" => Self::ToString,
            "array_append" => Self::Append,
            "array_position" => Self::Position,
            "array_positions" => Self::Positions,
            "array_remove" => Self::Remove,
            "array_replace" => Self::Replace,
            "array_cat" => Self::Cat,
            "array_prepend" => Self::Prepend,
            "json_object" | "jsonb_object" => Self::JsonObject,
            _ => return None,
        })
    }

    /// The PostgreSQL spelling, for error messages.
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Length => "array_length",
            Self::Lower => "array_lower",
            Self::Upper => "array_upper",
            Self::ToString => "array_to_string",
            Self::Append => "array_append",
            Self::Position => "array_position",
            Self::Positions => "array_positions",
            Self::Remove => "array_remove",
            Self::Replace => "array_replace",
            Self::Cat => "array_cat",
            Self::Prepend => "array_prepend",
            Self::JsonObject => "json_object",
        }
    }
}

/// Translate exactly `N` positional arguments of `kind`.
fn translated_args<const N: usize, DB: sql_traits::traits::DatabaseLike>(
    args: &FunctionArguments,
    kind: ArrayFunction,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<[Expr; N], Error> {
    let translated = extract_exactly(args, N, kind.name())?
        .into_iter()
        .map(|e| e.translate_with_warnings(schema, options, emit))
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(translated.try_into().expect("extract_exactly guarantees the argument count"))
}

/// Translate a call to one of the [`ArrayFunction`] forms.
///
/// The dimension argument of `array_length` / `array_lower` / `array_upper`
/// must be the literal `1`: the JSON representation flattens to a single
/// dimension, so no other dimension has a bound to report.
pub(crate) fn translate_array_function<DB: sql_traits::traits::DatabaseLike>(
    kind: ArrayFunction,
    args: &FunctionArguments,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    if kind == ArrayFunction::JsonObject {
        return translate_json_object(args, schema, options, emit);
    }
    if !is_json_array_representation(options) {
        return Err(representation_required(&format!("{}()", kind.name())));
    }

    if kind == ArrayFunction::Replace {
        let raw = extract_exactly(args, 3, kind.name())?;
        if !is_replayable(raw[0], options) {
            return Err(reject_duplicated_operand(kind.name(), raw[0]));
        }
        refuse_blob_element(raw[2], schema, options)?;
        let [array, from, to] = translated_args(args, kind, schema, options, emit)?;
        return Ok(array_replace(array, from, to));
    }

    // array_cat takes two arrays; array_prepend takes (element, array).
    if kind == ArrayFunction::Cat {
        let raw = extract_exactly(args, 2, kind.name())?;
        if !is_replayable(raw[0], options) {
            return Err(reject_duplicated_operand(kind.name(), raw[0]));
        }
        if !is_replayable(raw[1], options) {
            return Err(reject_duplicated_operand(kind.name(), raw[1]));
        }
        let [a, b] = translated_args(args, kind, schema, options, emit)?;
        return Ok(array_cat_expr(a, b));
    }
    if kind == ArrayFunction::Prepend {
        refuse_blob_element(extract_exactly(args, 2, kind.name())?[0], schema, options)?;
        let [element, array] = translated_args(args, kind, schema, options, emit)?;
        // `json_each(NULL)` yields no rows, so NULL arrays collapse naturally.
        return Ok(array_concat(json_array_call(vec![element]), array));
    }

    let raw = extract_exactly(args, 2, kind.name())?;
    let duplicated = match kind {
        ArrayFunction::ToString | ArrayFunction::Positions | ArrayFunction::Remove => Some(raw[0]),
        ArrayFunction::Append => Some(raw[1]),
        _ => None,
    };
    if let Some(operand) = duplicated
        && !is_replayable(operand, options)
    {
        return Err(reject_duplicated_operand(kind.name(), operand));
    }
    if kind == ArrayFunction::Append {
        refuse_blob_element(raw[1], schema, options)?;
    }
    let [array, second] = translated_args(args, kind, schema, options, emit)?;
    match kind {
        ArrayFunction::Length | ArrayFunction::Lower | ArrayFunction::Upper => {
            if integer_literal_value(&second) != Some(1) {
                return Err(no_json_equivalent(
                    &format!("{}(a, {second})", kind.name()),
                    "A JSON array is one-dimensional, so only dimension 1 has a bound.",
                ));
            }
            Ok(if kind == ArrayFunction::Lower {
                array_lower_bound(array)
            } else {
                array_upper_bound(array)
            })
        }
        ArrayFunction::ToString => Ok(array_to_string(array, second)),
        ArrayFunction::Append => Ok(array_append(array, second)),
        ArrayFunction::Position => Ok(array_position(array, second)),
        ArrayFunction::Positions => Ok(array_positions(array, second)),
        ArrayFunction::Remove => Ok(array_remove(array, second)),
        ArrayFunction::Replace
        | ArrayFunction::Cat
        | ArrayFunction::Prepend
        | ArrayFunction::JsonObject => unreachable!("handled above"),
    }
}

/// `array_length(a, 1)` and `array_upper(a, 1)`: the one-based upper bound,
/// which PostgreSQL reports as NULL for an empty array where
/// `json_array_length` reports zero.
#[must_use]
fn array_upper_bound(array: Expr) -> Expr {
    simple_function_expr("nullif", vec![json_array_length_call(array), integer_literal(0)], None)
}

/// `array_lower(a, 1)`: constant one for a non-empty array, NULL otherwise.
#[must_use]
fn array_lower_bound(array: Expr) -> Expr {
    case_when(
        Expr::BinaryOp {
            left: Box::new(json_array_length_call(array)),
            op: BinaryOperator::Gt,
            right: Box::new(integer_literal(0)),
        },
        integer_literal(1),
        None,
    )
}

/// `array_to_string(a, sep)`:
/// `CASE WHEN a IS NOT NULL THEN coalesce((SELECT group_concat(value, sep ORDER
/// BY key) FROM json_each(a)), '') END`.
///
/// `group_concat` of zero rows is NULL where PostgreSQL answers the empty
/// string, and an array is empty either because it holds nothing or because
/// everything in it is NULL, which both engines skip. `coalesce` alone is not
/// enough: `json_each` over a NULL array yields no rows either, so it would
/// answer the empty string where PostgreSQL answers NULL. Only the array says
/// which of the two happened, so it is read twice, once to ask and once to
/// walk.
#[must_use]
fn array_to_string(array: Expr, separator: Expr) -> Expr {
    let (from, [separator]) = json_each_beside(array.clone(), [separator]);
    let joined = scalar_subquery(
        ordered_aggregate("group_concat", vec![json_each_column(VALUE_COLUMN), separator]),
        from,
        None,
    );
    case_when(
        is_not_null(array),
        simple_function_expr("coalesce", vec![joined, string_literal("")], None),
        None,
    )
}

/// `array_append(a, v)`: `COALESCE(json_insert(a, '$[#]', v), json_array(v))`.
///
/// `json_insert(NULL, '$[#]', v)` returns NULL in SQLite while PostgreSQL
/// returns `{v}`, so the COALESCE provides the single-element array as
/// fallback when the input is NULL.
#[must_use]
fn array_append(array: Expr, value: Expr) -> Expr {
    simple_function_expr(
        "COALESCE",
        vec![
            simple_function_expr(
                "json_insert",
                vec![array, string_literal("$[#]"), value.clone()],
                None,
            ),
            json_array_call(vec![value]),
        ],
        None,
    )
}

/// `array_position(a, v)`:
/// `(SELECT min(key) + 1 FROM json_each(a) WHERE value IS v)`. A miss leaves
/// `min(key)` NULL, which propagates through the addition exactly as
/// PostgreSQL's NULL result.
///
/// The comparison is null safe because PostgreSQL finds a NULL element:
/// `array_position(ARRAY[1,NULL,3], NULL)` is 2, where `value = NULL` matches
/// nothing.
#[must_use]
fn array_position(array: Expr, value: Expr) -> Expr {
    let (from, [value]) = json_each_beside(array, [value]);
    scalar_subquery(
        Expr::BinaryOp {
            left: Box::new(simple_function_expr("min", vec![json_each_column(KEY_COLUMN)], None)),
            op: BinaryOperator::Plus,
            right: Box::new(integer_literal(1)),
        },
        from,
        Some(null_safe_eq(json_each_column(VALUE_COLUMN), value)),
    )
}

/// `array_positions(a, v)`:
/// `CASE WHEN a IS NOT NULL THEN (SELECT json_group_array(key + 1 ORDER BY key)
/// FROM json_each(a) WHERE value IS v) END`.
///
/// Without the guard, `json_each(NULL)` yields no rows and `json_group_array`
/// answers `'[]'` where PostgreSQL answers NULL.
#[must_use]
fn array_positions(array: Expr, value: Expr) -> Expr {
    let (from, [value]) = json_each_beside(array.clone(), [value]);
    let inner = scalar_subquery(
        ordered_aggregate(
            "json_group_array",
            vec![Expr::BinaryOp {
                left: Box::new(json_each_column(KEY_COLUMN)),
                op: BinaryOperator::Plus,
                right: Box::new(integer_literal(1)),
            }],
        ),
        from,
        Some(null_safe_eq(json_each_column(VALUE_COLUMN), value)),
    );
    case_when(is_not_null(array), inner, None)
}

/// `array_remove(a, v)`:
/// `CASE WHEN a IS NOT NULL THEN (SELECT json_group_array(value ORDER BY key)
/// FROM json_each(a) WHERE NOT (value IS v)) END`.
///
/// Without the guard, `json_each(NULL)` yields no rows and `json_group_array`
/// answers `'[]'` where PostgreSQL answers NULL. The null-safe comparison keeps
/// `array_remove(a, NULL)` working.
#[must_use]
fn array_remove(array: Expr, value: Expr) -> Expr {
    let (from, [value]) = json_each_beside(array.clone(), [value]);
    let inner = scalar_subquery(
        ordered_aggregate("json_group_array", vec![json_each_column(VALUE_COLUMN)]),
        from,
        Some(null_safe_neq(json_each_column(VALUE_COLUMN), value)),
    );
    case_when(is_not_null(array), inner, None)
}

/// `array_replace(a, from, to)`:
/// `CASE WHEN a IS NOT NULL THEN (SELECT json_group_array(CASE WHEN value IS
/// from THEN to ELSE value END ORDER BY key) FROM json_each(a)) END`.
///
/// Without the guard, `json_each(NULL)` yields no rows and `json_group_array`
/// answers `'[]'` where PostgreSQL answers NULL.
#[must_use]
fn array_replace(array: Expr, from: Expr, to: Expr) -> Expr {
    let (walk, [from, to]) = json_each_beside(array.clone(), [from, to]);
    let replaced = case_when(
        null_safe_eq(json_each_column(VALUE_COLUMN), from),
        to,
        Some(json_each_column(VALUE_COLUMN)),
    );
    let inner = scalar_subquery(ordered_aggregate("json_group_array", vec![replaced]), walk, None);
    case_when(is_not_null(array), inner, None)
}

/// `array_cat(a, b)`: route through `array_concat` with a both-NULL guard.
///
/// `array_concat(NULL, NULL)` yields `'[]'` where PostgreSQL yields NULL, so
/// both-NULL is caught explicitly. Each operand is read twice (IS NULL check
/// and inside the concat), so volatile operands are refused by the caller.
#[must_use]
fn array_cat_expr(a: Expr, b: Expr) -> Expr {
    let concat = array_concat(a.clone(), b.clone());
    case_when(
        Expr::BinaryOp {
            left: Box::new(is_null(a)),
            op: BinaryOperator::And,
            right: Box::new(is_null(b)),
        },
        Expr::Value(ValueWithSpan::from(Value::Null)),
        Some(concat),
    )
}

/// Translate `json_object` and `jsonb_object`.
///
/// The call with no argument is the empty object on both engines. The
/// `KEY VALUE value` constructor has no array to read.
fn translate_json_object<DB: sql_traits::traits::DatabaseLike>(
    args: &FunctionArguments,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let kind = ArrayFunction::JsonObject;
    if let FunctionArguments::List(list) = args {
        if !list.clauses.is_empty()
            || list.args.iter().any(|argument| !matches!(argument, FunctionArg::Unnamed(_)))
        {
            return Err(Error::forward_refusal(
                "The SQL/JSON constructor json_object(key: value) is not translated. Write \
                 json_build_object(key, value) instead."
                    .to_string(),
            ));
        }
        if list.args.is_empty() {
            return Ok(simple_function_expr(kind.name(), Vec::new(), None));
        }
    }
    let arity = if positional_arity(args) == Some(1) { 1 } else { 2 };
    let arrays = extract_exactly(args, arity, kind.name())?;
    if let Some(literal) = arrays
        .iter()
        .find(|array| matches!(unnest(array), Expr::Value(value) if value.value != Value::Null))
    {
        return Err(no_json_equivalent(
            &format!("json_object over the literal {literal}"),
            "PostgreSQL reads each argument as a text array. Write the array as ARRAY[...], or \
             write json_build_object(key, value) for an object of single values.",
        ));
    }
    if !is_json_array_representation(options) {
        return Err(representation_required(&format!("{}()", kind.name())));
    }
    for array in arrays {
        if !is_replayable(array, options) {
            return Err(reject_duplicated_operand(kind.name(), array));
        }
    }
    let mut bound = Vec::with_capacity(arity);
    let object = if arity == 1 {
        let [pairs] = translated_args(args, kind, schema, options, emit)?;
        object_of_pairs(bind_operand(pairs, &mut bound))
    } else {
        let [keys, values] = translated_args(args, kind, schema, options, emit)?;
        let keys = bind_operand(keys, &mut bound);
        object_of_keys_and_values(keys, bind_operand(values, &mut bound))
    };
    Ok(scalar_subquery(object, from_relation(bound_operands(bound)), None))
}

/// The object of an array alternating keys and values, or of an array of
/// two-element rows.
///
/// `json_tree` lists the elements of both shapes in document order, and the
/// key of each pair sits at an even index of its own array either way.
fn object_of_pairs(pairs: Expr) -> Expr {
    let row_width = simple_function_expr(
        "json_array_length",
        vec![pairs.clone(), string_literal("$[0]")],
        None,
    );
    let malformed_rows = binary(
        holds_an_array_at(&pairs, "$[0][0]"),
        BinaryOperator::Or,
        binary(row_width, BinaryOperator::NotEq, integer_literal(2)),
    );
    let odd = binary(
        binary(json_array_length_call(pairs.clone()), BinaryOperator::Modulo, integer_literal(2)),
        BinaryOperator::Eq,
        integer_literal(1),
    );
    let elements =
        binary(json_each_column(TYPE_COLUMN), BinaryOperator::NotEq, string_literal("array"));
    let at_key = binary(
        binary(json_each_column(KEY_COLUMN), BinaryOperator::Modulo, integer_literal(2)),
        BinaryOperator::Eq,
        integer_literal(0),
    );
    let object = object_of_rows(
        table_function_factor("json_tree", vec![pairs.clone()], None, false),
        Some(elements),
        [KEY_COLUMN, ID_COLUMN],
        &[ID_COLUMN],
        at_key,
    );
    case_when(
        holds_an_array_at(&pairs, "$[0]"),
        case_when(
            malformed_rows,
            super::expr::raised_error(
                sqlstate::pg::ARRAY_SUBSCRIPT_ERROR,
                "array must have two columns",
            ),
            Some(object.clone()),
        ),
        Some(case_when(
            odd,
            super::expr::raised_error(
                sqlstate::pg::ARRAY_SUBSCRIPT_ERROR,
                "array must have even number of elements",
            ),
            Some(case_when(is_not_null(pairs), object, None)),
        )),
    )
}

/// The object pairing two one-dimensional arrays by position.
fn object_of_keys_and_values(keys: Expr, values: Expr) -> Expr {
    let nested = binary(
        holds_an_array_at(&keys, "$[0]"),
        BinaryOperator::Or,
        holds_an_array_at(&values, "$[0]"),
    );
    let mismatched = binary(
        json_array_length_call(keys.clone()),
        BinaryOperator::NotEq,
        json_array_length_call(values.clone()),
    );
    let both_held = and(is_not_null(keys.clone()), is_not_null(values.clone()));
    let object = object_of_rows(
        array_halves(keys, values),
        None,
        [SIDE_COLUMN, KEY_COLUMN],
        &[KEY_COLUMN, SIDE_COLUMN],
        binary(json_each_column(SIDE_COLUMN), BinaryOperator::Eq, integer_literal(0)),
    );
    let refused_or_built = case_when(
        nested,
        super::expr::raised_error(
            sqlstate::pg::ARRAY_SUBSCRIPT_ERROR,
            "wrong number of array subscripts",
        ),
        Some(case_when(
            mismatched,
            super::expr::raised_error(
                sqlstate::pg::ARRAY_SUBSCRIPT_ERROR,
                "mismatched array dimensions",
            ),
            Some(object),
        )),
    );
    case_when(both_held, refused_or_built, None)
}

/// `json_group_object` over `elements`, where the row after a key in `order`
/// holds its value and `at_key` keeps the rows holding a key.
fn object_of_rows(
    elements: TableFactor,
    selection: Option<Expr>,
    carried: [&str; 2],
    order: &[&str],
    at_key: Expr,
) -> Expr {
    let ascending = |column: &&str| {
        OrderByExpr {
            expr: json_each_column(column),
            options: OrderByOptions::default(),
            with_fill: None,
        }
    };
    let next_value = simple_function_expr(
        "lead",
        vec![json_each_column(VALUE_COLUMN)],
        Some(WindowType::WindowSpec(WindowSpec {
            window_name: None,
            partition_by: Vec::new(),
            order_by: order.iter().map(ascending).collect(),
            window_frame: None,
        })),
    );
    let mut projection: Vec<SelectItem> = carried
        .into_iter()
        .chain([VALUE_COLUMN])
        .map(|column| SelectItem::UnnamedExpr(json_each_column(column)))
        .collect();
    projection.push(aliased(next_value, PAIRED_COLUMN));
    let pairs = make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            projection,
            from_relation(elements),
            selection,
        ))),
    );
    let key = case_when(
        is_null(json_each_column(VALUE_COLUMN)),
        super::expr::raised_error(
            sqlstate::pg::NULL_VALUE_NOT_ALLOWED,
            "null value not allowed for object key",
        ),
        Some(json_each_column(VALUE_COLUMN)),
    );
    scalar_subquery(
        ordered_aggregate_by(
            "json_group_object",
            vec![key, json_each_column(PAIRED_COLUMN)],
            vec![order[0]],
        ),
        from_relation(derived(pairs, PAIRS_ALIAS)),
        Some(at_key),
    )
}

/// Whether `document` holds an array at `path`.
fn holds_an_array_at(document: &Expr, path: &str) -> Expr {
    binary(
        simple_function_expr("json_type", vec![document.clone(), string_literal(path)], None),
        BinaryOperator::Eq,
        string_literal("array"),
    )
}

/// `<left> <op> <right>`.
fn binary(left: Expr, op: BinaryOperator, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) }
}

/// Whether a quantified comparison must hold for every element or just one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quantifier {
    /// `ANY` / `SOME`: true when at least one element satisfies the comparison.
    Any,
    /// `ALL`: true when no element fails the comparison.
    All,
}

/// Whether `comparison` holds for any or for every row of `from`, as
/// `1 IN (SELECT <comparison> FROM <from>)` for `ANY` and `0 NOT IN` the same
/// for `ALL`.
///
/// `IN` answers `NULL` when no value matches and one is `NULL`, which is when
/// PostgreSQL answers `NULL` for the quantified comparison.
pub(crate) fn quantified_answer(
    comparison: Expr,
    from: Vec<TableWithJoins>,
    quantifier: Quantifier,
) -> Expr {
    let (sought, negated) = match quantifier {
        Quantifier::Any => (1, false),
        Quantifier::All => (0, true),
    };
    Expr::In {
        expr: Box::new(integer_literal(sought)),
        target: InTarget::Subquery(Box::new(single_expr_query(comparison, from, None))),
        negated,
        global: false,
    }
}

/// The walk of [`json_each_beside`] over the elements `operand` is compared
/// with.
///
/// A `NULL` array is walked as one `NULL` element, since PostgreSQL answers
/// `NULL` for it and `json_each(NULL)` has no row to answer with.
fn quantified_elements(array: Expr, operand: Expr) -> (Vec<TableWithJoins>, [Expr; 1]) {
    let array = simple_function_expr("ifnull", vec![array, string_literal("[null]")], None);
    json_each_beside(array, [operand])
}

/// Translate `left <op> ANY(array)` / `left <op> ALL(array)` where the operand
/// is an array value rather than a literal or a subquery.
///
/// The elements are read by [`quantified_elements`] and their comparisons
/// folded by [`quantified_answer`].
pub(crate) fn translate_quantified_over_array(
    translated_left: &Expr,
    compare_op: &BinaryOperator,
    array: Expr,
    quantifier: Quantifier,
    options: &Pg2SqliteOptions,
) -> Result<Expr, Error> {
    if !is_json_array_representation(options) {
        return Err(representation_required("A quantified comparison over an array value"));
    }

    let (from, [left]) = quantified_elements(array, translated_left.clone());
    let comparison = Expr::BinaryOp {
        left: Box::new(left),
        op: compare_op.clone(),
        right: Box::new(json_each_column(VALUE_COLUMN)),
    };
    Ok(quantified_answer(comparison, from, quantifier))
}

/// PostgreSQL's default output column name for an unaliased `unnest(...)`.
const UNNEST_DEFAULT_COLUMN: &str = "unnest";
/// PostgreSQL's default ordinality column name for `WITH ORDINALITY`.
const ORDINALITY_DEFAULT_COLUMN: &str = "ordinality";

/// Translate `FROM unnest(<array>) [WITH ORDINALITY] [AS alias[(cols)]]` into a
/// derived table over `json_each`, or over the elements a delimited session
/// setting splits into.
///
/// The derived table exists to name the element column. PostgreSQL names it
/// after the alias (or `unnest` when there is none), and SQLite accepts no
/// column list on a table alias, so the rename has to happen in a projection:
/// `unnest(tags) AS t` becomes `(SELECT value AS t FROM json_each(tags)) AS t`,
/// which keeps both `t` and `t.t` resolving as they do in PostgreSQL.
pub(crate) fn translate_unnest_factor<DB: sql_traits::traits::DatabaseLike>(
    array_exprs: &[Expr],
    alias: Option<&TableAlias>,
    with_offset: bool,
    with_ordinality: bool,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableFactor, Error> {
    let table_name = alias.map_or(UNNEST_DEFAULT_COLUMN, |a| a.name.value.as_str());
    let declared: Vec<&str> = alias
        .map(|a| a.columns.iter().map(|c| c.name.value.as_str()).collect())
        .unwrap_or_default();
    let element_name = declared.first().copied().unwrap_or(table_name);
    if let [array_expr] = array_exprs
        && !with_offset
        && !with_ordinality
        && let Some(elements) = super::expr::delimited_setting_rows(
            array_expr,
            Ident::new(element_name),
            schema,
            options,
        )?
    {
        return Ok(derived_relation(elements, table_name));
    }
    if !is_json_array_representation(options) {
        return Err(representation_required("UNNEST in a FROM clause"));
    }
    let [array_expr] = array_exprs else {
        return Err(no_json_equivalent(
            "UNNEST over several arrays",
            "Each array needs its own json_each() relation; join them on their key columns \
             instead.",
        ));
    };
    if with_offset {
        return Err(no_json_equivalent(
            "UNNEST ... WITH OFFSET",
            "WITH OFFSET is BigQuery syntax; use PostgreSQL's WITH ORDINALITY, which maps onto \
             json_each's key column.",
        ));
    }
    // PostgreSQL treats `FROM t, unnest(t.col)` as an implicit LATERAL. SQLite
    // has no LATERAL, and the derived table that supplies the output column
    // name cannot see a sibling FROM item, so the correlated form has no
    // translation that both runs and keeps the PostgreSQL column name.
    if references_a_column(array_expr) {
        return Err(implicit_lateral_refusal(
            "UNNEST over a column reference",
            "the element column cannot keep its PostgreSQL name",
        ));
    }

    let mut projection = vec![aliased(json_each_column(VALUE_COLUMN), element_name)];
    if with_ordinality {
        let ordinal_name = declared.get(1).copied().unwrap_or(ORDINALITY_DEFAULT_COLUMN);
        projection.push(aliased(
            Expr::BinaryOp {
                left: Box::new(json_each_column(KEY_COLUMN)),
                op: BinaryOperator::Plus,
                right: Box::new(integer_literal(1)),
            },
            ordinal_name,
        ));
    }

    let translated_array = array_expr.translate_with_warnings(schema, options, emit)?;
    Ok(derived_relation(
        make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                projection,
                from_relation(json_each_factor(translated_array)),
                None,
            ))),
        ),
        table_name,
    ))
}

/// `(<subquery>) AS <name>`.
fn derived_relation(subquery: Query, name: &str) -> TableFactor {
    TableFactor::Derived {
        lateral: false,
        subquery: Box::new(subquery),
        alias: Some(TableAlias {
            explicit: true,
            name: Ident::new(name),
            columns: Vec::new(),
            at: None,
        }),
        sample: None,
    }
}

/// Which columns a set-returning JSON function exposes.
///
/// Stated here rather than derived from the name, so the table below is the
/// only place that decides a shape. An earlier version carried a boolean and
/// then dispatched `object_keys` on a name suffix, which shadowed the boolean
/// and made the table lie about that row.
#[derive(Clone, Copy)]
enum JsonSetShape {
    /// One column, the element value. `json_array_elements` and its twins.
    Value,
    /// Two columns, the pair. `json_each` and its twins.
    KeyValue,
    /// One column, the key. `json_object_keys` and its twin.
    Key,
}

/// PostgreSQL's set-returning JSON functions, as (name, shape, requote).
///
/// Every one is a projection over SQLite's `json_each`. `requote` distinguishes
/// the variants returning `json` from the `_text` ones, and it is the half a
/// single shared projection gets wrong: measured over `'["a",1]'`, PostgreSQL's
/// `json_array_elements` answers `"a"` and `1` while
/// `json_array_elements_text` answers `a` and `1`, and SQLite's `value` column
/// is the unquoted form. `json_quote` supplies the quoted one and is a no-op on
/// an object or array element, because `json_each` carries the JSON subtype, so
/// `'[{"a":1}]'` answers `{"a":1}` in both rather than a doubly quoted string.
/// It is irrelevant to [`JsonSetShape::Key`], which projects no value.
const JSON_SET_RETURNING: &[(&str, JsonSetShape, bool)] = &[
    ("json_array_elements", JsonSetShape::Value, true),
    ("jsonb_array_elements", JsonSetShape::Value, true),
    ("json_array_elements_text", JsonSetShape::Value, false),
    ("jsonb_array_elements_text", JsonSetShape::Value, false),
    ("json_each", JsonSetShape::KeyValue, true),
    ("jsonb_each", JsonSetShape::KeyValue, true),
    ("json_each_text", JsonSetShape::KeyValue, false),
    ("jsonb_each_text", JsonSetShape::KeyValue, false),
    ("json_object_keys", JsonSetShape::Key, false),
    ("jsonb_object_keys", JsonSetShape::Key, false),
];

/// The order a `jsonb_` function answers its rows in.
///
/// `jsonb` stores an object's keys sorted by length and then bytewise, so
/// `{"ab":1,"z":2,"m":3,"aaa":4}` answers `m, z, ab, aaa`, measured on
/// PostgreSQL 17.3. The `json_` spellings keep the document's own order,
/// which is what `json_each` already gives, so only the binary spellings are
/// sorted. Length is taken over a blob because SQLite's `length` counts
/// characters for text while the server compares bytes, and the keys
/// themselves compare under SQLite's BINARY collation, which is the bytewise
/// order `jsonb` uses.
fn canonical_key_order() -> sqlparser::ast::OrderBy {
    let by_byte_length = sqlparser::ast::OrderByExpr {
        expr: simple_function_expr(
            "length",
            vec![Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(json_each_column(KEY_COLUMN)),
                data_type: DataType::Blob(None),
                format: None,
            }],
            None,
        ),
        options: sqlparser::ast::OrderByOptions { sort: None, nulls_first: None },
        with_fill: None,
    };
    let by_bytes = sqlparser::ast::OrderByExpr {
        expr: json_each_column(KEY_COLUMN),
        options: sqlparser::ast::OrderByOptions { sort: None, nulls_first: None },
        with_fill: None,
    };
    sqlparser::ast::OrderBy {
        kind: sqlparser::ast::OrderByKind::Expressions(vec![by_byte_length, by_bytes]),
        interpolate: None,
        siblings: false,
    }
}

/// True when `lowered` names a PostgreSQL set-returning JSON function.
///
/// The scalar function path refuses these names with FROM advice, because a
/// SELECT list cannot hold a set and SQLite provides `json_each` only as a
/// table. Keeping the predicate beside the mapping table means a name added
/// there is refused in scalar position on the same edit.
pub(crate) fn is_json_set_returning(lowered: &str) -> bool {
    json_set_shape(lowered).is_some()
}

/// The shape and requote of the set-returning JSON function `name`, read
/// without regard to ASCII case, or `None` when it is not one.
fn json_set_shape(name: &str) -> Option<(JsonSetShape, bool)> {
    JSON_SET_RETURNING
        .iter()
        .find(|(candidate, _, _)| candidate.eq_ignore_ascii_case(name))
        .map(|&(_, shape, requote)| (shape, requote))
}

/// The names of a set-returning JSON function's columns, the second only for
/// the two-column shape.
///
/// PostgreSQL names a column after what the function declares. The `value`
/// functions declare `OUT value` and `json_each` declares `key` and `value`, so
/// an alias leaves those names alone. The keys functions declare no output
/// name, and PostgreSQL then names the column after the relation, the alias
/// when there is one, measured on 18.6. A column list renames every column.
fn column_names<'n>(
    shape: JsonSetShape,
    relation: &'n str,
    declared: &[&'n str],
) -> (&'n str, Option<&'n str>) {
    let named = |index: usize, default: &'n str| declared.get(index).copied().unwrap_or(default);
    match shape {
        JsonSetShape::Value => (named(0, VALUE_COLUMN), None),
        JsonSetShape::Key => (named(0, relation), None),
        JsonSetShape::KeyValue => (named(0, KEY_COLUMN), Some(named(1, VALUE_COLUMN))),
    }
}

/// What a bare reference to the relation of a set-returning JSON function
/// reads.
///
/// PostgreSQL resolves a name that no column in scope answers as the whole row
/// of the relation it names. The row of a one-column function is that column's
/// value, so `SELECT e FROM jsonb_array_elements_text(x) AS e` reads the
/// element. The row of `json_each` is a record, `(a,1)`, which SQLite has no
/// value for.
pub(crate) struct WholeRow<'w> {
    relation: &'w Ident,
    function: &'w ObjectName,
    columns: (&'w str, Option<&'w str>),
}

impl<'w> WholeRow<'w> {
    /// The whole rows the set-returning JSON functions in `from` expose.
    pub(crate) fn of_relations(from: &'w [TableWithJoins]) -> Vec<Self> {
        let mut rows = Vec::new();
        for entry in from {
            Self::collect(entry, &mut rows);
        }
        rows
    }

    #[cfg_attr(feature = "std", recursive::recursive)]
    fn collect(entry: &'w TableWithJoins, rows: &mut Vec<Self>) {
        let factors =
            core::iter::once(&entry.relation).chain(entry.joins.iter().map(|join| &join.relation));
        for factor in factors {
            match factor {
                TableFactor::NestedJoin { table_with_joins, .. } => {
                    Self::collect(table_with_joins, rows);
                }
                TableFactor::Function { name, alias, .. }
                | TableFactor::Table { name, alias, args: Some(_), .. } => {
                    let Some(function_name) = crate::impls::object_name::last_ident(name) else {
                        continue;
                    };
                    let Some((shape, _)) = json_set_shape(&function_name.value) else { continue };
                    let relation = alias.as_ref().map_or(function_name, |alias| &alias.name);
                    let declared: Vec<&str> = alias
                        .iter()
                        .flat_map(|alias| &alias.columns)
                        .map(|column| column.name.value.as_str())
                        .collect();
                    let columns = column_names(shape, &relation.value, &declared);
                    rows.push(Self { relation, function: name, columns });
                }
                _ => {}
            }
        }
    }

    /// Whether the bare name `name` names this relation, under PostgreSQL's
    /// folding of an unquoted identifier.
    pub(crate) fn is_named(&self, name: &Ident) -> bool {
        sql_traits::structs::IdentifierCase::AsWritten.identifiers_match(
            &self.relation.value,
            self.relation.quote_style.is_some(),
            &name.value,
            name.quote_style.is_some(),
        )
    }

    /// The qualified column a one-column row reads, `None` for a record.
    ///
    /// The relation is spelled unquoted, as the derived table that replaces
    /// the function is aliased.
    pub(crate) fn column_reference(&self) -> Option<Expr> {
        let (column, None) = self.columns else { return None };
        Some(Expr::CompoundIdentifier(vec![
            Ident::new(self.relation.value.as_str()),
            Ident::new(column),
        ]))
    }

    /// The column the row reads, or the refusal of a record.
    ///
    /// # Errors
    ///
    /// Refuses the row of a two-column function, naming the relation and the
    /// columns to read instead.
    pub(crate) fn read(&self) -> Result<Expr, Error> {
        self.column_reference().ok_or_else(|| {
            let (key, value) = (self.columns.0, self.columns.1.unwrap_or_default());
            let relation = self.relation;
            Error::forward_refusal(format!(
                "`{relation}` reads the whole row of {function}(), a record of two columns, and \
                 SQLite has no record value. Read `{relation}.{key}` and `{relation}.{value}` \
                 instead.",
                function = self.function,
            ))
        })
    }
}

/// Translate `FROM <set returning function>(<json>)` into a derived table over
/// `json_each`, `FROM jsonb_to_recordset(<setting>)` into the rows the
/// setting holds, `FROM <helper>(...)` into the set the helper returns, or
/// refuse the function.
///
/// SQLite has no table-valued form for any of these, so the alternative to a
/// projection is emitting the call verbatim, which produces `no such table`
/// when the script is applied. A name that is neither mapped here, nor a
/// function the schema declares, nor declared through
/// [`Pg2SqliteOptions::with_user_defined_functions`] is refused, naming the
/// function, which is the same policy scalar functions follow.
///
/// The projection is what supplies PostgreSQL's column names.
/// `json_object_keys` exposes one column, the others one or two, and SQLite's
/// `json_each` exposes eight, so passing even `json_each` through would
/// silently widen the row.
pub(crate) fn translate_set_returning_factor<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    args: &[FunctionArg],
    alias: Option<&TableAlias>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<TableFactor, Error> {
    let lowered = crate::impls::object_name::last_ident(name)
        .map(|ident| ident.value.to_ascii_lowercase())
        .unwrap_or_default();

    if lowered == "jsonb_to_recordset"
        && let Some(rows) =
            crate::impls::session_variable::json_rows_relation(args, alias, schema, options)?
    {
        let name = alias.map_or(lowered.as_str(), |alias| alias.name.value.as_str());
        return Ok(derived_relation(rows, name));
    }
    let Some((shape, requote)) = json_set_shape(&lowered) else {
        let call = crate::impls::function_helpers::relation_function(name, args);
        if super::sql_helper::calls_destination(&call, schema, options) {
            return Ok(TableFactor::Function {
                lateral: false,
                name: crate::impls::object_name::sqlite_unqualified_object_name(name),
                args: args.to_vec(),
                with_ordinality: false,
                alias: alias.cloned(),
            });
        }
        if let Some(rows) = helper_rows(name, args, alias, schema, options, emit)? {
            return Ok(rows);
        }
        return Err(Error::forward_refusal(format!(
            "{name}() is used where a table goes, and SQLite has no table-valued function of that \
             name, so emitting it would produce `no such table: {lowered}` when the script runs. \
             SQLite provides only json_each and json_tree. If the destination registers this one, \
             declare it with with_user_defined_functions([\"{lowered}\"])."
        )));
    };

    let arguments = function_argument_exprs_of(args);
    let [document] = arguments.as_slice() else {
        return Err(no_json_equivalent(
            &format!("{name}() with {} arguments", arguments.len()),
            "Every mapped form takes exactly one JSON document, so this call is not the \
             PostgreSQL function it names.",
        ));
    };

    // PostgreSQL reads a column argument as an implicit LATERAL, and the
    // derived table that names the output columns cannot see a sibling FROM
    // item. Verified on SQLite: the correlated form runs as a bare
    // passthrough and answers `no such column` inside a derived table.
    if references_a_column(document) {
        return Err(implicit_lateral_refusal(
            &format!("{name}() over a column reference"),
            "the output columns cannot keep their PostgreSQL names",
        ));
    }

    let table_name = alias.map_or(lowered.as_str(), |a| a.name.value.as_str());
    let declared: Vec<&str> = alias
        .map(|a| a.columns.iter().map(|c| c.name.value.as_str()).collect())
        .unwrap_or_default();

    let text_column = |name| {
        Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(json_each_column(name)),
            data_type: DataType::Text,
            format: None,
        }
    };
    let value_column = || {
        if requote {
            simple_function_expr("json_quote", vec![json_each_column(VALUE_COLUMN)], None)
        } else {
            text_column(VALUE_COLUMN)
        }
    };

    let (first, second) = column_names(shape, table_name, &declared);
    let first_column = match shape {
        JsonSetShape::Value => value_column(),
        JsonSetShape::Key | JsonSetShape::KeyValue => text_column(KEY_COLUMN),
    };
    let mut projection = Vec::with_capacity(2);
    projection.push(aliased(first_column, first));
    if let Some(second) = second {
        projection.push(aliased(value_column(), second));
    }

    let translated_document = expanded_document(name, shape, document, schema, options, emit)?;
    let mut subquery = make_query(
        None,
        SetExpr::Select(Box::new(make_simple_select(
            projection,
            from_relation(json_each_factor(translated_document)),
            None,
        ))),
    );
    if lowered.starts_with("jsonb_") && !matches!(shape, JsonSetShape::Value) {
        subquery.order_by = Some(canonical_key_order());
    }
    Ok(derived_relation(subquery, table_name))
}

/// The document a set-returning JSON function expands, translated.
///
/// A set a session setting holds expands from its paired call, since read as
/// one value it is refused.
fn expanded_document<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    shape: JsonSetShape,
    document: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Expr, Error> {
    let Some(set) = crate::impls::session_variable::json_set(document, schema, options)? else {
        return document.translate_with_warnings(schema, options, emit);
    };
    if !matches!(shape, JsonSetShape::Value) {
        return Err(Error::forward_refusal(format!(
            "{name}() reads {}, which the deployment declares as a set, and a set is expanded \
             only into its elements, with jsonb_array_elements_text.",
            set.pattern
        )));
    }
    Ok(set.array)
}

/// The expressions of a `FROM` function's argument list.
fn function_argument_exprs_of(args: &[FunctionArg]) -> Vec<Expr> {
    args.iter()
        .filter_map(|arg| {
            match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
                | FunctionArg::Named { arg: FunctionArgExpr::Expr(expr), .. } => Some(expr.clone()),
                _ => None,
            }
        })
        .collect()
}

/// `<expr> AS <name>` as a projection item.
#[must_use]
fn aliased(expr: Expr, name: &str) -> SelectItem {
    SelectItem::ExprWithAlias { expr, alias: Ident::new(name) }
}

/// True when `expr` names a column anywhere inside it.
///
/// Walks every nested expression, including function arguments and subquery
/// bodies, so a correlated `unnest` operand cannot slip through as a
/// non-correlated one.
#[must_use]
pub(super) fn references_a_column(expr: &Expr) -> bool {
    walk_expressions(expr, |inner| {
        if matches!(inner, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}
