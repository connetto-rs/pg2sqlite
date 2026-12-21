//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `Column` type.

use sql_traits::traits::{ColumnLike, DataTypeLike as _, DatabaseLike};
use sqlparser::ast::{
    CastKind, CheckConstraint, ColumnDef, ColumnOption, ColumnOptionDef, DataType, Expr, Ident,
    IndexColumn, ObjectName, PrimaryKeyConstraint, Value, ValueWithSpan,
};
use sqlparser_expr_eval::syntax::unnest;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::column_without_keys_left_to_server,
        object_name::{declared_column_ident, last_ident_value_or_display},
        shared_helpers::{
            declares_identity, minor_unit_scale, numeric_literal_value, scale_decimal_literal,
            typed_text_literal,
        },
        translator_impls::{
            data_type::{
                bit_binary_digits_check_expr, bit_exact_length_check_expr, bit_length,
                bit_max_length_check_expr, character_length, character_length_bound_expr,
                is_serial_type, numeric_precision_bound_expr, regular_int_range_bound_expr,
                scaled_numeric, small_int_range_bound_expr,
            },
            hidden_referenced_rows::native_actions,
            plpgsql::fold,
            stored_text::stored_text_check,
            uuid::{
                is_blob_uuid_representation, is_uuid_data_type, uuid_blob_length_check_expr,
                wrap_uuid_column_default,
            },
        },
        type_kind::{IntegerWidth, TypeKind},
    },
    prelude::Pg2SqliteOptions,
    traits::translator::TranslatorWithContext,
};

/// Rewrites a literal default as minor units, preserving `NULL`.
fn scaled_numeric_default(expr: &Expr, scale: u32) -> Result<Option<Expr>, Error> {
    let peeled = unnest(expr);

    if let Some(scaled) = scale_decimal_literal(peeled, scale)? {
        return Ok(Some(scaled));
    }

    match peeled {
        Expr::Value(ValueWithSpan { value: Value::Null, .. }) => Ok(Some(peeled.clone())),
        _ => Ok(None),
    }
}

/// The `DEFAULT` a column declares, in the units the translated column stores.
///
/// One accessor because two emitters need the same answer: the column
/// definition, which carries it into the table, and the RLS INSERT trigger,
/// which has to reproduce it because a SQLite view holds no defaults. A
/// `NUMERIC(10,2) DEFAULT 1.5` column stores minor units, so both have to read
/// 150. A UUID BLOB column's text-literal default must become the same
/// binary-conversion expression an explicit insert of that literal would use,
/// or the trigger and the table definition diverge.
///
/// # Errors
///
/// Returns [`Error::TranslationRefusal`] when a scaled `NUMERIC` column's
/// default is not one number at the column's scale, or when a UUID BLOB
/// column's default is a text literal that is not a valid UUID.
pub(crate) fn declared_default<DB: sql_traits::traits::DatabaseLike>(
    column: &<DB as DatabaseLike>::Column,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    let data_type = column.data_type(schema);
    let name = declared_column_ident(column);
    let kind = TypeKind::of(data_type, schema);
    bare_default(column, schema, options)?
        .map(|expr| {
            let scaled = sqlparser_expr_eval::minimal_parentheses(scaled_default(
                data_type, &name, &expr, schema,
            )?);
            if matches!(kind, TypeKind::Text | TypeKind::VarChar { .. })
                && crate::impls::character::is_character(&expr, schema, options)?
            {
                return Ok(Expr::Cast {
                    kind: sqlparser::ast::CastKind::Cast,
                    expr: Box::new(scaled),
                    data_type: DataType::Text,
                    format: None,
                });
            }
            if let Some(length) = crate::impls::character::declared_length(data_type, schema) {
                crate::impls::character::assigned(scaled, length, options)
            } else if kind == TypeKind::Uuid && is_blob_uuid_representation(options) {
                wrap_uuid_column_default(&name, scaled, options)
            } else if crate::impls::temporal_literals::temporal_literal_kind(&kind).is_some() {
                // PostgreSQL casts a default to the column type, which a
                // trigger spells out.
                Ok(Expr::Cast {
                    kind: sqlparser::ast::CastKind::Cast,
                    expr: Box::new(scaled),
                    data_type: data_type.spelled(schema).into_owned(),
                    format: None,
                })
            } else {
                Ok(scaled)
            }
        })
        .transpose()
}

