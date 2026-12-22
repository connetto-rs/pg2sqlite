use alloc::boxed::Box;
use core::fmt::Debug;

use diesel::{
    serialize::{IsNull, Output, ToSql},
    sql_types::{Nullable, SingleValue, SqlType},
    sqlite::Sqlite,
};

/// What a registered function answers for one call: a value, `NULL`, or the
/// error SQLite raises.
#[derive(Debug)]
pub(crate) struct Answer<Value, Failure>(pub(crate) Result<Option<Value>, Failure>);

impl<Value, Failure, Type> ToSql<Nullable<Type>, Sqlite> for Answer<Value, Failure>
where
    Value: ToSql<Type, Sqlite> + Debug,
    Failure: core::error::Error + Copy + Send + Sync + 'static,
    Type: SqlType + SingleValue,
{
    fn to_sql<'borrow>(
        &'borrow self,
        output: &mut Output<'borrow, '_, Sqlite>,
    ) -> diesel::serialize::Result {
        match &self.0 {
            Ok(Some(value)) => value.to_sql(output),
            Ok(None) => Ok(IsNull::Yes),
            Err(error) => Err(Box::new(*error)),
        }
    }
}
