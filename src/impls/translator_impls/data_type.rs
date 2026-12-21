//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `DataType` type.

use sql_traits::{
    traits::{CharacterLengthUnit, DataTypeLike as _},
    utils::canonical_data_type,
};
use sqlparser::{
    ast::{BinaryOperator, DataType, Expr, Ident, Value, ValueWithSpan},
    tokenizer::Span,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{function_helpers::simple_function_expr, type_kind::TypeKind},
    traits::UuidRepresentation,
};

/// The largest precision a scaled integer can hold.
///
/// The biggest minor-unit value for `NUMERIC(p,s)` is `10^p - 1`, and i64 stops
/// at 9223372036854775807, so 18 digits fit and 19 do not. `NUMERIC(18,2)`
/// still reaches about 10^16, well past any money.
pub(crate) const MAX_NUMERIC_PRECISION: u64 = 18;

/// [`MAX_NUMERIC_PRECISION`] as an exponent, for the one conversion that needs
/// a fallback the debug assertion above it rules out.
pub(crate) const MAX_NUMERIC_PRECISION_EXPONENT: u32 = 18;

/// The declared length of a character type, or `None` when it carries none.
///
/// `VARCHAR(MAX)` is T-SQL and bounds nothing. A length in octets is refused:
/// SQLite's `length()` counts characters, so it would enforce the wrong thing,
/// and PostgreSQL answers `syntax error at or near "OCTETS"` anyway.
pub(crate) fn character_length<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Result<Option<u64>, crate::errors::Error> {
    let (TypeKind::Char { length, unit } | TypeKind::VarChar { length, unit }) =
        TypeKind::of(data_type, schema)
    else {
        return Ok(None);
    };
    if unit.is_some_and(|unit| unit != CharacterLengthUnit::Characters) {
        return Err(crate::errors::Error::forward_refusal(format!(
            "{} declares its length in OCTETS, and SQLite's length() counts characters, \
             so the bound would measure the wrong thing. Declare the length in characters.",
            data_type.spelled(schema)
        )));
    }
    Ok(crate::impls::character::declared_length(data_type, schema).or(length))
}

/// `length(<col>) <= n`, the bound PostgreSQL enforces on a declared character
/// length, refusing a longer value rather than truncating it.
#[must_use]
pub(crate) fn character_length_bound_expr(column_name: &Ident, length: u64) -> Expr {
    Expr::BinaryOp {
        left: Box::new(simple_function_expr(
            "length",
            vec![Expr::Identifier(column_name.clone())],
            None,
        )),
        op: BinaryOperator::LtEq,
        right: Box::new(Expr::Value(ValueWithSpan {
            value: Value::Number(length.to_string(), false),
            span: Span::empty(),
        })),
    }
}

/// The precision and scale of `data_type` as a scaled integer, or `None` for
/// a type that is no `numeric`.
///
/// Every site that treats a type as a scaled integer reads it through this.
///
/// # Errors
///
/// Refuses as [`numeric_precision_and_scale`] does.
pub(crate) fn scaled_numeric<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Option<Result<(u64, u32), crate::errors::Error>> {
    let TypeKind::Numeric { precision, scale } = TypeKind::of(data_type, schema) else {
        return None;
    };
    Some(numeric_precision_and_scale(precision, scale))
}