/// Normalizes a column's default against its declared destination type.
pub(crate) fn bare_default<DB: sql_traits::traits::DatabaseLike>(
    column: &DB::Column,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    column
        .default_expression()
        .map(|expression| {
            crate::impls::scope_context::bare_literals(
                expression.clone(),
                Some(column.data_type(schema).spelled(schema).as_ref()),
                schema,
                options,
            )
        })
        .transpose()
}

/// `expr` cast to `jsonb`, as PostgreSQL assigns a computed value to a `jsonb`
/// column, or `None` for a literal, which the column's own conversion reads,
/// and for any other column.
fn jsonb_assignment<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    expr: &Expr,
    schema: &DB,
) -> Option<Expr> {
    (is_jsonb(data_type, schema) && !matches!(expr, Expr::Value(_))).then(|| {
        Expr::Cast {
            kind: sqlparser::ast::CastKind::Cast,
            expr: Box::new(expr.clone()),
            data_type: DataType::JSONB,
            format: None,
        }
    })
}

/// Whether `data_type` is `jsonb`.
fn is_jsonb<DB: sql_traits::traits::DatabaseLike>(data_type: &DB::DataType, schema: &DB) -> bool {
    TypeKind::of(data_type, schema) == TypeKind::Jsonb
}

/// Applies the declared column's assignment cast to a generation expression.
fn assignment_generated<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    option: &ColumnOptionDef,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ColumnOptionDef>, Error> {
    let ColumnOption::Generated {
        generated_as,
        sequence_options,
        generation_expr: Some(expr),
        generation_expr_mode,
        generated_keyword,
    } = &option.option
    else {
        return Ok(None);
    };
    let assigned = if requires_text_assignment(expr, data_type, schema, options)? {
        Some(Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(expr.clone()),
            data_type: DataType::Text,
            format: None,
        })
    } else {
        jsonb_assignment(data_type, expr, schema)
    };
    Ok(assigned.map(|assigned| {
        ColumnOptionDef {
            name: option.name.clone(),
            option: ColumnOption::Generated {
                generated_as: *generated_as,
                sequence_options: sequence_options.clone(),
                generation_expr: Some(assigned),
                generation_expr_mode: *generation_expr_mode,
                generated_keyword: *generated_keyword,
            },
        }
    }))
}

/// A declared default in the units the translated column stores.
fn scaled_default<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    name: &Ident,
    expr: &Expr,
    schema: &DB,
) -> Result<Expr, Error> {
    if is_jsonb(data_type, schema)
        && let Expr::Value(literal) = expr
        && let Some(document) = crate::impls::jsonb::document_literal(&literal.value)
    {
        return document;
    }
    if let Some(assigned) = jsonb_assignment(data_type, expr, schema) {
        return Ok(assigned);
    }
    let Some(scale) = minor_unit_scale(data_type, schema) else {
        if let Some(boolean) = typed_text_literal(data_type, schema, expr)? {
            return Ok(boolean);
        }
        return round_scale_zero_default(data_type, expr, schema);
    };
    scaled_numeric_default(expr, scale)?.ok_or_else(|| {
        Error::forward_refusal(format!(
            "the DEFAULT on column '{}' does not land as one number at the column's scale. The \
             column is a NUMERIC held as an INTEGER of minor units, so the default has to be a \
             plain literal, which PostgreSQL coerces the same way. Write it as a number at the \
             column's scale, or drop it.",
            name
        ))
    })
}

