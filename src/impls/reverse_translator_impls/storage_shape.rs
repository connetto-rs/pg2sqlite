//! Undoing a storage wrapper needs the column's PostgreSQL type, not the
//! wrapper's name.
//!
//! `unhex`, `hex`, `json_array` and `json_array_length` all appear in a replica
//! over a column whose PostgreSQL type is not the storage type: a `uuid` held
//! as a blob, an `integer[]` held as JSON text. Mapping each name to its
//! `bytea` or `json` counterpart named the storage type instead of the
//! declared one, and the server refused the statement with `operator does not
//! exist: uuid = bytea`, `cannot cast type uuid to bytea`, `column "xs" is of
//! type integer[] but expression is of type json` and `function
//! json_array_length(integer[]) does not exist`, all measured on 17.3.
//!
//! Two shapes need two answers. `hex` and `json_array_length` carry the column
//! as their argument, so the arms in `function.rs` read its declared type
//! themselves. `unhex`, a blob literal `X'...'` and `json_array` carry only a
//! value, and the type comes from the position they sit in: the other side of
//! a comparison, the column an `INSERT` fills, the column an `UPDATE` assigns.
//! Those positions call [`retype_for_declared`] with the type they already
//! know.

use alloc::borrow::Cow;

use sql_traits::{traits::DataTypeLike as _, utils::canonical_data_type};
use sqlparser::{
    ast::{
        Assignment, AssignmentTarget, CastKind, DataType, Expr, FunctionArguments, Ident,
        ObjectName, ObjectNamePart, Value, ValueWithSpan,
    },
    tokenizer::Location,
};

use super::helpers::unscale_integer_literal;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::last_ident,
        shared_helpers::{column_storage, declared_in_scope, scale_of},
        type_kind::TypeKind,
    },
    reversed::ParameterType,
};

/// The PostgreSQL type `expr` is declared with, when the schema names one.
///
/// `None` where `expr` names no column, since a literal or a computed value
/// has no declaration to undo a storage wrapper by.
///
/// # Errors
///
/// Propagates the unresolved reference the scope answers for a column no
/// relation in it declares. That case used to read as no declaration, which
/// reversed `unhex` by its storage type and emitted `decode(..., 'hex')`
/// against a column the server may hold as a uuid, where it answers
/// `operator does not exist: uuid = bytea`.
pub(crate) fn declared_data_type<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<DataType>, Error> {
    declared_in_scope(
        expr,
        schema,
        options,
        |column| Some(column.data_type().spelled(schema).into_owned()),
        declared_data_type,
    )
}

/// True when undoing `value` needs the column's declared type, so reading it
/// wrongly changes what the statement means.
///
/// A hex decode or a blob literal is a `bytea`, a `uuid` held as a blob, or
/// neither, and a JSON array is an array column or a document. Everything else
/// reverses the same whatever the column is declared as, so it never asks.
pub(crate) fn needs_declared_type(value: &Expr) -> bool {
    sqlite_blob(value).is_some() || is_json_array_construction(value)
}

/// True when `value` is the JSON array construction an array column's value
/// reverses from.
fn is_json_array_construction(value: &Expr) -> bool {
    let Expr::Function(function) = value else { return false };
    function_is_named(function, "json_build_array")
        || function_is_named(function, "jsonb_build_array")
}

/// Rewrites an already-reversed value for the column it lands in.
///
/// A `decode(x, 'hex')` landing in a `uuid` column becomes `CAST(x AS UUID)`,
/// which PostgreSQL accepts for the 32 hex digits SQLite's `unhex` took, a
/// blob literal `X'...'` becomes the uuid's text in a `uuid` column and the
/// bytea's hex text `'\x...'` in a `bytea` one, and a `json_build_array(...)`
/// landing in an array column becomes an `ARRAY[...]` constructor. Anything
/// else is returned untouched, including the `decode(x, 'hex')` a `bytea`
/// column takes and the `json_build_array(...)` a `json` column takes.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] for a blob landing in a `uuid` column
/// the replica holds as text, where SQLite compares a blob with text and never
/// matches, so no PostgreSQL form answers the same, and for a blob literal
/// that is not 16 bytes long.
pub(crate) fn retype_for_declared<DB: sql_traits::traits::DatabaseLike>(
    value: Expr,
    declared: &DataType,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    match TypeKind::of(crate::impls::type_kind::written_type(declared, schema).as_ref(), schema) {
        TypeKind::Uuid => retype_blob_as_uuid(value, options),
        TypeKind::Bytea => Ok(retype_blob_literal_as_bytea(value)),
        TypeKind::Array(_) => Ok(retype_json_array_as_array(value, declared)),
        _ => Ok(value),
    }
}

