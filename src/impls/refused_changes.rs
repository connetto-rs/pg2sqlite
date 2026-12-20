//! The schema changes forward translation refuses.
//!
//! A batch builds its schema from statements that create and alter objects,
//! and never drops or renames a table, a view, a column, a function, a type
//! or a schema. A batch translated against an existing schema reads and
//! writes rows only, and changes no object of that schema.

use sqlparser::ast::{
    AlterFunction, AlterFunctionOperation, AlterFunctionSignature, AlterSchema,
    AlterSchemaOperation, AlterTableOperation, AlterType, AlterTypeOperation, ObjectType, SetExpr,
    Statement,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, impls::privileges::statement_refusals::may_change_relations_or_grants};

/// The drop or rename `statement` makes, named as the statement spells it.
#[must_use]
pub(crate) fn drop_or_rename(statement: &Statement) -> Option<&'static str> {
    match statement {
        Statement::Drop { object_type: ObjectType::Table, .. } => Some("DROP TABLE"),
        Statement::Drop { object_type: ObjectType::View, .. } => Some("DROP VIEW"),
        Statement::DropFunction(_) => Some("DROP FUNCTION"),
        Statement::RenameTable(_) => Some("RENAME TABLE"),
        Statement::AlterTable(alter_table) => {
            alter_table.operations.iter().find_map(|operation| {
                match operation {
                    AlterTableOperation::RenameTable { .. } => Some("ALTER TABLE ... RENAME TO"),
                    AlterTableOperation::RenameColumn { .. } => {
                        Some("ALTER TABLE ... RENAME COLUMN")
                    }
                    AlterTableOperation::DropColumn { .. } => Some("ALTER TABLE ... DROP COLUMN"),
                    _ => None,
                }
            })
        }
        Statement::AlterType(AlterType { operation: AlterTypeOperation::Rename(_), .. }) => {
            Some("ALTER TYPE ... RENAME TO")
        }
        Statement::AlterFunction(AlterFunction {
            signature: AlterFunctionSignature::Function(_),
            operation: AlterFunctionOperation::RenameTo { .. },
        }) => Some("ALTER FUNCTION ... RENAME TO"),
        Statement::AlterFunction(AlterFunction {
            signature: AlterFunctionSignature::Function(_),
            operation: AlterFunctionOperation::SetSchema { .. },
        }) => Some("ALTER FUNCTION ... SET SCHEMA"),
        Statement::AlterSchema(AlterSchema { operations, .. })
            if operations
                .iter()
                .any(|operation| matches!(operation, AlterSchemaOperation::Rename { .. })) =>
        {
            Some("ALTER SCHEMA ... RENAME TO")
        }
        _ => None,
    }
}

/// The refusal of `statement`, which makes the drop or rename `construct`.
#[must_use]
pub(crate) fn drop_or_rename_refusal(statement: &Statement, construct: &str) -> Error {
    Error::forward_refusal(format!(
        "`{statement}` is refused. Forward translation builds the replica from statements that \
         create and alter objects, and never drops or renames a table, a view, a column, a \
         function, a type or a schema. Write the schema without the {construct}, under the \
         names it ends with."
    ))
}

/// Refuses the first statement of `statements` making a drop or a rename.
///
/// # Errors
///
/// The refusal of that statement.
pub(crate) fn reject_drops_and_renames(statements: &[Statement]) -> Result<(), Error> {
    match statements.iter().find_map(|statement| Some((statement, drop_or_rename(statement)?))) {
        Some((statement, construct)) => Err(drop_or_rename_refusal(statement, construct)),
        None => Ok(()),
    }
}

/// Refuses the first statement of `statements`, a batch translated against an
/// existing schema, that may change an object of it.
///
/// # Errors
///
/// The refusal of that statement.
pub(crate) fn reject_schema_changes(statements: &[Statement]) -> Result<(), Error> {
    match statements.iter().find(|statement| changes_schema(statement)) {
        Some(statement) => {
            Err(Error::forward_refusal(format!(
                "`{statement}` is refused. A batch translated against an existing schema \
                 queries and writes rows only, and changes no object of that schema. Translate \
                 the statements building the schema together, as one batch."
            )))
        }
        None => Ok(()),
    }
}

/// Whether `statement` may change an object of the schema, a `SELECT ...
/// INTO` creating a table.
fn changes_schema(statement: &Statement) -> bool {
    match statement {
        Statement::Query(query) => selects_into(&query.body),
        statement => may_change_relations_or_grants(statement),
    }
}

/// Whether `body` creates a table through `SELECT ... INTO`.
fn selects_into(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.into.is_some(),
        SetExpr::Query(query) => selects_into(&query.body),
        SetExpr::SetOperation { left, .. } => selects_into(left),
        _ => false,
    }
}