/// Rounds literal defaults of scale-zero numeric columns.
fn round_scale_zero_default<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    expr: &Expr,
    schema: &DB,
) -> Result<Expr, Error> {
    let Some(Ok(_)) = scaled_numeric(data_type, schema) else { return Ok(expr.clone()) };
    let peeled = unnest(expr);
    let Some(number) = numeric_literal_value(peeled) else { return Ok(peeled.clone()) };
    let rounded = number.to_i64_rounded().ok_or_else(|| {
        Error::forward_refusal(format!("the numeric default {expr} exceeds an integer."))
    })?;
    Ok(crate::impls::function_helpers::number_literal(&rounded.to_string()))
}

/// The `COLLATE` a `jsonb` column of `table` declares, comparing its canonical
/// texts under `jsonb`'s own order, `None` for any other column.
///
/// # Errors
///
/// Refuses a `jsonb` column when `options` names no `jsonb` functions.
fn jsonb_collation<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    table: &ObjectName,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<ColumnOptionDef>, crate::errors::Error> {
    if !is_jsonb(crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(), schema)
    {
        return Ok(None);
    }
    let functions = crate::impls::jsonb::functions(
        options,
        &format!("the column {}.{}", last_ident_value_or_display(table), column.name.value),
    )?;
    Ok(Some(ColumnOptionDef {
        name: None,
        option: ColumnOption::Collation(ObjectName::from(vec![Ident::new(
            functions.collation.as_str(),
        )])),
    }))
}

