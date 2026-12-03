//! The function matching a regular expression as the server does.

use alloc::string::String;

use sql_values::postgres::{PgRegex, RegexError};

/// The SQLite function the replica registers to answer `text ~ pattern` as
/// PostgreSQL 18 does without flags, which pg2sqlite's
/// `Pg2SqliteOptions::with_regex_functions` names to the translation.
///
/// `matches(text, pattern)` answers NULL where either is NULL, and raises the
/// [`RegexError`] of a pattern outside the subset `PgRegex` compiles, which
/// the translation refuses before it writes the call. It is deterministic.
/// With the `diesel` feature, `RegexFunctions::register` adds it to a diesel
/// `SqliteConnection`, native or WebAssembly.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct RegexFunctions {
    /// The function answering whether a text matches a pattern.
    pub matches: String,
}

impl RegexFunctions {
    /// Names the matching function `matches`.
    #[must_use]
    pub fn new(matches: impl Into<String>) -> Self {
        Self { matches: matches.into() }
    }

    /// Matches `text` against a PostgreSQL regex without flags.
    ///
    /// # Errors
    /// Returns the first unsupported or invalid pattern construct.
    ///
    /// ```
    /// use pg2sqlite_runtime::RegexFunctions;
    /// assert_eq!(RegexFunctions::is_match("a\nb", "^a.b$"), Ok(true));
    /// ```
    pub fn is_match(text: &str, pattern: &str) -> Result<bool, RegexError> {
        PgRegex::new(pattern).map(|regex| regex.is_match(text))
    }
}

#[cfg(feature = "diesel")]
mod registration {
    use alloc::{boxed::Box, string::String};

    use diesel::{
        QueryResult,
        serialize::{IsNull, Output, ToSql},
        sql_types::{Bool, Nullable, Text},
        sqlite::{Sqlite, SqliteConnection, SqliteFunctionBehavior},
    };
    use sql_values::postgres::{PgRegex, RegexError};

    use super::RegexFunctions;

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

    impl RegexFunctions {
        /// Registers a deterministic, innocuous matcher that preserves `NULL`
        /// arguments.
        ///
        /// # Errors
        /// Returns SQLite's error when registration fails.
        pub fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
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
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::RegexFunctions;

    #[test]
    fn regex_matches_without_newline_flags() {
        assert_eq!(RegexFunctions::is_match("a\nb", "^a.b$"), Ok(true));
        assert_eq!(RegexFunctions::is_match("Äé", "^Äé$"), Ok(true));
        assert_eq!(RegexFunctions::is_match("", "^a+$"), Ok(false));
        assert!(RegexFunctions::is_match("1", r"\d").is_err());
        assert!(RegexFunctions::is_match("a", "(?=a)").is_err());
    }

    #[cfg(feature = "diesel")]
    #[test]
    fn regex_registered_function_preserves_nulls_and_pattern_changes() {
        use diesel::{
            prelude::*,
            sql_types::{Nullable, Text},
            sqlite::SqliteConnection,
        };

        #[declare_sql_function]
        extern "SQL" {
            fn pg_regex_match(
                text: Nullable<Text>,
                pattern: Nullable<Text>,
            ) -> Nullable<diesel::sql_types::Bool>;
        }

        let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
        RegexFunctions::new("pg_regex_match").register(&mut connection).expect("register regex");
        for (text, pattern, expected) in [
            (None, Some("^a$"), None),
            (Some("a"), None, None),
            (None, None, None),
            (Some("a"), Some("^a$"), Some(true)),
            (Some("b"), Some("^a$"), Some(false)),
            (Some("b"), Some("^b$"), Some(true)),
            (Some("a"), Some("^a$"), Some(true)),
        ] {
            let answer: Option<bool> = diesel::select(pg_regex_match(text, pattern))
                .get_result(&mut connection)
                .expect("match regex");
            assert_eq!(answer, expected);
        }
        let error = diesel::select(pg_regex_match(Some("1"), Some(r"\d")))
            .get_result::<Option<bool>>(&mut connection)
            .expect_err("unsupported regex");
        assert!(error.to_string().contains(
            &RegexFunctions::is_match("1", r"\d").expect_err("unsupported regex").to_string()
        ));
    }
}