/// The precision and scale of a `numeric` declaring `precision` and `scale`,
/// refusing the two shapes that cannot be a scaled integer.
///
/// Bare `NUMERIC` has arbitrary unconstrained scale, so there is no `10^s` to
/// scale by, and picking one would corrupt data. `NUMERIC(p)` is scale 0 in
/// PostgreSQL, which is already a plain integer.
pub(crate) fn numeric_precision_and_scale(
    precision: Option<u64>,
    scale: Option<i64>,
) -> Result<(u64, u32), crate::errors::Error> {
    let Some(precision) = precision else {
        return Err(crate::errors::Error::forward_refusal(
            "NUMERIC and DECIMAL without a precision and scale have no SQLite form: the column is \
             emitted as an INTEGER holding minor units, which needs a fixed scale to multiply by. \
             Declare one, as NUMERIC(10,2)."
                .to_string(),
        ));
    };
    let scale = scale.unwrap_or_default();
    let Ok(scale) = u32::try_from(scale) else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "NUMERIC({precision},{scale}) has a negative scale, which cannot be a count of minor \
             units."
        )));
    };

    if precision > MAX_NUMERIC_PRECISION {
        return Err(crate::errors::Error::forward_refusal(format!(
            "NUMERIC({precision},{scale}) needs {precision} digits, and a SQLite INTEGER holds \
             at most {MAX_NUMERIC_PRECISION}. The column would silently become a float, which is \
             what the scaled integer exists to avoid. Reduce the precision, or store the value \
             as TEXT and compare it in the application."
        )));
    }
    if u64::from(scale) > precision {
        return Err(crate::errors::Error::forward_refusal(format!(
            "NUMERIC({precision},{scale}) has a scale larger than its precision."
        )));
    }
    Ok((precision, scale))
}

/// `<col> BETWEEN -(10^p - 1) AND (10^p - 1)`, with the bound expanded to a
/// literal so SQLite has no arithmetic to do per row.
///
/// `precision` has already passed [`numeric_precision_and_scale`], so it is at
/// most [`MAX_NUMERIC_PRECISION`] and the exponent conversion cannot lose
/// anything.
#[must_use]
pub(crate) fn numeric_precision_bound_expr(column_name: &Ident, precision: u64) -> Expr {
    debug_assert!(
        precision <= MAX_NUMERIC_PRECISION,
        "the bound is only meaningful for a precision a scaled integer can hold"
    );
    let exponent = u32::try_from(precision).unwrap_or(MAX_NUMERIC_PRECISION_EXPONENT);
    let magnitude = 10_i128.pow(exponent) - 1;
    let literal = |value: i128| {
        Expr::Value(ValueWithSpan {
            value: Value::Number(value.to_string(), false),
            span: Span::empty(),
        })
    };
    Expr::Between {
        expr: Box::new(Expr::Identifier(column_name.clone())),
        negated: false,
        low: Box::new(literal(-magnitude)),
        high: Box::new(literal(magnitude)),
    }
}

/// The declared bit count and whether it is exact (`BIT(n)`) or a maximum
/// (`BIT VARYING(n)`), or `None` when the type is not a bit type.
pub(crate) fn bit_length<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Option<(bool, Option<u64>)> {
    match TypeKind::of(data_type, schema) {
        TypeKind::Bit { length } => Some((true, length)),
        TypeKind::VarBit { length } => Some((false, length)),
        _ => None,
    }
}

/// `length(<col>) = n`, the exact-width bound `BIT(n)` enforces.
#[must_use]
pub(crate) fn bit_exact_length_check_expr(column_name: &Ident, n: u64) -> Expr {
    bit_length_check(column_name, n, BinaryOperator::Eq)
}

/// `length(<col>) <= n`, the maximum-width bound `BIT VARYING(n)` enforces.
#[must_use]
pub(crate) fn bit_max_length_check_expr(column_name: &Ident, n: u64) -> Expr {
    bit_length_check(column_name, n, BinaryOperator::LtEq)
}

/// `<col> NOT GLOB '*[^01]*'`, which holds for a string of binary digits and
/// for the empty string.
///
/// A bit column is stored as its digit text, and only the length was checked,
/// so the replica held values PostgreSQL refuses with `"2" is not a valid
/// binary digit`. `GLOB` carries the character class SQLite's `LIKE` does not
/// have.
#[must_use]
pub(crate) fn bit_binary_digits_check_expr(column_name: &Ident) -> Expr {
    Expr::UnaryOp {
        op: sqlparser::ast::UnaryOperator::Not,
        expr: Box::new(Expr::Nested(Box::new(Expr::BinaryOp {
            left: Box::new(Expr::Identifier(column_name.clone())),
            op: BinaryOperator::Glob,
            right: Box::new(Expr::Value(ValueWithSpan {
                value: Value::SingleQuotedString("*[^01]*".to_string()),
                span: Span::empty(),
            })),
        }))),
    }
}