/// Translates a column definition, reporting what its declared type loses.
///
/// `table` is taken rather than derived because a warning naming only the
/// column does not identify it: two tables may both have a `created_at`. Both
/// callers, `CREATE TABLE` and `ALTER TABLE ADD COLUMN`, know the name.
///
/// `table_primary_key` is the table's `PRIMARY KEY` constraints, which the
/// column alone cannot see and which decide whether it is SQLite's rowid
/// alias. A single plain constraint naming only this column is folded into
/// the column, since `AUTOINCREMENT` is a column-level option in SQLite and
/// the key has to carry it. `ALTER TABLE ADD COLUMN` passes none, since
/// SQLite cannot add a primary key that way.
///
/// This is a free function rather than a
/// [`Translator`](crate::traits::Translator) impl for the same reason: the
/// trait's signature has nowhere to put the table, and an impl that reported an
/// unqualified column would be the defect this exists to fix.
pub(crate) fn translate_column_def<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    table: &ObjectName,
    table_primary_key: &[&PrimaryKeyConstraint],
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<ColumnDef, crate::errors::Error> {
    // Keys left to the server and actions run as triggers go before anything
    // reads the options.
    let kept_column = column_without_keys_left_to_server(column, table, schema, options, emit)?;
    let column = &*native_actions(kept_column.as_ref().unwrap_or(column), table, schema, options)?;
    let translated_type = column.data_type.translate_with_warnings(schema, options, emit)?;
    let declared = crate::impls::type_kind::written_type(&column.data_type, schema);
    // Both an identity column and a serial ask SQLite to supply values, which
    // it does only through the rowid alias, so both need the translated type
    // and the table's key before anything else is decided.
    let has_identity = declares_identity(&column.options);
    let is_serial = is_serial_type(declared.as_ref(), schema);

    if has_identity || is_serial {
        if !is_rowid_alias(&translated_type, column, table_primary_key) {
            return Err(no_value_source(&column.name, is_serial));
        }
        if !is_serial {
            reject_identity_sequence_options(column)?;
        }
        // The identity clause is dropped, since `INTEGER PRIMARY KEY`
        // assigns for itself, and `AUTOINCREMENT` follows the key so the
        // assignment is a high-water mark rather than `max(rowid) + 1`: a
        // PostgreSQL sequence never hands out the key of a deleted row, and
        // a bare rowid does.
        let mut translated_options: Vec<ColumnOptionDef> = Vec::new();
        for option in &column.options {
            if matches!(option.option, ColumnOption::Generated { generation_expr: None, .. }) {
                continue;
            }
            let is_primary_key = matches!(option.option, ColumnOption::PrimaryKey(_));
            translated_options.extend(option.translate_with_warnings(schema, options, emit)?);
            if is_primary_key {
                translated_options.push(autoincrement_option());
            }
        }
        if let Some(folded) = folded_primary_key(column, table_primary_key, schema) {
            translated_options.push(folded);
            translated_options.push(autoincrement_option());
        }
        report_rowid_sequence_divergence(column, table, is_serial, emit);
        return Ok(ColumnDef {
            name: column.name.clone(),
            data_type: translated_type,
            options: translated_options,
        });
    }

    // D1 makes a scaled NUMERIC column an INTEGER of minor units, and the
    // declared DEFAULT writes into it like any other statement, so it scales
    // here, before translation, while the raw literal is still recognisable.
    let mut translated_options: Vec<ColumnOptionDef> = column
        .options
        .iter()
        .map(|o| {
            let ColumnOption::Default(expr) = &o.option else {
                let generated = assignment_generated(declared.as_ref(), o, schema, options)?;
                return generated
                    .as_ref()
                    .unwrap_or(o)
                    .translate_with_warnings(schema, options, emit);
            };
            let expression = crate::impls::scope_context::bare_literals(
                expr.clone(),
                Some(declared.as_ref().spelled(schema).as_ref()),
                schema,
                options,
            )?;
            let scaled =
                assignment_default(declared.as_ref(), &column.name, &expression, schema, options)?;
            let default_expr = if is_uuid_data_type(declared.as_ref(), schema)
                && is_blob_uuid_representation(options)
            {
                wrap_uuid_column_default(&column.name, scaled, options)?
            } else {
                scaled
            };
            let translated = ColumnOptionDef {
                name: o.name.clone(),
                option: ColumnOption::Default(default_expr),
            }
            .translate_with_warnings(schema, options, emit)?;
            let source =
                crate::impls::timezone::timestamp_awareness(expr, schema, options).ok().flatten();
            crate::impls::shared_helpers::temporal_precision_replay_refusal(
                expr,
                declared.as_ref(),
                schema,
                options,
            )?;
            temporal_default(&column.data_type, translated, source, expr, schema, options)
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();

    character_options(&mut translated_options, declared.as_ref(), schema, options)?;
    translated_options.extend(jsonb_collation(column, table, schema, options)?);

    for bound in declared_bound_checks(column, schema, options)? {
        translated_options.push(ColumnOptionDef {
            name: None,
            option: ColumnOption::Check(CheckConstraint {
                name: None,
                expr: Box::new(bound),
                enforced: None,
                no_inherit: false,
                on_conflict: None,
            }),
        });
    }

    report_column_downgrades(column, table, schema, options, emit);

    Ok(ColumnDef {
        name: column.name.clone(),
        data_type: translated_type,
        options: translated_options,
    })
}

fn assignment_default<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    column: &Ident,
    expression: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    if let Some(length) = crate::impls::character::declared_length(data_type, schema)
        && let Some(constant) =
            crate::impls::character::constant_default(expression, length, schema, options)?
    {
        return Ok(constant);
    }
    let assigned = scaled_default(data_type, column, expression, schema)?;
    Ok(if requires_text_assignment(expression, data_type, schema, options)? {
        Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(assigned),
            data_type: DataType::Text,
            format: None,
        }
    } else {
        assigned
    })
}

fn character_options<DB: sql_traits::traits::DatabaseLike>(
    translated: &mut Vec<ColumnOptionDef>,
    data_type: &DB::DataType,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), Error> {
    if !matches!(TypeKind::of(data_type, schema), TypeKind::Char { .. }) {
        return Ok(());
    }
    translated.push(ColumnOptionDef {
        name: None,
        option: ColumnOption::Collation(ObjectName::from(vec![Ident::new("RTRIM")])),
    });
    let Some(length) = crate::impls::character::declared_length(data_type, schema) else {
        return Ok(());
    };
    for option in translated {
        let (ColumnOption::Default(value)
        | ColumnOption::Generated { generation_expr: Some(value), .. }) = &mut option.option
        else {
            continue;
        };
        let original = core::mem::replace(value, Expr::Value(Value::Null.with_empty_span()));
        let assigned =
            match crate::impls::character::constant_default(&original, length, schema, options)? {
                Some(constant) => constant,
                None => crate::impls::character::assigned(original, length, options)?,
            };
        *value = crate::impls::translator_impls::column_option::parenthesize_default(assigned);
    }
    Ok(())
}

