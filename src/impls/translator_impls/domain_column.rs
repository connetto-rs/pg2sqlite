//! Columns whose type is a domain, held as columns of the domain's base type
//! with its default, `NOT NULL` and checks.

use alloc::borrow::Cow;
use core::ops::ControlFlow;

use sql_traits::{
    traits::{ColumnLike, DataTypeLike, DatabaseLike, DomainConstraintLike, DomainLike, TableLike},
    utils::walk::walk_expressions_mut,
};
use sqlparser::ast::{
    CheckConstraint, ColumnDef, ColumnOption, ColumnOptionDef, CreateDomain, CreateTable, DataType,
    DropBehavior, Expr, Ident, ObjectName, ObjectType, Statement, TableConstraint,
};
use sqlparser_expr_eval::{minimal_parentheses, syntax::unnest};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{COLUMN_LOOKUP_CASE, declared_column_ident, quoted_ident},
        translator_impls::{check_triggers::CheckedTable, plpgsql::fold},
        type_kind::{domain_default, domains, written_type},
    },
};

/// A check of a domain, over the column the domain types.
pub(crate) struct DomainCheck {
    /// The name PostgreSQL gives the constraint.
    name: String,
    /// The condition, reading the column where the domain writes `VALUE`.
    pub(crate) condition: Expr,
}

/// Whether `expression` is `VALUE`, the value a domain's check reads.
fn is_checked_value(expression: &Expr) -> bool {
    matches!(unnest(expression), Expr::Identifier(name)
        if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("value"))
}

/// Puts `column` in place of every part of `condition` that `replaced`
/// answers for.
fn replace(condition: &mut Expr, column: &Ident, replaced: impl Fn(&Expr) -> bool) {
    let _: ControlFlow<()> = walk_expressions_mut(condition, |node| {
        if replaced(node) {
            *node = Expr::Identifier(column.clone());
        }
        ControlFlow::Continue(())
    });
}

/// The checks `data_type` holds the column `column` to, in the order
/// PostgreSQL tests them, the innermost domain's first and each domain's by
/// name.
///
/// # Errors
///
/// Propagates a failed schema lookup.
pub(crate) fn domain_checks<DB: DatabaseLike>(
    column: &Ident,
    data_type: &DB::DataType,
    schema: &DB,
) -> Result<Vec<DomainCheck>, Error> {
    let mut chain: Vec<_> = domains(data_type, schema).collect();
    chain.reverse();
    let mut checks = Vec::new();
    for domain in chain {
        let inherited = checks.len();
        let checked = domain.data_type(schema);
        let checked = checked.base_type(schema).unwrap_or(checked).spelled(schema);
        // PostgreSQL stores the value of a domain over another domain
        // relabelled as the base type.
        let is_relabelled_value = |expression: &Expr| {
            matches!(expression, Expr::Cast { expr, data_type, .. }
                if is_checked_value(expr)
                    && written_type(data_type, schema).spelled(schema) == checked)
        };
        for constraint in domain.constraints(schema)? {
            let mut condition = constraint.expression().clone();
            replace(&mut condition, column, is_relabelled_value);
            replace(&mut condition, column, is_checked_value);
            let condition = minimal_parentheses(condition);
            checks.push(DomainCheck { name: constraint.name().to_owned(), condition });
        }
        checks[inherited..].sort_by(|first, second| first.name.cmp(&second.name));
    }
    Ok(checks)
}

/// [`domain_checks`] of the catalog column `column`.
///
/// # Errors
///
/// Propagates a failed schema lookup.
#[expect(clippy::disallowed_methods, reason = "the checks are the domain's own")]
pub(crate) fn stored_domain_checks<DB: DatabaseLike>(
    column: &DB::Column,
    schema: &DB,
) -> Result<Vec<DomainCheck>, Error> {
    domain_checks(&declared_column_ident(column), column.data_type(schema), schema)
}

