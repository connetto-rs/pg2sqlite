//! PostgreSQL character assignment coercion.

use alloc::{borrow::Cow, string::String};

/// A character assignment PostgreSQL refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CharacterError {
    /// A nonspace character exceeds the declared width.
    #[error("value too long for type character({length})")]
    Overflow {
        /// The declared character width.
        length: u64,
    },
    /// The declared width is outside PostgreSQL's limits.
    #[error("invalid length for type character")]
    InvalidLength,
}

impl CharacterError {
    /// The PostgreSQL SQLSTATE of this refusal.
    #[must_use]
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::Overflow { .. } => "22001",
            Self::InvalidLength => "22023",
        }
    }
}

/// The SQLite function applying PostgreSQL character assignment coercion.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct CharacterFunctions {
    /// The function accepting nullable text and a character width.
    pub assign: String,
}

impl CharacterFunctions {
    /// Names the character assignment function.
    #[must_use]
    pub fn new(assign: impl Into<String>) -> Self {
        Self { assign: assign.into() }
    }

    /// Pads text to its declared character width, discarding only excess
    /// spaces.
    ///
    /// # Errors
    ///
    /// Refuses an invalid width or a nonspace character beyond that width.
    pub fn normalize(text: &str, length: u64) -> Result<Cow<'_, str>, CharacterError> {
        if !(1..=10_485_760).contains(&length) {
            return Err(CharacterError::InvalidLength);
        }
        let length_usize = usize::try_from(length).map_err(|_| CharacterError::InvalidLength)?;
        let mut characters = 0;
        for (offset, _) in text.char_indices() {
            if characters == length_usize {
                if text.as_bytes()[offset..].iter().any(|byte| *byte != b' ') {
                    return Err(CharacterError::Overflow { length });
                }
                return Ok(Cow::Borrowed(&text[..offset]));
            }
            characters += 1;
        }
        if characters == length_usize {
            return Ok(Cow::Borrowed(text));
        }
        let padding = length_usize - characters;
        let mut padded = String::with_capacity(text.len() + padding);
        padded.push_str(text);
        padded.extend(core::iter::repeat_n(' ', padding));
        Ok(Cow::Owned(padded))
    }
}

#[cfg(feature = "diesel")]
mod registration {
    use alloc::{borrow::Cow, boxed::Box, string::String};

    use diesel::{
        QueryResult,
        serialize::{IsNull, Output, ToSql},
        sql_types::{BigInt, Nullable, Text},
        sqlite::{Sqlite, SqliteConnection, SqliteFunctionBehavior},
    };

    use super::{CharacterError, CharacterFunctions};

    #[derive(Debug)]
    struct Answer(Result<Option<String>, CharacterError>);

    impl ToSql<Nullable<Text>, Sqlite> for Answer {
        fn to_sql<'borrow>(
            &'borrow self,
            output: &mut Output<'borrow, '_, Sqlite>,
        ) -> diesel::serialize::Result {
            match &self.0 {
                Ok(Some(text)) => <String as ToSql<Text, Sqlite>>::to_sql(text, output),
                Ok(None) => Ok(IsNull::Yes),
                Err(error) => Err(Box::new(*error)),
            }
        }
    }

    impl CharacterFunctions {
        /// Registers deterministic character assignment coercion on the
        /// connection.
        ///
        /// # Errors
        ///
        /// Returns SQLite's error when registration fails.
        pub fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
            connection.register_sql_function::<(Nullable<Text>, BigInt), Nullable<Text>, _, _, _>(
                &self.assign,
                SqliteFunctionBehavior::DETERMINISTIC | SqliteFunctionBehavior::INNOCUOUS,
                |(text, length): (Option<String>, i64)| {
                    let Some(mut text) = text else { return Answer(Ok(None)) };
                    let Ok(length) = u64::try_from(length) else {
                        return Answer(Err(CharacterError::InvalidLength));
                    };
                    let normalized = match Self::normalize(&text, length) {
                        Ok(Cow::Borrowed(normalized)) => {
                            let retained = normalized.len();
                            text.truncate(retained);
                            Ok(Some(text))
                        }
                        Ok(Cow::Owned(normalized)) => Ok(Some(normalized)),
                        Err(error) => Err(error),
                    };
                    Answer(normalized)
                },
            )
        }
    }
}
