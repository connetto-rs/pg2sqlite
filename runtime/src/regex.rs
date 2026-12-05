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
/// pg2sqlite-diesel's `Register` adds it to a diesel `SqliteConnection`,
/// native or WebAssembly.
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

#[cfg(test)]
mod tests {
    use super::RegexFunctions;

    #[test]
    fn regex_matches_without_newline_flags() {
        assert_eq!(RegexFunctions::is_match("a\nb", "^a.b$"), Ok(true));
        assert_eq!(RegexFunctions::is_match("Äé", "^Äé$"), Ok(true));
        assert_eq!(RegexFunctions::is_match("", "^a+$"), Ok(false));
        assert!(RegexFunctions::is_match("1", r"\d").is_err());
        assert!(RegexFunctions::is_match("a", "(?=a)").is_err());
    }
}