/// `column` as a column of its domain's base type held to the domain's
/// checks, or `None` for a column whose type is no domain.
///
/// # Errors
///
/// Refuses an array of a domain, whose elements no check reaches, and
/// propagates a failed schema lookup.
pub(crate) fn as_base_column<DB: DatabaseLike>(
    column: &ColumnDef,
    schema: &DB,
) -> Result<Option<ColumnDef>, Error> {
    let declared = written_type(&column.data_type, schema);
    let base = declared.base_type(schema);
    if base
        .unwrap_or(declared.as_ref())
        .array_element(schema)
        .is_some_and(|element| element.domain(schema).is_some())
    {
        return Err(Error::forward_refusal(format!(
            "Column {} of type {} is an array of a domain, which cannot be translated, since the \
             domain's checks would not reach the elements. Declare the array over the domain's \
             base type.",
            column.name, column.data_type
        )));
    }
    let Some(base) = base else { return Ok(None) };
    let mut options: Vec<ColumnOptionDef> = domain_checks(&column.name, declared.as_ref(), schema)?
        .into_iter()
        .map(|check| {
            ColumnOptionDef {
                name: Some(quoted_ident(&check.name)),
                option: ColumnOption::Check(CheckConstraint {
                    name: None,
                    expr: Box::new(check.condition),
                    enforced: None,
                    no_inherit: false,
                    on_conflict: None,
                }),
            }
        })
        .collect();
    options.extend(column.options.iter().cloned());
    Ok(Some(ColumnDef {
        name: column.name.clone(),
        data_type: base.spelled(schema).into_owned(),
        options,
    }))
}

/// `column` of `table` with the default and the `NOT NULL` its domain gives
/// it, a default the column declares winning over the domain's.
///
/// # Errors
///
/// Propagates a failed schema lookup.
pub(crate) fn with_domain_options<'c, DB: DatabaseLike>(
    column: &'c ColumnDef,
    table: Option<&DB::Table>,
    schema: &DB,
) -> Result<Cow<'c, ColumnDef>, Error> {
    let declared = written_type(&column.data_type, schema);
    if declared.domain(schema).is_none() {
        return Ok(Cow::Borrowed(column));
    }
    let mut added = Vec::new();
    let valued = column.options.iter().any(|option| {
        matches!(option.option, ColumnOption::Default(_) | ColumnOption::Generated { .. })
    });
    if !valued && let Some(default) = domain_default(declared.as_ref(), schema) {
        added.push(ColumnOption::Default(default.clone()));
    }
    let required = column
        .options
        .iter()
        .any(|option| matches!(option.option, ColumnOption::NotNull | ColumnOption::PrimaryKey(_)));
    if !required
        && let Some(table) = table
        && let Some(stored) = table.column(&column.name.value, schema, COLUMN_LOOKUP_CASE)?
        && !stored.is_nullable(schema)?
    {
        added.push(ColumnOption::NotNull);
    }
    if added.is_empty() {
        return Ok(Cow::Borrowed(column));
    }
    let mut completed = column.clone();
    completed
        .options
        .extend(added.into_iter().map(|option| ColumnOptionDef { name: None, option }));
    Ok(Cow::Owned(completed))
}

/// `create_table` with every column completed as [`with_domain_options`]
/// completes it. A `NOT NULL` a table constraint already gives is left to it.
///
/// # Errors
///
/// Fails as [`with_domain_options`] does.
pub(crate) fn with_domain_columns<'t, DB: DatabaseLike>(
    create_table: &'t CreateTable,
    table: Option<&DB::Table>,
    schema: &DB,
) -> Result<Cow<'t, CreateTable>, Error> {
    let required_by_constraint = |column: &ColumnDef| {
        create_table.constraints.iter().any(|constraint| {
            match constraint {
                TableConstraint::NotNull(not_null) => fold(&not_null.column) == fold(&column.name),
                TableConstraint::PrimaryKey(key) => {
                    key.columns.iter().any(|key| {
                        matches!(&key.column.expr, Expr::Identifier(name)
                            if fold(name) == fold(&column.name))
                    })
                }
                _ => false,
            }
        })
    };
    let mut completed = Cow::Borrowed(create_table);
    for (index, column) in create_table.columns.iter().enumerate() {
        let table = table.filter(|_| !required_by_constraint(column));
        if let Cow::Owned(column) = with_domain_options(column, table, schema)? {
            completed.to_mut().columns[index] = column;
        }
    }
    Ok(completed)
}