/// Whether assignment to the declared column converts a character value to
/// text.
fn requires_text_assignment<DB: sql_traits::traits::DatabaseLike>(
    source: &Expr,
    data_type: &DB::DataType,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, Error> {
    Ok(matches!(TypeKind::of(data_type, schema), TypeKind::Text | TypeKind::VarChar { .. })
        && crate::impls::character::is_character(source, schema, options)?)
}

/// A temporal column's translated `DEFAULT` in the text the column holds,
/// exactly as a written value would be converted, an instant read in the
/// request's zone.
fn temporal_default<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DataType,
    option: Option<ColumnOptionDef>,
    source: Option<crate::impls::timezone::TimestampAwareness>,
    written: &Expr,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<ColumnOptionDef>, Error> {
    let Some(kind) = crate::impls::temporal_literals::temporal_literal_kind(&TypeKind::of(
        crate::impls::type_kind::written_type(data_type, schema).as_ref(),
        schema,
    )) else {
        return Ok(option);
    };
    let Some(ColumnOptionDef { name, option: ColumnOption::Default(mut value) }) = option else {
        return Ok(option);
    };
    while let Expr::Nested(inner) = value {
        value = *inner;
    }
    let zoned = crate::impls::zone_clock::conversion_wall_clock(
        kind,
        source,
        "a temporal default",
        schema,
        options,
    )?;
    let value = crate::impls::shared_helpers::convert_temporal_value(
        kind,
        value,
        source,
        zoned,
        Some(written),
        Some("a temporal default"),
        Some(crate::impls::shared_helpers::ZoneSite { schema, options }),
    )?;
    Ok(Some(ColumnOptionDef {
        name,
        option: ColumnOption::Default(
            crate::impls::translator_impls::column_option::parenthesize_default(value),
        ),
    }))
}

/// Every bound PostgreSQL enforces through the column's declared type, as
/// `CHECK` expressions SQLite can enforce for itself.
///
/// SQLite's `INTEGER` is 64 bits and its `TEXT` is unbounded, and it promotes
/// an overflowing integer to `REAL` rather than failing, so without these a
/// replica would hold values PostgreSQL refuses. The UUID bound and the
/// stored text forms are here for the same reason they are a `CHECK` rather
/// than a translate-time rewrite: a bound parameter never passes through the
/// literal rewrites.
fn declared_bound_checks<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Expr>, crate::errors::Error> {
    let mut bounds = Vec::new();
    if let Some(labels) =
        crate::impls::enum_type::label_check(&column.name, &column.data_type, schema)
    {
        bounds.push(labels);
    }
    if is_uuid_data_type(
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
    ) && is_blob_uuid_representation(options)
    {
        bounds.push(uuid_blob_length_check_expr(&column.name));
    }
    bounds.extend(stored_text_check(
        &column.name,
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
        options,
    ));
    if let Some(scaled) = scaled_numeric(
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
    ) {
        let (precision, _) = scaled?;
        bounds.push(numeric_precision_bound_expr(&column.name, precision));
    }
    if let Some(bound) = integer_range_bound(column, schema) {
        bounds.push(bound);
    }
    if let Some(length) = character_length(
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
    )? {
        let mut bound = character_length_bound_expr(&column.name, length);
        if matches!(
            TypeKind::of(
                crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
                schema,
            ),
            TypeKind::Char { .. }
        ) {
            bound = Expr::BinaryOp {
                left: Box::new(crate::impls::function_helpers::simple_function_expr(
                    "length",
                    vec![crate::impls::character::text(crate::impls::character::assigned(
                        Expr::Identifier(column.name.clone()),
                        length,
                        options,
                    )?)],
                    None,
                )),
                op: sqlparser::ast::BinaryOperator::LtEq,
                right: Box::new(crate::impls::function_helpers::number_literal(
                    &length.to_string(),
                )),
            };
        }
        bounds.push(bound);
    }
    if let Some((fixed, declared)) = bit_length(
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
    ) {
        if let Some(n) = declared {
            bounds.push(if fixed {
                bit_exact_length_check_expr(&column.name, n)
            } else {
                bit_max_length_check_expr(&column.name, n)
            });
        }
        bounds.push(bit_binary_digits_check_expr(&column.name));
    }
    Ok(bounds)
}

/// The `CHECK` bound a narrower PostgreSQL integer needs.
///
/// SQLite's `INTEGER` is 64 bits, so a `smallint` or an `integer` column
/// would hold values PostgreSQL refuses outright, and a replica that then
/// replayed the row against the server would fail there instead.
fn integer_range_bound<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    schema: &DB,
) -> Option<Expr> {
    match TypeKind::of(
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
    ) {
        TypeKind::Integer(IntegerWidth::Small) => Some(small_int_range_bound_expr(&column.name)),
        TypeKind::Integer(IntegerWidth::Regular) => {
            Some(regular_int_range_bound_expr(&column.name))
        }
        _ => None,
    }
}

