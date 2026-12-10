//! Runs SQL text on a diesel `SqliteConnection` with positional parameters
//! and reads each cell under the storage class SQLite reports, so a test
//! asserting an `i64` fails when the value is stored as `REAL` or `TEXT`.

use diesel::{
    deserialize::{self, FromSql},
    prelude::*,
    query_builder::{BoxedSqlQuery, SqlQuery},
    result::Error,
    sql_types::{BigInt, Binary, Double, Nullable, Text},
    sqlite::{Sqlite, SqliteType, SqliteValue},
};
use diesel_dynamic_schema::dynamic_value::{Any, DynamicRow, NamedField};

/// One SQLite value under its storage class.
#[derive(Debug, PartialEq)]
pub enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Cell {
    fn storage_class(&self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Integer(_) => "INTEGER",
            Self::Real(_) => "REAL",
            Self::Text(_) => "TEXT",
            Self::Blob(_) => "BLOB",
        }
    }
}

impl FromSql<Any, Sqlite> for Cell {
    fn from_sql(value: SqliteValue<'_, '_, '_>) -> deserialize::Result<Self> {
        Ok(match value.value_type() {
            Some(SqliteType::SmallInt | SqliteType::Integer | SqliteType::Long) => {
                Self::Integer(<i64 as FromSql<BigInt, Sqlite>>::from_sql(value)?)
            }
            Some(SqliteType::Float | SqliteType::Double) => {
                Self::Real(<f64 as FromSql<Double, Sqlite>>::from_sql(value)?)
            }
            Some(SqliteType::Text) => {
                Self::Text(<String as FromSql<Text, Sqlite>>::from_sql(value)?)
            }
            Some(SqliteType::Binary) => {
                Self::Blob(<Vec<u8> as FromSql<Binary, Sqlite>>::from_sql(value)?)
            }
            None => Self::Null,
        })
    }

    fn from_nullable_sql(value: Option<SqliteValue<'_, '_, '_>>) -> deserialize::Result<Self> {
        value.map_or(Ok(Self::Null), Self::from_sql)
    }
}

/// Why a cell does not read as the requested Rust type.
#[derive(Debug, thiserror::Error)]
pub enum CellError {
    #[error("a {found} cell does not read as {expected}")]
    StorageClass { expected: &'static str, found: &'static str },
    #[error("INTEGER {value} does not fit {expected}")]
    OutOfRange { expected: &'static str, value: i64 },
    #[error("the row has no column {0}")]
    MissingColumn(String),
}

/// A Rust type one cell reads as, accepting only the storage classes that
/// hold it without conversion.
pub trait FromCell: Sized {
    /// Reads `cell`.
    ///
    /// # Errors
    ///
    /// Returns [`CellError::StorageClass`] when `cell` holds another storage
    /// class and [`CellError::OutOfRange`] when an integer does not fit.
    fn from_cell(cell: &Cell) -> Result<Self, CellError>;
}

fn storage_class_error(expected: &'static str, cell: &Cell) -> CellError {
    CellError::StorageClass { expected, found: cell.storage_class() }
}

impl FromCell for i64 {
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Integer(value) => Ok(*value),
            other => Err(storage_class_error("i64", other)),
        }
    }
}

impl FromCell for i32 {
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Integer(value) => {
                Self::try_from(*value)
                    .map_err(|_| CellError::OutOfRange { expected: "i32", value: *value })
            }
            other => Err(storage_class_error("i32", other)),
        }
    }
}

impl FromCell for bool {
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Integer(value) => Ok(*value != 0),
            other => Err(storage_class_error("bool", other)),
        }
    }
}

impl FromCell for f64 {
    #[expect(clippy::cast_precision_loss, reason = "SQLite widens INTEGER to REAL the same way")]
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Real(value) => Ok(*value),
            Cell::Integer(value) => Ok(*value as Self),
            other => Err(storage_class_error("f64", other)),
        }
    }
}

impl FromCell for String {
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Text(value) => Ok(value.clone()),
            other => Err(storage_class_error("String", other)),
        }
    }
}

impl FromCell for Vec<u8> {
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Blob(value) => Ok(value.clone()),
            other => Err(storage_class_error("Vec<u8>", other)),
        }
    }
}

impl<T: FromCell> FromCell for Option<T> {
    fn from_cell(cell: &Cell) -> Result<Self, CellError> {
        match cell {
            Cell::Null => Ok(None),
            other => T::from_cell(other).map(Some),
        }
    }
}

/// One result row, its cells in column order.
#[derive(Debug)]
pub struct Row(DynamicRow<NamedField<Cell>>);

