//! The text of a PostgreSQL full-text search, read as PostgreSQL reads it and
//! written as an FTS5 query.

use core::mem;

use super::text_search::Configuration;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

const MAX_PHRASES: usize = 256;

/// The function reading the text of a search.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reader {
    /// `to_tsquery`, whose text holds operators.
    Operators,
    /// `plainto_tsquery`, which finds every word.
    Words,
    /// `phraseto_tsquery`, which finds the words in a row.
    Phrase,
}

/// Why a search has no FTS5 query.
#[derive(Debug, thiserror::Error)]
pub(super) enum SearchError {
    #[error("PostgreSQL answers `syntax error in tsquery: \"{0}\"`")]
    Syntax(String),
    #[error("PostgreSQL answers `no operand in tsquery: \"{0}\"`")]
    NoOperand(String),
    #[error("PostgreSQL answers `there is no escaped character: \"{0}\"`")]
    NoEscapedCharacter(String),
    #[error(
        "PostgreSQL answers `distance in phrase operator must be an integer value between zero \
         and 16384 inclusive`"
    )]
    Distance,
    #[error("FTS5 finds words next to each other alone, so <{0}> has no counterpart")]
    Gap(usize),
    #[error("FTS5 takes a prefix only as the last word of a phrase")]
    PrefixInsidePhrase,
    #[error(
        "FTS5 takes only words inside a phrase, so an operand of <-> cannot hold &, ! or an empty \
         text"
    )]
    NotAPhrase,
    #[error("the | inside a phrase stands for more than {MAX_PHRASES} phrases")]
    TooManyPhrases,
}

/// The rows a search finds.
pub(super) struct Search {
    /// The FTS5 query, `None` when it would match no row.
    pub(super) query: Option<String>,
    /// Whether the search finds the rows `query` does not match.
    pub(super) negated: bool,
    /// A word PostgreSQL keeps whole and FTS5 splits, as `quick-fox`.
    pub(super) split_word: Option<String>,
    /// A prefix some stop word starts with, as `th:*`.
    pub(super) stop_prefix: Option<String>,
    /// Whether the search looks for words in a row.
    pub(super) has_phrase: bool,
}

/// Words FTS5 finds in a row.
#[derive(Clone)]
struct Phrase {
    words: Vec<String>,
    /// Whether the last word is a prefix.
    prefix: bool,
    /// The stop words left out ahead of it.
    before: usize,
    /// The stop words left out behind it.
    after: usize,
}

impl Phrase {
    fn query(&self) -> Query {
        let words = self.words.join(" ");
        let bare = words.chars().all(|character| character.is_ascii_alphanumeric())
            && !matches!(words.as_str(), "AND" | "OR" | "NOT" | "NEAR");
        let mut text = if bare { words } else { format!("\"{words}\"") };
        if self.prefix {
            text.push('*');
        }
        Query { text, shape: Shape::Phrases }
    }
}

/// How the outermost level of an FTS5 query is joined.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Phrases side by side, which FTS5 joins before any operator.
    Phrases,
    And,
    Or,
    Not,
}

struct Query {
    text: String,
    shape: Shape,
}

impl Query {
    /// The query as an operand of `shape`.
    fn operand(self, shape: Shape) -> String {
        let associates = self.shape == shape && shape != Shape::Not;
        if self.shape == Shape::Phrases || associates {
            self.text
        } else {
            format!("({})", self.text)
        }
    }

    fn join(self, shape: Shape, other: Self) -> Self {
        let (shape, operator) = match shape {
            Shape::And if self.shape == Shape::Phrases && other.shape == Shape::Phrases => {
                (Shape::Phrases, " ")
            }
            Shape::And | Shape::Phrases => (Shape::And, " AND "),
            Shape::Or => (Shape::Or, " OR "),
            Shape::Not => (Shape::Not, " NOT "),
        };
        let mut text = self.operand(shape);
        text.push_str(operator);
        text.push_str(&other.operand(shape));
        Self { text, shape }
    }
}

/// The rows `query` matches, or the others when `negated`, since FTS5 has no
/// query for them. No `query` matches no row.
struct Rows {
    query: Option<Query>,
    negated: bool,
}

impl Rows {
    fn of(phrases: &[Phrase]) -> Self {
        let query =
            phrases.iter().map(Phrase::query).reduce(|left, right| left.join(Shape::Or, right));
        Self { query, negated: false }
    }

    fn not(self) -> Self {
        Self { negated: !self.negated, ..self }
    }

