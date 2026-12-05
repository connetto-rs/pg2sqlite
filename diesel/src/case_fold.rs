//! The case folds a connection registers.

use diesel::{
    QueryResult,
    sql_types::{Nullable, Text},
    sqlite::{SqliteConnection, SqliteFunctionBehavior},
};
use pg2sqlite_runtime::CaseFoldFunctions;

use crate::Register;

impl Register for CaseFoldFunctions {
    /// Registers [`lower`](CaseFoldFunctions::lower) and
    /// [`upper`](CaseFoldFunctions::upper) as deterministic functions
    /// answering NULL for NULL and
    /// [`lowercase`](CaseFoldFunctions::lowercase) and
    /// [`uppercase`](CaseFoldFunctions::uppercase) for every other text, on
    /// `connection`.
    ///
    /// They fold as a server under a glibc UTF-8 `LC_CTYPE` with the libc
    /// provider does. A replica of a server whose `LC_CTYPE` is `C` names
    /// SQLite's own `lower` and `upper` and registers nothing, since this
    /// would replace them with the Unicode fold.
    ///
    /// # Errors
    ///
    /// The error SQLite answers when it refuses either registration.
    ///
    /// # Example
    /// ```
    /// use diesel::{
    ///     prelude::*,
    ///     sql_types::{Nullable, Text},
    ///     sqlite::SqliteConnection,
    /// };
    /// use pg2sqlite_diesel::Register;
    /// use pg2sqlite_runtime::CaseFoldFunctions;
    ///
    /// #[declare_sql_function]
    /// extern "SQL" {
    ///     fn pg_lower(text: Nullable<Text>) -> Nullable<Text>;
    ///     fn pg_upper(text: Nullable<Text>) -> Nullable<Text>;
    /// }
    ///
    /// let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    /// CaseFoldFunctions::new("pg_lower", "pg_upper")
    ///     .register(&mut connection)
    ///     .expect("register the case folds");
    /// let lowered: Option<String> =
    ///     diesel::select(pg_lower(Some("İSTANBUL"))).get_result(&mut connection).expect("lower");
    /// assert_eq!(lowered.as_deref(), Some("istanbul"));
    /// let uppered: Option<String> =
    ///     diesel::select(pg_upper(Some("straße"))).get_result(&mut connection).expect("upper");
    /// assert_eq!(uppered.as_deref(), Some("STRAßE"));
    /// let null: Option<String> =
    ///     diesel::select(pg_upper(None::<String>)).get_result(&mut connection).expect("NULL");
    /// assert_eq!(null, None);
    /// ```
    fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
        let behavior = SqliteFunctionBehavior::DETERMINISTIC | SqliteFunctionBehavior::INNOCUOUS;
        connection.register_sql_function::<(Nullable<Text>,), Nullable<Text>, _, _, _>(
            &self.lower,
            behavior,
            |(text,): (Option<String>,)| text.as_deref().map(CaseFoldFunctions::lowercase),
        )?;
        connection.register_sql_function::<(Nullable<Text>,), Nullable<Text>, _, _, _>(
            &self.upper,
            behavior,
            |(text,): (Option<String>,)| text.as_deref().map(CaseFoldFunctions::uppercase),
        )
    }
}
