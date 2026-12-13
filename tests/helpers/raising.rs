//! The answer of a diesel-registered SQL function that can raise an error.

use diesel::{
    serialize::{self, Output, ToSql},
    sql_types::HasSqlType,
    sqlite::Sqlite,
};

/// The error a test SQL function raises.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{0}")]
pub struct Raised(pub String);

/// The value a SQL function returns, or the error it raises in the statement
/// calling it.
#[derive(Debug)]
pub struct Raising<T>(pub Result<T, Raised>);

impl<T, SqlType> ToSql<SqlType, Sqlite> for Raising<T>
where
    T: ToSql<SqlType, Sqlite>,
    Sqlite: HasSqlType<SqlType>,
{
    fn to_sql<'buffer>(&'buffer self, out: &mut Output<'buffer, '_, Sqlite>) -> serialize::Result {
        match &self.0 {
            Ok(value) => value.to_sql(out),
            Err(raised) => Err(Box::new(raised.clone())),
        }
    }
}