    fn and(self, other: Self) -> Self {
        let (query, negated) = match (self.negated, other.negated) {
            (false, false) => {
                let both = self.query.zip(other.query);
                (both.map(|(left, right)| left.join(Shape::And, right)), false)
            }
            (false, true) => (without(self.query, other.query), false),
            (true, false) => (without(other.query, self.query), false),
            (true, true) => {
                let either = match (self.query, other.query) {
                    (Some(left), Some(right)) => Some(left.join(Shape::Or, right)),
                    (left, right) => left.or(right),
                };
                (either, true)
            }
        };
        Self { query, negated }
    }

    fn or(self, other: Self) -> Self {
        self.not().and(other.not()).not()
    }
}

/// The rows `found` matches and `excluded` does not.
fn without(found: Option<Query>, excluded: Option<Query>) -> Option<Query> {
    match (found, excluded) {
        (Some(found), Some(excluded)) => Some(found.join(Shape::Not, excluded)),
        (found, _) => found,
    }
}

/// What a part of a search stands for.
enum Operand {
    /// Text holding no word, which PostgreSQL leaves out of the search.
    Empty,
    /// This many stop words in a row, which PostgreSQL leaves out of the search
    /// and still counts inside a phrase.
    Stop(usize),
    /// Any of these phrases, which may still be part of a longer one.
    Phrases(Vec<Phrase>),
    Rows(Rows),
}

impl Operand {
    /// `None` for a text holding no word to search.
    fn rows(self) -> Option<Rows> {
        match self {
            Self::Empty | Self::Stop(_) => None,
            Self::Phrases(phrases) => Some(Rows::of(&phrases)),
            Self::Rows(rows) => Some(rows),
        }
    }

    fn not(self) -> Self {
        self.rows().map_or(Self::Empty, |rows| Self::Rows(rows.not()))
    }

    fn and(self, other: Self) -> Self {
        self.combine(other, Rows::and)
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Phrases(mut left), Self::Phrases(right)) => {
                left.extend(right);
                Self::Phrases(left)
            }
            (Self::Stop(_), other) | (other, Self::Stop(_)) => other,
            (left, right) => left.combine(right, Rows::or),
        }
    }

    fn combine(self, other: Self, join: impl FnOnce(Rows, Rows) -> Rows) -> Self {
        match (self.rows(), other.rows()) {
            (Some(left), Some(right)) => Self::Rows(join(left, right)),
            (left, right) => left.or(right).map_or(Self::Empty, Self::Rows),
        }
    }

    /// The phrases of `self` each followed by one of `next`.
    fn followed_by(self, next: Self) -> Result<Self, SearchError> {
        let (starts, ends) = match (self, next) {
            (Self::Phrases(starts), Self::Phrases(ends)) => (starts, ends),
            (Self::Stop(left), Self::Stop(right)) => return Ok(Self::Stop(left + right)),
            (Self::Stop(left_out), Self::Phrases(mut ends)) => {
                for end in &mut ends {
                    end.before += left_out;
                }
                return Ok(Self::Phrases(ends));
            }
            (Self::Phrases(mut starts), Self::Stop(left_out)) => {
                for start in &mut starts {
                    start.after += left_out;
                }
                return Ok(Self::Phrases(starts));
            }
            _ => return Err(SearchError::NotAPhrase),
        };
        if starts.iter().any(|start| start.prefix) {
            return Err(SearchError::PrefixInsidePhrase);
        }
        if starts.len() * ends.len() > MAX_PHRASES {
            return Err(SearchError::TooManyPhrases);
        }
        let pairs = starts.iter().flat_map(|start| ends.iter().map(move |end| (start, end)));
        let phrases = pairs.map(|(start, end)| {
            match start.after + end.before {
                0 => {
                    Ok(Phrase {
                        words: [&*start.words, &*end.words].concat(),
                        prefix: end.prefix,
                        before: start.before,
                        after: end.after,
                    })
                }
                left_out => Err(SearchError::Gap(left_out + 1)),
            }
        });
        phrases.collect::<Result<_, _>>().map(Self::Phrases)
    }
}

/// An operator, the ones binding tighter later.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Operator {
    Open,
    Or,
    And,
    /// `<N>`, `<->` being `<1>`.
    Phrase(u16),
    Not,
}

impl Operator {
    fn binds_before(self, next: Self) -> bool {
        match (self, next) {
            (Self::Phrase(_), Self::Phrase(_)) => true,
            _ => self >= next,
        }
    }
}