/// Reads the declared type of `peer` and retypes `value` for it, or notes it
/// as the type a placeholder `value` takes.
///
/// The type is read only for a value whose meaning depends on it, so a
/// reference the scope cannot answer costs nothing where the answer would
/// have changed nothing.
///
/// # Errors
///
/// Propagates the refusal [`retype_for_declared`] makes, the unresolved
/// reference [`declared_data_type`] answers for a value that does depend on
/// the declaration, and the refusal [`column_storage`] makes for the type a
/// placeholder takes.
pub(crate) fn retype_against_peer<DB: sql_traits::traits::DatabaseLike>(
    value: Expr,
    peer: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    if let Some(location) = bind_placeholder(&value) {
        note_parameter_type(location, peer, schema, options)?;
        return Ok(value);
    }
    if !needs_declared_type(&value) {
        return Ok(value);
    }
    match declared_data_type(peer, schema, options)? {
        Some(declared) => retype_for_declared(value, &declared, schema, options),
        None => Ok(value),
    }
}

/// The source location of `value` when it is a bind placeholder.
pub(crate) fn bind_placeholder(value: &Expr) -> Option<Location> {
    match value {
        Expr::Value(ValueWithSpan { value: Value::Placeholder(_), span }) => Some(span.start),
        _ => None,
    }
}

/// Notes the declared type of `peer` as the one the placeholder at `location`
/// takes.
///
/// A reference the scope cannot answer notes nothing, leaving the server to
/// type the parameter.
fn note_parameter_type<DB: sql_traits::traits::DatabaseLike>(
    location: Location,
    peer: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let Some(sink) = options.parameter_sink() else { return Ok(()) };
    let Ok(Some(mut data_type)) = declared_data_type(peer, schema, options) else { return Ok(()) };
    let storage = column_storage(
        crate::impls::type_kind::written_type(&data_type, schema).as_ref(),
        schema,
        options,
    )?;
    if let Cow::Owned(canonical) = canonical_data_type(&data_type) {
        data_type = canonical;
    }
    sink.borrow_mut().push((location, ParameterType { data_type, storage }));
    Ok(())
}

/// Undoes the storage shape of `value`, written into the column `column`
/// names on the relation the statement writes: minor units back to a decimal
/// and a storage wrapper back to the declared type.
///
/// `column` reads the written relation through the statement's scope, so a
/// view's column takes the type of the column it passes through. A column the
/// relation does not have leaves `value` as written, for the server to refuse.
///
/// # Errors
///
/// Propagates the refusal [`retype_for_declared`] makes.
pub(crate) fn reverse_written_value<DB: sql_traits::traits::DatabaseLike>(
    value: Expr,
    column: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    let Some((_, Ok(Some(_)))) = options.column_definitions(column, None).next() else {
        return Ok(value);
    };
    let value = match scale_of(column, schema, options).filter(|scale| *scale > 0) {
        Some(scale) => unscale_integer_literal(&value, scale).unwrap_or(value),
        None => value,
    };
    retype_against_peer(value, column, schema, options)
}

