//! The `jsonb` functions and collation a connection registers.

use diesel::{
    QueryResult,
    serialize::{IsNull, Output, ToSql},
    sql_types::{Nullable, Text},
    sqlite::{Sqlite, SqliteConnection, SqliteFunctionBehavior},
};
use pg2sqlite_runtime::JsonbFunctions;
use sql_values::postgres::JsonbError;

use crate::Register;

/// What a registered function answers for one argument.
#[derive(Debug)]
struct Answer(Result<Option<String>, JsonbError>);

impl ToSql<Nullable<Text>, Sqlite> for Answer {
    fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, Sqlite>) -> diesel::serialize::Result {
        match &self.0 {
            Ok(Some(text)) => <String as ToSql<Text, Sqlite>>::to_sql(text, out),
            Ok(None) => Ok(IsNull::Yes),
            Err(error) => Err(Box::new(*error)),
        }
    }
}

impl Register for JsonbFunctions {
    /// Registers [`canonical`](JsonbFunctions::canonical) and
    /// [`text`](JsonbFunctions::text) as deterministic functions answering
    /// [`canonical_text`](JsonbFunctions::canonical_text) and
    /// [`extracted_text`](JsonbFunctions::extracted_text), and
    /// [`collation`](JsonbFunctions::collation) ordering as
    /// [`compare`](JsonbFunctions::compare) does, on `connection`.
    ///
    /// # Errors
    ///
    /// The error SQLite answers when it refuses any registration.
    ///
    /// # Example
    /// ```
    /// use diesel::{
    ///     prelude::*,
    ///     sql_types::{Nullable, Text},
    ///     sqlite::SqliteConnection,
    /// };
    /// use pg2sqlite_diesel::Register;
    /// use pg2sqlite_runtime::JsonbFunctions;
    ///
    /// #[declare_sql_function]
    /// extern "SQL" {
    ///     fn pg_jsonb(text: Nullable<Text>) -> Nullable<Text>;
    ///     fn pg_jsonb_text(json: Nullable<Text>) -> Nullable<Text>;
    /// }
    ///
    /// let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    /// JsonbFunctions::new("pg_jsonb", "pg_jsonb_text", "pg_jsonb")
    ///     .register(&mut connection)
    ///     .expect("register the jsonb functions and collation");
    /// let canonical: Option<String> = diesel::select(pg_jsonb(Some(r#"{"bb":1,"a":2,"a":3}"#)))
    ///     .get_result(&mut connection)
    ///     .expect("canonicalise");
    /// assert_eq!(canonical.as_deref(), Some(r#"{"a": 3, "bb": 1}"#));
    /// let extracted: Option<String> =
    ///     diesel::select(pg_jsonb_text(Some("true"))).get_result(&mut connection).expect("extract");
    /// assert_eq!(extracted.as_deref(), Some("true"));
    /// ```
    fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
        let behavior = SqliteFunctionBehavior::DETERMINISTIC | SqliteFunctionBehavior::INNOCUOUS;
        connection.register_sql_function::<(Nullable<Text>,), Nullable<Text>, _, _, _>(
            &self.canonical,
            behavior,
            |(text,): (Option<String>,)| {
                Answer(text.as_deref().map(JsonbFunctions::canonical_text).transpose())
            },
        )?;
        connection.register_sql_function::<(Nullable<Text>,), Nullable<Text>, _, _, _>(
            &self.text,
            behavior,
            |(json,): (Option<String>,)| {
                Answer(
                    json.as_deref()
                        .map(JsonbFunctions::extracted_text)
                        .transpose()
                        .map(Option::flatten),
                )
            },
        )?;
        // diesel 2.x hands a collation SQLite's right operand first.
        connection
            .register_collation(&self.collation, |right, left| JsonbFunctions::compare(left, right))
    }
}