/// SQLite's `AUTOINCREMENT`, as a column option to follow the primary key.
///
/// It is dialect-specific in the AST, so it carries its keyword as a token
/// and must be emitted immediately after `PRIMARY KEY`, which is the only
/// place SQLite's grammar takes it.
fn autoincrement_option() -> ColumnOptionDef {
    ColumnOptionDef {
        name: None,
        option: ColumnOption::DialectSpecific(vec![sqlparser::tokenizer::Token::make_keyword(
            "AUTOINCREMENT",
        )]),
    }
}

/// Refuses an identity column whose sequence options the rowid cannot honour.
///
/// SQLite assigns rowid values from 1 in steps of 1, so `START WITH`,
/// `INCREMENT BY` and their siblings would be silently ignored and every
/// identifier the column produces would be offset from PostgreSQL's.
fn reject_identity_sequence_options(column: &ColumnDef) -> Result<(), crate::errors::Error> {
    for option in &column.options {
        let ColumnOption::Generated {
            generation_expr: None,
            sequence_options: Some(sequence_options),
            ..
        } = &option.option
        else {
            continue;
        };
        if sequence_options.is_empty() {
            continue;
        }
        return Err(Error::forward_refusal(format!(
            "GENERATED AS IDENTITY ({}) on column {} cannot be translated. SQLite assigns rowid \
             values starting from 1 with an increment of 1 and has no sequence engine, so these \
             options cannot be honoured. Remove them and let the rowid assign values, or manage \
             the counter in the application.",
            sequence_options.iter().map(ToString::to_string).collect::<Vec<_>>().join(" "),
            column.name
        )));
    }
    Ok(())
}

/// True when the translated column will be SQLite's rowid alias, the one place
/// SQLite assigns a value on its own.
///
/// The type must be exactly `INTEGER` and the column must be the whole primary
/// key. Both spellings of the key count, the column's own `PRIMARY KEY` option
/// and a single-column `PRIMARY KEY (n)` table constraint, because SQLite makes
/// an alias of either: measured on 3.46.0, `CREATE TABLE x (n INTEGER, t TEXT,
/// PRIMARY KEY (n)) STRICT` assigns 1 and 2 to two rows that name no value. A
/// composite key is not an alias, so a serial inside one has no value source.
fn is_rowid_alias(
    translated_type: &DataType,
    column: &ColumnDef,
    table_primary_key: &[&PrimaryKeyConstraint],
) -> bool {
    if !matches!(translated_type, DataType::Integer(None)) {
        return false;
    }
    column.options.iter().any(|o| matches!(o.option, ColumnOption::PrimaryKey(_)))
        || matches!(
            table_primary_key
                .iter()
                .flat_map(|primary_key| primary_key.columns.iter())
                .collect::<Vec<_>>()
                .as_slice(),
            [only] if names_column(only, column)
        )
}