/// Undoes the storage shape of the values `assignment` writes into the
/// relation exposed as `relation`, one by one for a tuple target.
///
/// # Errors
///
/// Propagates the refusal [`reverse_written_value`] makes.
pub(crate) fn reverse_written_assignment<DB: sql_traits::traits::DatabaseLike>(
    assignment: &mut Assignment,
    relation: &Ident,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let reverse_one = |name: &ObjectName, value: &mut Expr| -> Result<(), Error> {
        let Some(column) = last_ident(name) else { return Ok(()) };
        let taken = core::mem::replace(value, Expr::Value(Value::Null.with_empty_span()));
        *value = reverse_written_value(taken, &written_column(relation, column), schema, options)?;
        Ok(())
    };
    match &assignment.target {
        AssignmentTarget::ColumnName(name) => reverse_one(name, &mut assignment.value),
        AssignmentTarget::Tuple(names) => {
            let Expr::Tuple(items) = &mut assignment.value else { return Ok(()) };
            names.iter().zip(items.iter_mut()).try_for_each(|(name, item)| reverse_one(name, item))
        }
    }
}

/// The reference to `column` of the written relation exposed as `relation`.
pub(crate) fn written_column(relation: &Ident, column: &Ident) -> Expr {
    Expr::CompoundIdentifier(vec![relation.clone(), column.clone()])
}

/// A SQLite blob, in the two shapes the reverse direction meets it.
enum SqliteBlob<'value> {
    /// The argument of the `decode(x, 'hex')` SQLite's `unhex(x)` reverses to.
    Decoded(&'value Expr),
    /// The hex digits of a blob literal `X'...'`, the form a bound blob takes.
    Literal(&'value str),
}

impl core::fmt::Display for SqliteBlob<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Decoded(argument) => write!(f, "unhex({argument})"),
            Self::Literal(digits) => write!(f, "X'{digits}'"),
        }
    }
}

/// `decode(x, 'hex')` -> `CAST(x AS UUID)` and `X'...'` -> the uuid's text for
/// a `uuid` column.
fn retype_blob_as_uuid<DB: sql_traits::traits::DatabaseLike>(
    value: Expr,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    let Some(blob) = sqlite_blob(&value) else { return Ok(value) };

    match options.get_uuid_representation() {
        Some(crate::prelude::UuidRepresentation::Blob) => {
            match blob {
                SqliteBlob::Decoded(hex_argument) => {
                    Ok(Expr::Cast {
                        expr: Box::new(hex_argument.clone()),
                        data_type: DataType::Uuid,
                        format: None,
                        kind: CastKind::DoubleColon,
                    })
                }
                SqliteBlob::Literal(digits) => uuid_text_literal(digits),
            }
        }
        Some(crate::prelude::UuidRepresentation::Text) => {
            Err(Error::reverse_refusal(format!(
                "{blob} cannot be reversed against a uuid column: this translation holds a uuid \
                 as text, so SQLite compares a blob with text and matches nothing, and no \
                 PostgreSQL expression answers that. Compare the column with the uuid's text \
                 instead."
            )))
        }
        None => {
            Err(Error::reverse_refusal(format!(
                "{blob} cannot be reversed against a uuid column without knowing how this \
                 translation holds a uuid: the blob form reverses to a uuid and the text form has \
                 no faithful reversal at all. Set the uuid representation on the options."
            )))
        }
    }
}

/// `X'...'` -> the untyped `'\x...'` for a `bytea` column.
///
/// PostgreSQL reads `X'...'` as a bit string, which a `bytea` column refuses
/// with `column is of type bytea but expression is of type bit` and compares
/// with `operator does not exist: bytea = bit`. The hex text is untyped, so
/// the column it meets types it as `bytea`, as [`uuid_text_literal`] does for
/// a `uuid`. A `decode(x, 'hex')` is already a `bytea` and stays.
fn retype_blob_literal_as_bytea(value: Expr) -> Expr {
    match value {
        Expr::Value(ValueWithSpan { value: Value::HexStringLiteral(mut digits), span }) => {
            digits.insert_str(0, "\\x");
            Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(digits), span })
        }
        other => other,
    }
}

