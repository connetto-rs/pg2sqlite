//! The helpers a connection runs as table-valued functions.

use core::fmt::Display;

use diesel::{
    QueryResult, RunQueryDsl,
    sqlite::{Sqlite, SqliteConnection, SqliteFunctionBehavior},
};
use diesel_dynamic_schema::dynamic_value::{Any, DynamicRow, SqliteAnyValue};
use pg2sqlite_runtime::HelperFunction;

use crate::Register;

impl<S: Display> Register for HelperFunction<S> {
    /// Registers the function on `connection` as a table-valued function
    /// running its body as a statement of its own on that connection, with
    /// each argument bound to its parameter as SQLite passed it.
    ///
    /// # Errors
    ///
    /// The error SQLite answers when it refuses the registration.
    fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
        let function = diesel_dynamic_schema::table(self.name.clone());
        let columns = |names: &[String]| -> Vec<_> {
            names.iter().map(|name| function.column::<Any, _>(name.clone())).collect()
        };
        let body = self.body.to_string();
        connection.register_table_valued_function(
            columns(&self.columns),
            columns(&self.parameters),
            SqliteFunctionBehavior::INNOCUOUS,
            // The body is translated SQL text, which no typed query can stand
            // for.
            move |connection, arguments: DynamicRow<SqliteAnyValue>| {
                arguments
                    .iter()
                    .fold(
                        diesel::sql_query(body.as_str()).into_boxed::<Sqlite>(),
                        |query, argument| argument.bind_to(query),
                    )
                    .load::<DynamicRow<SqliteAnyValue>>(connection)
            },
        )
    }
}
