//! The helpers a replica runs as table-valued functions.

use alloc::{string::String, vec::Vec};

/// A helper the replica runs as a table-valued function, as PostgreSQL calls
/// it instead of inlining its body.
///
/// A call site reads it as `name(arguments)` in a `FROM` list, binding each
/// argument to the parameter `?k` of `body` at the same position, and reads
/// its rows under `columns`. The body runs as a statement of its own, so its
/// relations open no cursor in the program of the statement calling it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperFunction<S> {
    /// The name a call site reads the function by.
    pub name: String,
    /// The parameters, which a call site passes as arguments in this order.
    pub parameters: Vec<String>,
    /// The columns of each row the function answers.
    pub columns: Vec<String>,
    /// The query answering a call, reading each argument as `?k`.
    pub body: S,
}

#[cfg(feature = "diesel")]
impl<S: core::fmt::Display> HelperFunction<S> {
    /// Registers the function on `connection` as a table-valued function
    /// running its body as a statement of its own on that connection, with
    /// each argument bound to its parameter as SQLite passed it.
    ///
    /// # Errors
    ///
    /// The refusal when the function cannot be declared, such as a parameter
    /// named like a column under SQLite's case-insensitive comparison.
    pub fn register(
        &self,
        connection: &mut diesel::sqlite::SqliteConnection,
    ) -> diesel::QueryResult<()> {
        use alloc::string::ToString;

        use diesel::{
            RunQueryDsl,
            result::Error,
            sqlite::{
                OwnedSqliteBindValue, Sqlite, SqliteBindValue, SqliteFunctionBehavior,
                SqliteTableFunction,
            },
        };
        use diesel_dynamic_schema::dynamic_value::DynamicRow;

        let builder = self
            .columns
            .iter()
            .fold(SqliteTableFunction::builder(self.name.as_str()), |builder, column| {
                builder.column(column.as_str())
            });
        let body = self.body.to_string();
        let function = self
            .parameters
            .iter()
            .fold(builder, |builder, parameter| builder.parameter(parameter.as_str()))
            .behavior(SqliteFunctionBehavior::INNOCUOUS)
            .implementation(move |connection, arguments, rows| {
                let arguments = DynamicRow::<OwnedSqliteBindValue>::from_row(arguments)
                    .map_err(Error::DeserializationError)?;
                // The body is translated SQL text, which no typed query can
                // stand for.
                let query = arguments.iter().fold(
                    diesel::sql_query(body.as_str()).into_boxed::<Sqlite>(),
                    |query, argument| argument.bind_to(query),
                );
                for row in query.load::<DynamicRow<OwnedSqliteBindValue>>(connection)? {
                    rows.push(row.into_iter().map(SqliteBindValue::from))?;
                }
                Ok(())
            })
            .build()?;
        connection.register_table_function(&function)
    }
}