/// The untyped `'xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx'` for a blob literal's 32
/// hex digits, which PostgreSQL types from the `uuid` column it meets and a
/// statement's reader binds as a plain value, where it would not bind a cast.
fn uuid_text_literal(digits: &str) -> Result<Expr, Error> {
    if digits.len() != 32 || !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        return Err(Error::reverse_refusal(format!(
            "X'{digits}' cannot be reversed against a uuid column: a uuid is 16 bytes, so SQLite \
             compares it with this blob and matches nothing, and PostgreSQL refuses it as a uuid."
        )));
    }
    let mut text = String::with_capacity(36);
    for (index, digit) in digits.chars().enumerate() {
        if matches!(index, 8 | 12 | 16 | 20) {
            text.push('-');
        }
        text.push(digit.to_ascii_lowercase());
    }
    Ok(Expr::Value(Value::SingleQuotedString(text).with_empty_span()))
}

/// The blob `value` is, when it is one of the shapes the reverse direction
/// builds for a SQLite blob.
fn sqlite_blob(value: &Expr) -> Option<SqliteBlob<'_>> {
    match value {
        Expr::Value(ValueWithSpan { value: Value::HexStringLiteral(digits), .. }) => {
            Some(SqliteBlob::Literal(digits))
        }
        Expr::Function(function) => {
            if !function_is_named(function, "decode") {
                return None;
            }
            let FunctionArguments::List(list) = &function.args else { return None };
            let [first, second] = list.args.as_slice() else { return None };
            if !second.to_string().eq_ignore_ascii_case("'hex'") {
                return None;
            }
            argument_expr(first).map(SqliteBlob::Decoded)
        }
        _ => None,
    }
}

/// `json_build_array(a, b)` -> `ARRAY[a, b]`, and the empty call -> an empty
/// array constructor cast to the column's type, which is the only form
/// PostgreSQL takes for one.
fn retype_json_array_as_array(value: Expr, declared: &DataType) -> Expr {
    let Expr::Function(function) = &value else { return value };
    if !function_is_named(function, "json_build_array")
        && !function_is_named(function, "jsonb_build_array")
    {
        return value;
    }
    let elements: Vec<Expr> = match &function.args {
        FunctionArguments::List(list) => {
            let Some(elements) =
                list.args.iter().map(|argument| argument_expr(argument).cloned()).collect()
            else {
                return value;
            };
            elements
        }
        FunctionArguments::None => Vec::new(),
        FunctionArguments::Subquery(_) => return value,
    };
    let constructor = Expr::Array(sqlparser::ast::Array { elem: elements, named: true });
    if matches!(&constructor, Expr::Array(array) if array.elem.is_empty()) {
        return Expr::Cast {
            expr: Box::new(constructor),
            data_type: declared.clone(),
            format: None,
            kind: CastKind::DoubleColon,
        };
    }
    constructor
}

/// The expression a function argument carries, ignoring the named forms no
/// storage wrapper uses.
fn argument_expr(argument: &sqlparser::ast::FunctionArg) -> Option<&Expr> {
    match argument {
        sqlparser::ast::FunctionArg::Unnamed(sqlparser::ast::FunctionArgExpr::Expr(expr))
        | sqlparser::ast::FunctionArg::Named {
            arg: sqlparser::ast::FunctionArgExpr::Expr(expr),
            ..
        }
        | sqlparser::ast::FunctionArg::ExprNamed {
            arg: sqlparser::ast::FunctionArgExpr::Expr(expr),
            ..
        } => Some(expr),
        _ => None,
    }
}

/// Whether `function` is the single-part name `name`, compared without case.
fn function_is_named(function: &sqlparser::ast::Function, name: &str) -> bool {
    let [ObjectNamePart::Identifier(ident)] = function.name.0.as_slice() else { return false };
    ident.value.eq_ignore_ascii_case(name)
}

/// True when `declared` is an array type, whose length PostgreSQL reads with
/// `array_length` rather than a JSON function.
pub(crate) fn is_array_type<DB: sql_traits::traits::DatabaseLike>(
    declared: &DataType,
    schema: &DB,
) -> bool {
    matches!(
        TypeKind::of(crate::impls::type_kind::written_type(declared, schema).as_ref(), schema),
        TypeKind::Array(_)
    )
}