/// Whether the key column `key` names `column`, the two identifiers folded
/// as PostgreSQL folds them.
fn names_column(key: &IndexColumn, column: &ColumnDef) -> bool {
    matches!(&key.column.expr, Expr::Identifier(name) if fold(name) == fold(&column.name))
}

/// Reports what the rowid cannot promise where a PostgreSQL sequence can.
///
/// `AUTOINCREMENT` keeps the high-water mark, so a deleted row's key is not
/// handed out again, and that is as close as SQLite gets. Two differences
/// remain, both verified on PostgreSQL 17: a supplied value moves the rowid
/// counter, where a sequence is untouched by one and keeps handing out the
/// values it was going to, and a rolled back insert consumes no rowid, where
/// a sequence has already advanced. Both make the next generated key differ
/// from PostgreSQL's, which a caller comparing keys across the two databases
/// has to know.
fn report_rowid_sequence_divergence(
    column: &ColumnDef,
    table: &ObjectName,
    is_serial: bool,
    emit: crate::warnings::WarningSink<'_>,
) {
    let construct = if is_serial { "SERIAL" } else { "GENERATED AS IDENTITY" };
    emit(crate::warnings::TranslationWarning::LossyDowngrade {
        construct: construct.to_string(),
        from: construct.to_string(),
        to: "INTEGER PRIMARY KEY AUTOINCREMENT".to_string(),
        location: column_location(column, table),
        reason: "SQLite counts from the table's high-water mark rather than from a sequence, \
                 so a deleted key is not reissued but two differences remain: a value supplied \
                 by an insert moves the counter, where a sequence ignores one, and a rolled \
                 back insert consumes no key, where a sequence has already advanced."
            .to_string(),
    });
}

/// The `PRIMARY KEY` option a table constraint becomes when it is folded onto
/// the identity column it names, or `None` when it stays a table constraint.
///
/// SQLite takes `AUTOINCREMENT` only directly after a column-level `PRIMARY
/// KEY`, so a generated key declared as a table constraint would otherwise
/// keep the plain rowid and hand out the key of a deleted row. Folding is
/// refused for anything the column-level option cannot carry, which leaves
/// such a table with the rowid it has today. The constraint's name moves with
/// it, since SQLite takes `CONSTRAINT <name> PRIMARY KEY` on a column.
pub(crate) fn folded_primary_key<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    table_primary_key: &[&PrimaryKeyConstraint],
    schema: &DB,
) -> Option<ColumnOptionDef> {
    let [primary_key] = table_primary_key else { return None };
    if !(is_serial_type(
        crate::impls::type_kind::written_type(&column.data_type, schema).as_ref(),
        schema,
    ) || declares_identity(&column.options))
    {
        return None;
    }
    if column.options.iter().any(|o| matches!(o.option, ColumnOption::PrimaryKey(_))) {
        return None;
    }
    if primary_key.index_name.is_some()
        || primary_key.index_type.is_some()
        || !primary_key.include.is_empty()
        || !primary_key.index_options.is_empty()
        || primary_key.characteristics.is_some()
    {
        return None;
    }
    let [only] = primary_key.columns.as_slice() else { return None };
    if !names_column(only, column) {
        return None;
    }
    Some(ColumnOptionDef {
        name: primary_key.name.clone(),
        option: ColumnOption::PrimaryKey(PrimaryKeyConstraint {
            name: None,
            columns: Vec::new(),
            ..(*primary_key).clone()
        }),
    })
}