fn bit_length_check(column_name: &Ident, n: u64, op: BinaryOperator) -> Expr {
    use crate::impls::function_helpers::simple_function_expr;
    Expr::BinaryOp {
        left: Box::new(simple_function_expr(
            "length",
            vec![Expr::Identifier(column_name.clone())],
            None,
        )),
        op,
        right: Box::new(Expr::Value(ValueWithSpan {
            value: Value::Number(n.to_string(), false),
            span: Span::empty(),
        })),
    }
}

/// `<col> BETWEEN -32768 AND 32767`, the range `smallint` enforces.
#[must_use]
pub(crate) fn small_int_range_bound_expr(column_name: &Ident) -> Expr {
    integer_range_between(column_name, -32_768, 32_767)
}

/// `<col> BETWEEN -2147483648 AND 2147483647`, the range `integer` / `int4`
/// enforces.
#[must_use]
pub(crate) fn regular_int_range_bound_expr(column_name: &Ident) -> Expr {
    integer_range_between(column_name, -2_147_483_648, 2_147_483_647)
}

fn integer_range_between(column_name: &Ident, low: i64, high: i64) -> Expr {
    let literal = |v: i64| {
        Expr::Value(ValueWithSpan {
            value: Value::Number(v.to_string(), false),
            span: Span::empty(),
        })
    };
    Expr::Between {
        expr: Box::new(Expr::Identifier(column_name.clone())),
        negated: false,
        low: Box::new(literal(low)),
        high: Box::new(literal(high)),
    }
}

impl crate::traits::translator::TranslatorWithContext for DataType {
    type SQLiteEntry = DataType;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        _emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        refuse_declaration_postgresql_refuses(self, schema)?;
        translate_data_type(
            crate::impls::type_kind::written_type(self, schema).as_ref(),
            schema,
            options,
        )
    }
}

/// Refuses a built-in type whose modifiers PostgreSQL refuses, such as
/// `NUMERIC(1001)` or `VARCHAR(0)`, which names no type at all.
///
/// # Errors
///
/// Refuses such a declaration with the type as written.
fn refuse_declaration_postgresql_refuses<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DataType,
    schema: &DB,
) -> Result<(), crate::errors::Error> {
    if sqlparser_expr_eval::builtin_type(data_type).is_some() {
        return Ok(());
    }
    match data_type {
        DataType::Interval { .. } => {
            crate::impls::interval::interval_data_type_typmod(data_type, schema).map(drop)
        }
        DataType::Numeric(_)
        | DataType::Decimal(_)
        | DataType::Dec(_)
        | DataType::Varchar(_)
        | DataType::CharacterVarying(_)
        | DataType::CharVarying(_)
        | DataType::Char(_)
        | DataType::Character(_)
        | DataType::Bit(_)
        | DataType::BitVarying(_)
        | DataType::VarBit(_)
        | DataType::Time(..)
        | DataType::Timestamp(..) => {
            Err(crate::errors::Error::forward_refusal(format!(
                "PostgreSQL has no type {data_type}. PostgreSQL refuses this declaration, so \
                 the translation does too."
            )))
        }
        _ => Ok(()),
    }
}

