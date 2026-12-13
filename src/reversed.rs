//! What reversing one SQLite statement gives back.

use alloc::collections::BTreeMap;

use sqlparser::ast::{DataType, Statement};

use crate::manifest::ColumnStorage;

/// A SQLite statement reversed to PostgreSQL, with what its parameters take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReversedStatement {
    /// The PostgreSQL statement, each SQLite bind index kept as `$N`.
    pub statement: Statement,
    /// What `$N` takes, keyed by `N`, for each parameter compared with, listed
    /// in an `IN` over, bounding a `BETWEEN` over, or written into a column,
    /// whose uses agree on one type.
    pub parameters: BTreeMap<u32, ParameterType>,
}

impl core::fmt::Display for ReversedStatement {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.statement.fmt(formatter)
    }
}

/// The PostgreSQL type a parameter takes, and how the value bound to the
/// SQLite statement spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterType {
    /// The declared type of the column the parameter meets.
    pub data_type: DataType,
    /// How that column stores its value in the replica, which is how the SQLite
    /// statement binds it.
    pub storage: ColumnStorage,
}