/// Reads `text` as `reader` does in `configuration`.
///
/// # Errors
///
/// Returns PostgreSQL's error for a text it rejects, and what FTS5 lacks for a
/// search it cannot run.
pub(super) fn read(
    reader: Reader,
    configuration: Configuration,
    text: &str,
) -> Result<Search, SearchError> {
    let mut parser = Parser {
        configuration,
        text,
        rest: text,
        operands: Vec::new(),
        operators: Vec::new(),
        split_word: None,
        stop_prefix: None,
        has_phrase: false,
    };
    let found = match reader {
        Reader::Operators => parser.query()?,
        Reader::Words => parser.words(text).into_iter().fold(Operand::Empty, Operand::and),
        Reader::Phrase => {
            let words = parser.words(text);
            parser.in_a_row(words)?
        }
    };
    let rows = found.rows().unwrap_or(Rows { query: None, negated: false });
    Ok(Search {
        query: rows.query.map(|query| query.text),
        negated: rows.negated,
        split_word: parser.split_word,
        stop_prefix: parser.stop_prefix,
        has_phrase: parser.has_phrase,
    })
}

struct Parser<'t> {
    configuration: Configuration,
    text: &'t str,
    rest: &'t str,
    operands: Vec<Operand>,
    operators: Vec<Operator>,
    split_word: Option<String>,
    stop_prefix: Option<String>,
    has_phrase: bool,
}

