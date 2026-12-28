//! The PostgreSQL text search configurations an FTS5 tokenizer stands for.

use sql_traits::traits::DatabaseLike;
use sqlparser::ast::{DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments};

use crate::impls::{
    function_helpers::single_quoted_literal, object_name::last_ident_value_or_display,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The setting naming the configuration of a call that names none.
const DEFAULT_SETTING: &str = "default_text_search_config";

/// The word behind the text of every column in an FTS5 table of several, which
/// lets a search find the last words of one. `unicode61` reads a private use
/// character as a word, and [`super::tsquery`] reads none in a search.
pub(crate) const COLUMN_END: char = '\u{E000}';

/// Whether an FTS5 table over `columns` holds [`COLUMN_END`].
pub(crate) const fn marks_column_ends(columns: &[String]) -> bool {
    columns.len() > 1
}

/// The words, sorted, PostgreSQL's `english` configuration leaves out.
const ENGLISH_STOP_WORDS: [&str; 127] = [
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "did",
    "do",
    "does",
    "doing",
    "don",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "s",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "t",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

/// How a full-text search reads words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Configuration {
    /// `simple`, which only lowercases words.
    Simple,
    /// `english`, which stems words and leaves out stop words.
    English,
}

impl Configuration {
    /// The configuration `function`, a call taking an optional configuration
    /// ahead of its text, reads its text in.
    ///
    /// # Errors
    ///
    /// Returns why no FTS5 tokenizer stands for the configuration.
    pub(crate) fn of<DB: DatabaseLike>(function: &Function, schema: &DB) -> Result<Self, String> {
        let FunctionArguments::List(arguments) = &function.args else {
            return Err(format!("{function} names no text."));
        };
        let [FunctionArg::Unnamed(FunctionArgExpr::Expr(configuration)), _] =
            arguments.args.as_slice()
        else {
            return Self::default_of(function, schema);
        };
        literal_configuration(configuration).and_then(Self::named).ok_or_else(|| {
            format!(
                "{function} reads its text in the configuration {configuration}. FTS5 can stand \
                 for 'simple' and 'english' alone."
            )
        })
    }

    fn default_of<DB: DatabaseLike>(function: &Function, schema: &DB) -> Result<Self, String> {
        if schema
            .role_settings()
            .any(|setting| setting.name().eq_ignore_ascii_case(DEFAULT_SETTING))
        {
            return Err(format!(
                "{function} names no configuration, and a role sets {DEFAULT_SETTING}. Name the \
                 configuration in the call."
            ));
        }
        Ok(Self::English)
    }

    /// The configuration `text` names, spelled as `regconfig` reads it.
    fn named(text: &str) -> Option<Self> {
        let name = match text.split_once('.') {
            Some((schema, name)) => (folded(schema) == "pg_catalog").then_some(name)?,
            None => text,
        };
        match folded(name).as_str() {
            "simple" => Some(Self::Simple),
            "english" => Some(Self::English),
            _ => None,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::English => "english",
        }
    }

    /// The FTS5 tokenizer splitting text into the words of the configuration.
    pub(crate) const fn tokenizer(self) -> &'static str {
        match self {
            Self::Simple => "unicode61 remove_diacritics 0",
            Self::English => "porter unicode61 remove_diacritics 0",
        }
    }

    /// Whether the configuration leaves `word` out.
    pub(crate) fn leaves_out(self, word: &str) -> bool {
        self == Self::English
            && ENGLISH_STOP_WORDS.binary_search(&word.to_lowercase().as_str()).is_ok()
    }

    /// Whether the configuration leaves out a word starting with `prefix`.
    pub(crate) fn leaves_out_a_word_from(self, prefix: &str) -> bool {
        let prefix = prefix.to_lowercase();
        self == Self::English && ENGLISH_STOP_WORDS.iter().any(|word| word.starts_with(&*prefix))
    }
}

/// The text of `configuration`, a literal bare or cast to `regconfig` as a
/// server's catalog spells it.
pub(crate) fn literal_configuration(configuration: &Expr) -> Option<&str> {
    match configuration {
        Expr::Cast { expr, data_type: DataType::Custom(name, modifiers), .. }
            if modifiers.is_empty()
                && last_ident_value_or_display(name).eq_ignore_ascii_case("regconfig") =>
        {
            single_quoted_literal(expr)
        }
        _ => single_quoted_literal(configuration),
    }
}

/// `part` of a name, lowercased unless quoted.
fn folded(part: &str) -> String {
    part.strip_prefix('"')
        .and_then(|part| part.strip_suffix('"'))
        .map_or_else(|| part.to_ascii_lowercase(), ToOwned::to_owned)
}