pub(crate) fn translate_data_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<DataType, crate::errors::Error> {
    match TypeKind::of(data_type, schema) {
        TypeKind::Integer(_)
        | TypeKind::ForeignInteger
        | TypeKind::Serial(_)
        | TypeKind::Boolean => Ok(DataType::Integer(None)),
        TypeKind::Float(_) => Ok(DataType::Real),
        TypeKind::Bytea | TypeKind::ForeignBinary => Ok(DataType::Blob(None)),
        // An INTEGER of minor units is the one SQLite form keeping decimal
        // arithmetic exact (D1).
        TypeKind::Numeric { precision, scale } => {
            numeric_precision_and_scale(precision, scale)?;
            Ok(DataType::Integer(None))
        }
        // The declared length becomes a column CHECK in `column.rs`.
        TypeKind::Char { .. } | TypeKind::VarChar { .. } => {
            character_length(data_type, schema)?;
            Ok(DataType::Text)
        }
        TypeKind::Text
        | TypeKind::ForeignText
        | TypeKind::Json
        | TypeKind::Jsonb
        | TypeKind::Enum
        | TypeKind::TsVector
        | TypeKind::TsQuery
        | TypeKind::Date
        | TypeKind::Datetime
        | TypeKind::Time { .. }
        | TypeKind::Timestamp { .. }
        | TypeKind::Interval
        | TypeKind::Bit { .. }
        | TypeKind::VarBit { .. } => Ok(DataType::Text),
        TypeKind::Array(inner) => {
            // Array elements carry no scale, so a scaled element would
            // differ from its scalar twin.
            if let Some(inner) = inner
                && let Some(Ok((_, scale))) = scaled_numeric(inner, schema)
                && scale > 0
            {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "NUMERIC(p,{scale})[] cannot be translated: the scalar column stores \
                         minor units (D1) but array elements have no scale context. Store values \
                         as scaled integers in a separate table."
                )));
            }
            if !super::array::is_json_array_representation(options) {
                return Err(super::array::representation_required(&format!(
                    "The array type {}",
                    canonical_data_type(data_type.spelled(schema).as_ref())
                )));
            }
            if let Some(inner) = inner
                && super::array::stored_as_blob(inner, schema, options)
            {
                return Err(super::array::blob_element_refusal(inner, schema));
            }
            Ok(DataType::Text)
        }
        TypeKind::Uuid => {
            match options.get_uuid_representation() {
                Some(UuidRepresentation::Blob) => Ok(DataType::Blob(None)),
                Some(UuidRepresentation::Text) => Ok(DataType::Text),
                None => {
                    Err(crate::errors::Error::forward_refusal(
                        "UUID translation requires specifying a representation (TEXT or BLOB)"
                            .to_string(),
                    ))
                }
            }
        }
        TypeKind::Vector(_) => {
            super::vector::stored_vector(data_type, schema)?;
            Ok(DataType::Blob(None))
        }
        TypeKind::Named(name) => translate_named_type(&name),
    }
}

/// The element type an array type declares, through nested arrays, or `None`
/// for a bare `ARRAY` and for every type that is not an array.
pub(crate) fn array_element_type<'t, DB: sql_traits::traits::DatabaseLike>(
    data_type: &'t DB::DataType,
    schema: &'t DB,
) -> Option<&'t DB::DataType> {
    let TypeKind::Array(element) = TypeKind::of(data_type, schema) else { return None };
    element
}

/// True for the character types, the ones a `text` value is assigned to.
pub(crate) fn is_string_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> bool {
    matches!(
        TypeKind::of(data_type, schema),
        TypeKind::Text | TypeKind::VarChar { .. } | TypeKind::Char { .. } | TypeKind::ForeignText
    )
}

/// True when `data_type` is one of PostgreSQL's serial pseudo-types, each
/// shorthand for `integer NOT NULL DEFAULT nextval('...')`.
pub(crate) fn is_serial_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> bool {
    matches!(TypeKind::of(data_type, schema), TypeKind::Serial(_))
}

/// True when a value of a type outside PostgreSQL's built-in set is stored as
/// a BLOB.
pub(crate) fn translates_to_blob<DB: sql_traits::traits::DatabaseLike>(
    kind: &TypeKind<'_, DB>,
) -> bool {
    match kind {
        TypeKind::Vector(vector) => super::vector::UnstoredVector::of(vector.kind()).is_none(),
        TypeKind::Named(name) => matches!(translate_named_type(name), Ok(DataType::Blob(_))),
        _ => false,
    }
}

/// The unqualified name of the type `name` declares, without its modifiers.
pub(crate) fn bare_type_name(name: &str) -> &str {
    let name = name.split_once('(').map_or(name, |(bare, _)| bare.trim_end());
    name.rsplit('.').next().unwrap_or(name)
}