impl Row {
    /// The cell at `index`.
    ///
    /// # Panics
    ///
    /// Panics when the row has fewer columns.
    pub fn cell(&self, index: usize) -> &Cell {
        &self.0[index].value
    }

    /// Reads the cell at `index` as `T`.
    ///
    /// # Errors
    ///
    /// Returns a [`CellError`] when the column is missing or holds another
    /// storage class.
    pub fn try_get<T: FromCell>(&self, index: usize) -> Result<T, CellError> {
        let field = self.0.get(index).ok_or_else(|| CellError::MissingColumn(index.to_string()))?;
        T::from_cell(&field.value)
    }

    /// Reads the cell at `index` as `T`.
    ///
    /// # Panics
    ///
    /// Panics when the column is missing or holds another storage class.
    pub fn get<T: FromCell>(&self, index: usize) -> T {
        self.try_get(index).unwrap_or_else(|error| panic!("column {index}: {error}"))
    }

    /// The column names in order.
    pub fn column_names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|field| field.name.as_str())
    }
}

/// A positional parameter bound to `?`, `?N` or `:name` in SQL text.
#[derive(Debug, PartialEq)]
pub enum Param {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<i64> for Param {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<i32> for Param {
    fn from(value: i32) -> Self {
        Self::Integer(value.into())
    }
}

impl From<bool> for Param {
    fn from(value: bool) -> Self {
        Self::Integer(value.into())
    }
}

impl From<f64> for Param {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl From<&str> for Param {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for Param {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&[u8]> for Param {
    fn from(value: &[u8]) -> Self {
        Self::Blob(value.to_vec())
    }
}

impl<const N: usize> From<&[u8; N]> for Param {
    fn from(value: &[u8; N]) -> Self {
        Self::Blob(value.to_vec())
    }
}

impl From<Vec<u8>> for Param {
    fn from(value: Vec<u8>) -> Self {
        Self::Blob(value)
    }
}

impl<T> From<Option<T>> for Param
where
    Self: From<T>,
{
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Self::from)
    }
}

/// Builds a `[Param; N]` from values convertible into [`Param`].
#[macro_export]
macro_rules! params {
    () => { [] as [$crate::helpers::raw_query::Param; 0] };
    ($($value:expr),+ $(,)?) => { [$($crate::helpers::raw_query::Param::from($value)),+] };
}

fn bound(
    sql: &str,
    params: impl IntoIterator<Item = Param>,
) -> BoxedSqlQuery<'static, Sqlite, SqlQuery> {
    params.into_iter().fold(diesel::sql_query(sql).into_boxed::<Sqlite>(), |query, param| {
        match param {
            Param::Null => query.bind::<Nullable<Text>, _>(None::<String>),
            Param::Integer(value) => query.bind::<BigInt, _>(value),
            Param::Real(value) => query.bind::<Double, _>(value),
            Param::Text(value) => query.bind::<Text, _>(value),
            Param::Blob(value) => query.bind::<Binary, _>(value),
        }
    })
}

/// Runs `sql` with `params` and returns the number of rows it changed.
///
/// # Errors
///
/// Returns the error SQLite raises.
pub fn execute(
    connection: &mut SqliteConnection,
    sql: &str,
    params: impl IntoIterator<Item = Param>,
) -> QueryResult<usize> {
    bound(sql, params).execute(connection)
}

/// Runs `sql` with `params` and returns every row.
///
/// # Errors
///
/// Returns the error SQLite raises.
pub fn query(
    connection: &mut SqliteConnection,
    sql: &str,
    params: impl IntoIterator<Item = Param>,
) -> QueryResult<Vec<Row>> {
    Ok(bound(sql, params)
        .load::<DynamicRow<NamedField<Cell>>>(connection)?
        .into_iter()
        .map(Row)
        .collect())
}

/// Runs `sql` with `params` and returns its first row.
///
/// # Errors
///
/// Returns the error SQLite raises, or [`Error::NotFound`] for no row.
pub fn query_row(
    connection: &mut SqliteConnection,
    sql: &str,
    params: impl IntoIterator<Item = Param>,
) -> QueryResult<Row> {
    query(connection, sql, params)?.into_iter().next().ok_or(Error::NotFound)
}

/// Runs `sql` with `params` and reads the first column of its first row as
/// `T`.
///
/// # Errors
///
/// Returns the error SQLite raises, [`Error::NotFound`] for no row, or a
/// [`Error::DeserializationError`] wrapping a [`CellError`].
pub fn query_value<T: FromCell>(
    connection: &mut SqliteConnection,
    sql: &str,
    params: impl IntoIterator<Item = Param>,
) -> QueryResult<T> {
    query_row(connection, sql, params)?
        .try_get(0)
        .map_err(|error| Error::DeserializationError(Box::new(error)))
}