/// Reports a column that asks SQLite to supply its values where SQLite cannot.
///
/// PostgreSQL's `SERIAL` is shorthand for `integer NOT NULL DEFAULT
/// nextval('...')`, so it is the same request an identity column makes, and
/// SQLite grants it only through the rowid alias. Left alone, a serial off the
/// key emitted a plain `INTEGER` and every row stored NULL in silence, while
/// the identity spelling and the literal `DEFAULT nextval('...')` both already
/// refused.
fn no_value_source(column: &Ident, is_serial: bool) -> Error {
    let construct = if is_serial { "SERIAL" } else { "GENERATED AS IDENTITY" };
    Error::forward_refusal(format!(
        "{construct} on column '{column}' cannot be expressed in SQLite. It asks the database to \
         supply the value, and SQLite does that only for an INTEGER PRIMARY KEY, which is its \
         rowid alias, so a column that is not the whole primary key has no value source. Make it \
         the table's INTEGER PRIMARY KEY, or declare it INTEGER NOT NULL and supply the value on \
         every insert."
    ))
}

/// Reports what a column's declared type loses on the way to SQLite.
///
/// Declared character length and NUMERIC are excluded: both survive as CHECKs
/// or minor-unit storage (D1).
fn report_column_downgrades<DB: sql_traits::traits::DatabaseLike>(
    column: &ColumnDef,
    table: &ObjectName,
    schema: &DB,
    options: &Pg2SqliteOptions,
    emit: crate::warnings::WarningSink<'_>,
) {
    let location = || column_location(column, table);
    let declared = crate::impls::type_kind::written_type(&column.data_type, schema);
    let kind = TypeKind::of(declared.as_ref(), schema);

    // SQLite has no zone-aware temporal type, so the value is stored as text
    // and compares as text. The stored-text CHECK holds a timestamptz to one
    // fixed-width UTC spelling per instant, whose text order is instant order.
    let zone_loss = match kind {
        TypeKind::Timestamp { zoned: true, .. } if options.is_stored_text_checks_omitted() => {
            Some(
                "SQLite has no zone-aware temporal type, so the value is stored as text and \
                 compares as text. The translation writes a timestamptz as UTC text with a \
                 +00:00 offset, but with the stored-text checks omitted a bound parameter or a \
                 row applied directly is stored as given, and two spellings of one moment \
                 (+02:00 vs +00:00) compare unequal.",
            )
        }
        TypeKind::Time { zoned: true, .. } => {
            Some(
                "SQLite has no zone-aware temporal type, so a time with time zone is stored as \
                 text with the offset it was written with and compares as text, and \
                 10:00:00+02:00 sorts after 09:00:00+00:00 although it is the earlier time in UTC.",
            )
        }
        _ => None,
    };
    if let Some(reason) = zone_loss {
        emit(crate::warnings::TranslationWarning::LossyDowngrade {
            construct: "WITH TIME ZONE".to_string(),
            from: column.data_type.to_string(),
            to: "TEXT".to_string(),
            location: location(),
            reason: reason.to_string(),
        });
    }

    // A jsonb value is stored as the text PostgreSQL prints for it and compared
    // under the replica's collation, which orders strings bytewise.
    if kind == TypeKind::Jsonb {
        emit(crate::warnings::TranslationWarning::LossyDowngrade {
            construct: "JSONB".to_string(),
            from: "JSONB".to_string(),
            to: "TEXT".to_string(),
            location: location(),
            reason: "The replica orders strings inside a jsonb value bytewise, as the C \
                     collation does, where a server whose default collation is another locale \
                     orders them by that locale."
                .to_string(),
        });
    }

    // tsvector parses input into sorted, deduplicated lexemes; TEXT stores the
    // raw string.
    if kind == TypeKind::TsVector {
        emit(crate::warnings::TranslationWarning::LossyDowngrade {
            construct: "TSVECTOR".to_string(),
            from: "TSVECTOR".to_string(),
            to: "TEXT".to_string(),
            location: location(),
            reason: "PostgreSQL parses tsvector input into normalised lexemes on write; \
                     the replica stores the raw string, so ::text projections differ."
                .to_string(),
        });
    }
}

/// Where a downgrade of `column`, declared on `table`, happened.
fn column_location(column: &ColumnDef, table: &ObjectName) -> crate::warnings::DowngradeLocation {
    crate::warnings::DowngradeLocation::Column {
        table: last_ident_value_or_display(table),
        column: column.name.value.clone(),
    }
}