/// Maps the extension and other types no [`TypeKind`] variant classifies.
fn translate_named_type(name: &str) -> Result<DataType, crate::errors::Error> {
    const POSTGRES_BUILTINS: &[&str] = &[
        "money",
        "oid",
        "xid",
        "cid",
        "tid",
        "inet",
        "cidr",
        "macaddr",
        "macaddr8",
        "xml",
        "citext",
        "hstore",
        "int4range",
        "int8range",
        "numrange",
        "tsrange",
        "tstzrange",
        "daterange",
        "int4multirange",
        "int8multirange",
        "nummultirange",
        "tsmultirange",
        "tstzmultirange",
        "datemultirange",
        "txid_snapshot",
        "pg_lsn",
        "aclitem",
        "ltree",
        "lquery",
        "ltxtquery",
        "point",
        "line",
        "lseg",
        "box",
        "path",
        "polygon",
        "circle",
        "regclass",
        "name",
    ];
    let name = name.split_once('(').map_or(name, |(bare, _)| bare.trim_end());
    let type_name = bare_type_name(name);
    let named = |candidates: &[&str]| {
        candidates.iter().any(|candidate| type_name.eq_ignore_ascii_case(candidate))
    };
    if named(&["countrycode"]) {
        Ok(DataType::Text)
    } else if named(&["geometry", "geography", "cas", "molecularformula", "mediatype"]) {
        Ok(DataType::Blob(None))
    } else if named(POSTGRES_BUILTINS) {
        Err(crate::errors::Error::forward_refusal(format!(
            "{name} is a PostgreSQL built-in type with no SQLite equivalent. Remap the column to \
             a supported type before translating."
        )))
    } else {
        Err(crate::errors::Error::forward_refusal(format!(
            "{name} has no SQLite equivalent. If this is a domain, remap it to its base type \
             before translating."
        )))
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sqlparser::ast::DataType;

    use crate::{
        impls::test_fixtures::empty_schema,
        prelude::{Pg2SqliteOptions, Translator},
    };

    #[test]
    fn array_type_needs_a_representation() {
        use sqlparser::ast::ArrayElemTypeDef;

        let schema = empty_schema();
        let err = DataType::Array(ArrayElemTypeDef::None)
            .translate(&schema, &Pg2SqliteOptions::default())
            .expect_err("array type should be rejected without a representation");
        assert!(
            err.to_string().contains("with_array_representation"),
            "error should name the opt-in, got: {err}"
        );
    }

    #[test]
    fn array_type_maps_to_text_under_json_representation() {
        use sqlparser::ast::{ArrayElemTypeDef, DataType as Dt};

        use crate::traits::ArrayRepresentation;

        let schema = empty_schema();
        let options =
            Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json);
        for elem in [
            ArrayElemTypeDef::None,
            ArrayElemTypeDef::SquareBracket(Box::new(Dt::Int(None)), None),
            ArrayElemTypeDef::Qualified(Box::new(Dt::Int(None)), Some(4)),
        ] {
            assert_eq!(
                DataType::Array(elem).translate(&schema, &options).expect("array should translate"),
                DataType::Text
            );
        }
    }

    #[test]
    fn parenthesised_array_element_translates_with_or_without_not_null() {
        use sqlparser::ast::{ArrayElemTypeDef, DataType as Dt, ExactNumberInfo};

        use crate::traits::ArrayRepresentation;

        let schema = empty_schema();
        let options =
            Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json);
        let spellings: [fn(Box<Dt>) -> ArrayElemTypeDef; 2] =
            [ArrayElemTypeDef::Parenthesis, ArrayElemTypeDef::ParenthesisNotNull];
        for spelling in spellings {
            let scaled = Dt::Numeric(ExactNumberInfo::PrecisionAndScale(10, 2));
            let err = DataType::Array(spelling(Box::new(scaled)))
                .translate(&schema, &options)
                .expect_err("a scaled NUMERIC element should be refused");
            assert!(
                err.to_string().contains("NUMERIC(p,2)[] cannot be translated"),
                "error should name the scaled NUMERIC element, got: {err}"
            );
            assert_eq!(
                DataType::Array(spelling(Box::new(Dt::Int(None))))
                    .translate(&schema, &options)
                    .expect("an INT element should translate"),
                DataType::Text
            );
        }
    }
}
