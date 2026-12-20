//! Table names and serial declarations used by replica shapes.

use sql_traits::{
    structs::ParserDB,
    traits::{ColumnLike, TableLike},
};
use sqlparser::ast::{ColumnOption, CreateTable, DataType, Ident, ObjectName};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::object_name::{COLUMN_LOOKUP_CASE, last_ident_value_or_display},
};

/// The name SQLite files an object under, which folds ASCII case.
pub(crate) fn fold(name: &ObjectName) -> String {
    last_ident_value_or_display(name).to_ascii_lowercase()
}

/// Restores serial declarations from the catalog's integer columns.
pub(crate) fn as_declared(table: &CreateTable, schema: &ParserDB) -> Result<CreateTable, Error> {
    let mut declared = table.clone();
    for column in &mut declared.columns {
        let Some(stored) = table.column(&column.name.value, schema, COLUMN_LOOKUP_CASE)? else {
            continue;
        };
        if !stored.is_serial(schema) {
            continue;
        }
        column.data_type =
            DataType::Custom(ObjectName::from(vec![Ident::new("serial")]), Vec::new());
        column.options.retain(|option| !matches!(option.option, ColumnOption::Default(_)));
    }
    Ok(declared)
}