impl Parser<'_> {
    fn syntax(&self) -> SearchError {
        SearchError::Syntax(self.text.to_owned())
    }

    /// Takes `token` when the text goes on with it.
    fn take(&mut self, token: char) -> bool {
        let rest = self.rest.strip_prefix(token);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn skip_blanks(&mut self) {
        self.rest = self.rest.trim_start();
    }

    fn query(&mut self) -> Result<Operand, SearchError> {
        self.skip_blanks();
        if self.rest.is_empty() {
            return Ok(Operand::Empty);
        }
        loop {
            self.operand()?;
            if !self.operator()? {
                break;
            }
        }
        while let Some(operator) = self.operators.pop() {
            if operator == Operator::Open {
                return Err(self.syntax());
            }
            self.apply(operator)?;
        }
        Ok(self.pop())
    }

    /// Reads a word with the `!` and `(` ahead of it.
    fn operand(&mut self) -> Result<(), SearchError> {
        loop {
            self.skip_blanks();
            if self.take('!') {
                self.operators.push(Operator::Not);
            } else if self.take('(') {
                self.operators.push(Operator::Open);
            } else {
                break;
            }
        }
        if self.rest.is_empty() {
            return Err(SearchError::NoOperand(self.text.to_owned()));
        }
        let word = self.word()?;
        let (prefix, weighed) = self.modifiers();
        let mut lexemes = self.words(&word);
        for lexeme in &mut lexemes {
            if let Operand::Phrases(phrases) = lexeme {
                for phrase in phrases {
                    phrase.prefix = prefix;
                    if let Some(word) = phrase.words.last()
                        && prefix
                        && self.configuration.leaves_out_a_word_from(word)
                    {
                        self.stop_prefix.get_or_insert_with(|| word.clone());
                    }
                }
            }
        }
        let found = match self.in_a_row(lexemes)? {
            Operand::Phrases(_) if !weighed => Operand::Phrases(Vec::new()),
            found => found,
        };
        self.operands.push(found);
        Ok(())
    }

    /// Reads a word up to the next blank or operator, or up to its closing
    /// quote.
    fn word(&mut self) -> Result<String, SearchError> {
        let quoted = self.take('\'');
        let mut word = String::new();
        let mut characters = self.rest.chars();
        loop {
            let ahead = characters.as_str();
            match characters.next() {
                Some('\\') => {
                    let escaped = characters
                        .next()
                        .ok_or_else(|| SearchError::NoEscapedCharacter(self.text.to_owned()))?;
                    word.push(escaped);
                }
                Some('\'') if quoted => {
                    if !characters.as_str().starts_with('\'') {
                        self.rest = characters.as_str();
                        break;
                    }
                    characters.next();
                    word.push('\'');
                }
                None if quoted => return Err(self.syntax()),
                Some(character)
                    if quoted
                        || !(character.is_whitespace()
                            || matches!(character, '!' | '|' | '&' | '(' | ')' | '<' | ':')) =>
                {
                    word.push(character);
                }
                _ => {
                    self.rest = ahead;
                    break;
                }
            }
        }
        if word.is_empty() { Err(self.syntax()) } else { Ok(word) }
    }

    /// Reads the `:*AB` behind a word. Answers whether the word is a prefix,
    /// and whether the weights admit `D`, the one every word of a document
    /// carries.
    fn modifiers(&mut self) -> (bool, bool) {
        if !self.take(':') {
            return (false, true);
        }
        let end = self
            .rest
            .find(|character: char| !matches!(character, '*' | 'a'..='d' | 'A'..='D'))
            .unwrap_or(self.rest.len());
        let (modifiers, rest) = self.rest.split_at(end);
        self.rest = rest;
        let weights = modifiers.replace('*', "");
        (modifiers.contains('*'), weights.is_empty() || weights.contains(['d', 'D']))
    }

    /// Reads the `)` behind an operand and the operator joining it to the
    /// next. Answers false at the end of the text.
    fn operator(&mut self) -> Result<bool, SearchError> {
        loop {
            self.skip_blanks();
            if !self.take(')') {
                break;
            }
            loop {
                match self.operators.pop() {
                    None => return Err(self.syntax()),
                    Some(Operator::Open) => break,
                    Some(operator) => self.apply(operator)?,
                }
            }
        }
        if self.rest.is_empty() {
            return Ok(false);
        }
        let operator = if self.take('&') {
            Operator::And
        } else if self.take('|') {
            Operator::Or
        } else {
            self.distance()?
        };
        while let Some(&previous) = self.operators.last()
            && previous.binds_before(operator)
        {
            self.operators.pop();
            self.apply(previous)?;
        }
        self.operators.push(operator);
        Ok(true)
    }

    /// Reads `<->` or `<N>`.
    fn distance(&mut self) -> Result<Operator, SearchError> {
        let (distance, rest) = self
            .rest
            .strip_prefix('<')
            .and_then(|rest| rest.split_once('>'))
            .ok_or_else(|| self.syntax())?;
        self.rest = rest;
        if distance == "-" {
            return Ok(Operator::Phrase(1));
        }
        if distance.is_empty() || !distance.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(self.syntax());
        }
        distance
            .parse()
            .ok()
            .filter(|distance| *distance <= 16384)
            .map(Operator::Phrase)
            .ok_or(SearchError::Distance)
    }

    fn pop(&mut self) -> Operand {
        self.operands.pop().unwrap_or(Operand::Empty)
    }

    fn apply(&mut self, operator: Operator) -> Result<(), SearchError> {
        let right = self.pop();
        let applied = match operator {
            Operator::Open => right,
            Operator::Not => right.not(),
            Operator::And => self.pop().and(right),
            Operator::Or => self.pop().or(right),
            Operator::Phrase(1) => {
                let left = self.pop();
                self.has_phrase |=
                    ![&left, &right].iter().any(|side| matches!(side, Operand::Stop(_)));
                left.followed_by(right)?
            }
            Operator::Phrase(distance) => return Err(SearchError::Gap(distance.into())),
        };
        self.operands.push(applied);
        Ok(())
    }

    fn in_a_row(&mut self, words: Vec<Operand>) -> Result<Operand, SearchError> {
        self.has_phrase |=
            words.iter().filter(|word| !matches!(word, Operand::Stop(_))).count() > 1;
        let mut words = words.into_iter();
        let first = words.next().unwrap_or(Operand::Empty);
        words.try_fold(first, Operand::followed_by)
    }

    /// The words of `text`, one PostgreSQL keeps whole standing as the phrase
    /// of the words FTS5 splits it into.
    fn words(&mut self, text: &str) -> Vec<Operand> {
        let mut found = Vec::new();
        let mut words: Vec<String> = Vec::new();
        let mut whole = String::new();
        let mut rest = text;
        while let Some(start) = rest.find(char::is_alphanumeric) {
            let gap = &rest[..start];
            let end = rest[start..]
                .find(|character: char| !character.is_alphanumeric())
                .map_or(rest.len(), |length| start + length);
            if !matches!(gap, "-" | "." | "/") {
                self.finish_word(&mut words, &mut whole, &mut found);
            } else if !words.is_empty() {
                whole.push_str(gap);
            }
            whole.push_str(&rest[start..end]);
            words.push(rest[start..end].to_owned());
            rest = &rest[end..];
        }
        self.finish_word(&mut words, &mut whole, &mut found);
        found
    }

    fn finish_word(
        &mut self,
        words: &mut Vec<String>,
        whole: &mut String,
        found: &mut Vec<Operand>,
    ) {
        let whole = mem::take(whole);
        if words.len() > 1 {
            self.split_word.get_or_insert(whole);
        }
        match words.as_slice() {
            [] => {}
            [word] if self.configuration.leaves_out(word) => {
                words.clear();
                found.push(Operand::Stop(1));
            }
            _ => {
                let words = mem::take(words);
                let phrase = Phrase { words, prefix: false, before: 0, after: 0 };
                found.push(Operand::Phrases(vec![phrase]));
            }
        }
    }
}