/// Refuses a domain check over one of `columns` that the roles writing the
/// table evaluate differently.
///
/// # Errors
///
/// Names the check, and propagates a failed schema lookup.
pub(crate) fn refuse_writer_checks<DB: DatabaseLike>(
    columns: &[ColumnDef],
    checked: &CheckedTable<'_, '_, DB>,
) -> Result<(), Error> {
    for column in columns {
        let declared = written_type(&column.data_type, checked.written);
        for check in domain_checks(&column.name, declared.as_ref(), checked.written)? {
            if checked.has_other_writers()? && checked.differs_by_writer(&check.condition) {
                return Err(Error::forward_refusal(format!(
                    "The check {} of domain {} reads the role, and a SECURITY DEFINER body or a \
                     foreign key action writes {} as its owner. PostgreSQL evaluates the check as \
                     the role writing, which the replica cannot do for the check of a domain. \
                     Declare the check on the table.",
                    check.name, column.data_type, checked.name
                )));
            }
        }
    }
    Ok(())
}

/// The name of a column of `schema` whose type goes through one of the
/// domains `names` name, with its table's.
///
/// # Errors
///
/// Propagates a failed schema lookup.
#[expect(clippy::disallowed_methods, reason = "the domain itself is looked for")]
fn column_over<DB: DatabaseLike>(
    names: &[ObjectName],
    schema: &DB,
) -> Result<Option<String>, Error> {
    let types: Vec<DataType> =
        names.iter().map(|name| DataType::Custom(name.clone(), Vec::new())).collect();
    let resolved: Vec<_> = types.iter().map(|data_type| written_type(data_type, schema)).collect();
    let targets: Vec<&DB::Domain> =
        resolved.iter().filter_map(|data_type| data_type.domain(schema)).collect();
    if targets.is_empty() {
        return Ok(None);
    }
    for table in schema.tables() {
        for column in table.columns(schema)? {
            let declared = column.data_type(schema);
            let stored = declared.array_element(schema).unwrap_or(declared);
            if domains(stored, schema)
                .any(|domain| targets.iter().any(|&dropped| core::ptr::eq(dropped, domain)))
            {
                return Ok(Some(format!("{}.{}", table.table_name(), column.column_name())));
            }
        }
    }
    Ok(None)
}

/// Whether `statement` drops types, domains among them.
pub(crate) fn drops_types(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Drop { object_type: ObjectType::Type, .. } | Statement::DropDomain(_)
    )
}

/// Refuses `statement`, one [`drops_types`] answers for, when its `CASCADE`
/// drops a column of an enum or of a domain, which PostgreSQL drops with its
/// type.
///
/// # Errors
///
/// Names the column, and propagates a failed schema lookup.
pub(crate) fn refuse_dropped_columns<DB: DatabaseLike>(
    statement: &Statement,
    schema: &DB,
) -> Result<(), Error> {
    let (names, cascade) = match statement {
        Statement::Drop { object_type: ObjectType::Type, names, cascade, .. } => {
            crate::impls::enum_type::drop_type(names, *cascade, schema)?;
            (names, *cascade)
        }
        Statement::DropDomain(dropped) => {
            (&dropped.names, dropped.drop_behavior == Some(DropBehavior::Cascade))
        }
        _ => return Ok(()),
    };
    if cascade && let Some(column) = column_over(names, schema)? {
        return Err(Error::forward_refusal(format!(
            "DROP DOMAIN ... CASCADE drops column {column}, which SQLite cannot drop alongside \
             its CHECK. Drop the column first."
        )));
    }
    Ok(())
}

/// Refuses a domain with a collation SQLite has no form for while a column is
/// of it. `C` and `POSIX` are the byte order SQLite compares text in.
///
/// # Errors
///
/// Names the column, and propagates a failed schema lookup.
pub(crate) fn refuse_collated<DB: DatabaseLike>(
    domain: &CreateDomain,
    schema: &DB,
) -> Result<(), Error> {
    let Some(collation) = &domain.collation else { return Ok(()) };
    if ["C", "POSIX"].contains(&fold(collation).to_uppercase().as_str()) {
        return Ok(());
    }
    match column_over(core::slice::from_ref(&domain.name), schema)? {
        Some(column) => {
            Err(Error::forward_refusal(format!(
                "Domain {} gives column {column} the collation {collation}, which SQLite has no \
                 form for. Only C and POSIX order text as SQLite does.",
                domain.name
            )))
        }
        None => Ok(()),
    }
}
