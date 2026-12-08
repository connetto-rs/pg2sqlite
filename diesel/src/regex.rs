//! The regular expression matcher a connection registers.

use diesel::{
    QueryResult,
    serialize::{IsNull, Output, ToSql},
    sql_types::{Bool, Nullable, Text},
    sqlite::{Sqlite, SqliteConnection, SqliteFunctionBehavior},
};
use pg2sqlite_runtime::RegexFunctions;
use sql_values::postgres::{PgRegex, RegexError};

use crate::Register;

/// What the registered matcher answers for one call.
#[derive(Debug)]
struct Answer(Result<Option<bool>, RegexError>);

impl ToSql<Nullable<Bool>, Sqlite> for Answer {
    fn to_sql<'borrow>(
        &'borrow self,
        output: &mut Output<'borrow, '_, Sqlite>,
    ) -> diesel::serialize::Result {
        match &self.0 {
            Ok(Some(matched)) => <bool as ToSql<Bool, Sqlite>>::to_sql(matched, output),
            Ok(None) => Ok(IsNull::Yes),
            Err(error) => Err(Box::new(*error)),
        }
    }
}

impl Register for RegexFunctions {
    /// Registers [`matches`](RegexFunctions::matches) as a deterministic,
    /// innocuous matcher answering `NULL` where either argument is `NULL`,
    /// on `connection`.
    ///
    /// # Errors
    ///
    /// The error SQLite answers when it refuses the registration.
    ///
    /// # Example
    /// ```
    /// use diesel::{
    ///     prelude::*,
    ///     sql_types::{Bool, Nullable, Text},
    ///     sqlite::SqliteConnection,
    /// };
    /// use pg2sqlite_diesel::Register;
    /// use pg2sqlite_runtime::RegexFunctions;
    ///
    /// #[declare_sql_function]
    /// extern "SQL" {
    ///     fn pg_regex_match(text: Nullable<Text>, pattern: Nullable<Text>) -> Nullable<Bool>;
    /// }
    ///
    /// let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    /// RegexFunctions::new("pg_regex_match").register(&mut connection).expect("register regex");
    /// let matched: Option<bool> = diesel::select(pg_regex_match(Some("a\nb"), Some("^a.b$")))
    ///     .get_result(&mut connection)
    ///     .expect("match");
    /// assert_eq!(matched, Some(true));
    /// ```
    fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
        let mut cached: Option<(String, Result<PgRegex, RegexError>)> = None;
        connection
            .register_sql_function::<(Nullable<Text>, Nullable<Text>), Nullable<Bool>, _, _, _>(
                &self.matches,
                SqliteFunctionBehavior::DETERMINISTIC | SqliteFunctionBehavior::INNOCUOUS,
                move |(text, pattern): (Option<String>, Option<String>)| {
                    let (Some(text), Some(pattern)) = (text, pattern) else {
                        return Answer(Ok(None));
                    };
                    let compiled = match &mut cached {
                        Some((previous, compiled)) if *previous == pattern => compiled,
                        slot => {
                            let compiled = PgRegex::new(&pattern);
                            &mut slot.insert((pattern, compiled)).1
                        }
                    };
                    Answer(match compiled {
                        Ok(regex) => Ok(Some(regex.is_match(&text))),
                        Err(error) => Err(*error),
                    })
                },
            )
    }
}
