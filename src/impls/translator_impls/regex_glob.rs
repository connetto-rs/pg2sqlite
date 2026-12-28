//! The `GLOB` forms a constant PostgreSQL regular expression becomes.
//!
//! SQLite has no regular expressions of its own. `GLOB` matches a whole text
//! against characters, sets of characters and `*`, so it answers a pattern
//! whose repeated items each touch an end left open or a `.*`. One further
//! repeated item is answered by asking that its part of the text holds nothing
//! outside its set. Every other pattern is refused.

use sql_traits::structs::Collation;
use sql_values::postgres::PgRegex;
use sqlparser::ast::{BinaryOperator, Expr};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        expr_helpers::{and, nested, not_predicate},
        function_helpers::{integer_literal, simple_function_expr, string_literal},
        replay::{is_replayable, reject_duplicated_operand},
        translator_impls::collation::{comparison_collation, undetermined_collation},
    },
    options::TranslationContext,
};

const ALTERNATIVE_LIMIT: usize = 16;

const LAST_CHARACTER: u32 = 0x10_FFFF;

const ASCII_SPACES: &[(u32, u32)] = &[(0x09, 0x0D), (0x20, 0x20)];

/// `[:space:]` under a glibc UTF-8 `LC_CTYPE`. The builtin and ICU providers
/// add U+0085, U+00A0, U+2007 and U+202F.
const LOCALE_SPACES: &[(u32, u32)] = &[
    (0x09, 0x0D),
    (0x20, 0x20),
    (0x1680, 0x1680),
    (0x2000, 0x2006),
    (0x2008, 0x200A),
    (0x2028, 0x2029),
    (0x205F, 0x205F),
    (0x3000, 0x3000),
];

/// The operator a pattern is matched by.
#[derive(Clone, Copy)]
pub(crate) struct Matching {
    /// `!~` and `!~*`.
    pub(crate) negated: bool,
    /// `~*` and `!~*`.
    pub(crate) ignores_case: bool,
}

/// The answer of `subject ~ 'pattern'`, whose two sides are the `operands`,
/// over the `translated` subject.
///
/// # Errors
///
/// Refuses a pattern no `GLOB` form answers as PostgreSQL does, and a subject
/// that may answer a different value each time where the form reads it more
/// than once.
pub(crate) fn regex_match<DB: sql_traits::traits::DatabaseLike>(
    operands: [&Expr; 2],
    translated: Expr,
    pattern: &str,
    matching: Matching,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Expr, Error> {
    PgRegex::new(pattern).map_err(|error| refusal(pattern, &error.to_string()))?;
    let mut parser = Parser {
        pattern,
        rest: pattern,
        ignores_case: matching.ignores_case,
        spaces: ASCII_SPACES,
    };
    if pattern.contains("[:space:]") {
        let rules = comparison_collation(&operands, schema, options)?.rules;
        if matches!(rules.collation, Collation::Unknown | Collation::Absent) {
            return Err(undetermined_collation(&format!("{} ~ '{pattern}'", operands[0])));
        }
        if !rules.byte_order {
            parser.spaces = LOCALE_SPACES;
        }
    }
    let conditions = parser
        .alternation()?
        .into_iter()
        .map(|pieces| Shape::new(pieces, pattern)?.conditions(pattern))
        .collect::<Result<Vec<_>, Error>>()?;

    if let [alternative] = conditions.as_slice()
        && let [Condition::Matches(glob)] = alternative.as_slice()
    {
        let op = if matching.negated { BinaryOperator::NotGlob } else { BinaryOperator::Glob };
        return Ok(glob_expr(translated, op, glob));
    }
    if !is_replayable(&translated, options) {
        return Err(reject_duplicated_operand(&format!("~ '{pattern}'"), &translated));
    }
    let matched = conditions
        .into_iter()
        .filter_map(|alternative| {
            alternative.into_iter().map(|condition| condition.over(&translated)).reduce(and)
        })
        .reduce(|left, right| {
            Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::Or, right: Box::new(right) }
        })
        .ok_or_else(|| refusal(pattern, "it has no alternative"))?;
    Ok(if matching.negated { not_predicate(matched) } else { nested(matched) })
}

/// The refusal of a pattern that is no constant.
pub(crate) fn dynamic_pattern(op: &BinaryOperator) -> Error {
    Error::forward_refusal(format!(
        "{op} (POSIX regex) requires a constant string literal pattern, which translates to GLOB"
    ))
}

fn refusal(pattern: &str, reason: &str) -> Error {
    Error::forward_refusal(format!(
        "the POSIX regex '{pattern}' has no SQLite GLOB form answering as PostgreSQL does: \
         {reason}. Write the condition with LIKE, string functions or a simpler pattern."
    ))
}

fn glob_expr(subject: Expr, op: BinaryOperator, glob: &str) -> Expr {
    Expr::BinaryOp { left: Box::new(nested(subject)), op, right: Box::new(string_literal(glob)) }
}

/// A set of characters, as sorted code point ranges that neither touch nor
/// overlap. It holds U+0000, which no PostgreSQL text does, exactly when it
/// was written as the complement of another.
#[derive(Clone, PartialEq, Eq)]
struct CharacterSet(Vec<(u32, u32)>);

impl CharacterSet {
    fn new(mut ranges: Vec<(u32, u32)>) -> Self {
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (low, high) in ranges {
            match merged.last_mut() {
                Some((_, end)) if low <= end.saturating_add(1) => *end = high.max(*end),
                _ => merged.push((low, high)),
            }
        }
        Self(merged)
    }

    fn any() -> Self {
        Self(vec![(0, LAST_CHARACTER)])
    }

    fn is_any(&self) -> bool {
        self.0 == [(0, LAST_CHARACTER)]
    }

    fn complement(&self) -> Self {
        let mut ranges = Vec::with_capacity(self.0.len() + 1);
        let mut next = 0;
        for &(low, high) in &self.0 {
            if low > next {
                ranges.push((next, low - 1));
            }
            next = high + 1;
        }
        if next <= LAST_CHARACTER {
            ranges.push((next, LAST_CHARACTER));
        }
        Self(ranges)
    }

    fn is_within(&self, other: &Self) -> bool {
        self.0.iter().all(|&(low, high)| {
            other.0.iter().any(|&(other_low, other_high)| other_low <= low && high <= other_high)
        })
    }

    /// Appends the `GLOB` item matching one character of the set.
    fn write(&self, glob: &mut String) {
        if self.is_any() {
            glob.push('?');
        } else if self.0.first().is_some_and(|&(low, _)| low == 0) {
            glob.push_str("[^");
            self.complement().write_members(glob);
            glob.push(']');
        } else if let [(low, high)] = self.0.as_slice()
            && low == high
            && let Some(character) = char::from_u32(*low)
            && !matches!(character, '*' | '?' | '[')
        {
            glob.push(character);
        } else {
            glob.push('[');
            self.write_members(glob);
            glob.push(']');
        }
    }

    /// Appends the members, `]` first, `-` next and `^` last, the places where
    /// `GLOB` reads each as itself.
    fn write_members(&self, glob: &mut String) {
        const PLACED: [u32; 3] = [0x2D, 0x5D, 0x5E];
        let holds = |code: u32| self.0.iter().any(|&(low, high)| low <= code && code <= high);
        if holds(0x5D) {
            glob.push(']');
        }
        if holds(0x2D) {
            glob.push('-');
        }
        for &(low, high) in &self.0 {
            let mut start = low;
            for placed in PLACED {
                if (start..=high).contains(&placed) {
                    if start < placed {
                        write_range(start, placed - 1, glob);
                    }
                    start = placed + 1;
                }
            }
            if start <= high {
                write_range(start, high, glob);
            }
        }
        if holds(0x5E) {
            glob.push('^');
        }
    }
}

fn write_range(low: u32, high: u32, glob: &mut String) {
    glob.extend(char::from_u32(low));
    if low < high {
        glob.push('-');
        glob.extend(char::from_u32(high));
    }
}

/// One set repeated `min` to `max` times.
#[derive(Clone)]
struct Item {
    set: CharacterSet,
    min: usize,
    max: Option<usize>,
}

impl Item {
    fn is_fixed(&self) -> bool {
        self.max == Some(self.min)
    }

    /// `.*` or `.{m,}`.
    fn is_gap(&self) -> bool {
        self.max.is_none() && self.set.is_any()
    }
}

#[derive(Clone)]
enum Piece {
    Start,
    End,
    Item(Item),
}

/// Reads a pattern [`PgRegex`] compiles into the alternatives it matches.
struct Parser<'p> {
    pattern: &'p str,
    rest: &'p str,
    ignores_case: bool,
    spaces: &'static [(u32, u32)],
}

impl Parser<'_> {
    fn next(&mut self) -> Option<char> {
        let mut characters = self.rest.chars();
        let next = characters.next()?;
        self.rest = characters.as_str();
        Some(next)
    }

    fn eat(&mut self, expected: char) -> bool {
        let rest = self.rest.strip_prefix(expected);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn refuse(&self, reason: &str) -> Error {
        refusal(self.pattern, reason)
    }

    fn limited(&self, alternatives: Vec<Vec<Piece>>) -> Result<Vec<Vec<Piece>>, Error> {
        if alternatives.len() > ALTERNATIVE_LIMIT {
            return Err(self.refuse("it writes out to too many alternatives"));
        }
        Ok(alternatives)
    }

    /// Every way to match one of `left` and then one of `right`.
    fn sequence(
        &self,
        left: &[Vec<Piece>],
        right: &[Vec<Piece>],
    ) -> Result<Vec<Vec<Piece>>, Error> {
        let pairs = left.iter().flat_map(|before| {
            right.iter().map(move |after| [before.as_slice(), after.as_slice()].concat())
        });
        self.limited(pairs.collect())
    }

    /// The alternatives up to the end of the pattern or of its group.
    fn alternation(&mut self) -> Result<Vec<Vec<Piece>>, Error> {
        let mut alternatives = Vec::new();
        loop {
            let mut branch = vec![Vec::new()];
            while !self.rest.starts_with(['|', ')'])
                && let Some(first) = self.next()
            {
                let piece = self.piece(first)?;
                branch = self.sequence(&branch, &piece)?;
            }
            alternatives.append(&mut branch);
            if !self.eat('|') {
                return self.limited(alternatives);
            }
        }
    }

    /// The alternatives of the piece opening with `first`.
    fn piece(&mut self, first: char) -> Result<Vec<Vec<Piece>>, Error> {
        let set = match first {
            '^' => return Ok(vec![vec![Piece::Start]]),
            '$' => return Ok(vec![vec![Piece::End]]),
            '(' => return self.group(),
            '.' => CharacterSet::any(),
            '[' => self.bracket()?,
            literal => {
                let character =
                    if literal == '\\' { self.next().unwrap_or(literal) } else { literal };
                let mut ranges = Vec::with_capacity(2);
                self.add_range(character, character, &mut ranges)?;
                CharacterSet::new(ranges)
            }
        };
        let (min, max) = self.quantifier();
        Ok(vec![vec![Piece::Item(Item { set, min, max })]])
    }

    fn group(&mut self) -> Result<Vec<Vec<Piece>>, Error> {
        self.rest = self.rest.strip_prefix("?:").unwrap_or(self.rest);
        let once = self.alternation()?;
        self.eat(')');
        let (min, max) = self.quantifier();
        let Some(max) = max else {
            return Err(self.refuse("it repeats a group without a bound"));
        };
        let mut repeated = vec![Vec::new()];
        let mut alternatives = Vec::new();
        for count in 0..=max {
            if count > 0 {
                repeated = self.sequence(&repeated, &once)?;
            }
            if count >= min {
                alternatives.extend_from_slice(&repeated);
                alternatives = self.limited(alternatives)?;
            }
        }
        Ok(alternatives)
    }

    fn quantifier(&mut self) -> (usize, Option<usize>) {
        let bounds = if self.eat('*') {
            (0, None)
        } else if self.eat('+') {
            (1, None)
        } else if self.eat('?') {
            (0, Some(1))
        } else if self.eat('{') {
            let min = self.count();
            let max = if self.eat(',') {
                (!self.rest.starts_with('}')).then(|| self.count())
            } else {
                Some(min)
            };
            self.eat('}');
            (min, max)
        } else {
            return (1, Some(1));
        };
        // Greediness decides which match is reported, never whether one is.
        self.eat('?');
        bounds
    }

    fn count(&mut self) -> usize {
        let digits =
            self.rest.len() - self.rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (count, rest) = self.rest.split_at(digits);
        self.rest = rest;
        count.parse().unwrap_or_default()
    }

    fn bracket(&mut self) -> Result<CharacterSet, Error> {
        let negated = self.eat('^');
        let mut ranges = Vec::new();
        while let Some(low) = self.next() {
            if low == ']' {
                break;
            }
            if low == '['
                && let Some((name, rest)) =
                    self.rest.strip_prefix(':').and_then(|rest| rest.split_once(":]"))
            {
                self.rest = rest;
                ranges.extend_from_slice(self.class(name)?);
                continue;
            }
            let mut high = low;
            if let Some(rest) = self.rest.strip_prefix('-')
                && let Some(end) = rest.chars().next()
                && end != ']'
            {
                high = end;
                self.rest = &rest[end.len_utf8()..];
            }
            self.add_range(low, high, &mut ranges)?;
        }
        let set = CharacterSet::new(ranges);
        Ok(if negated { set.complement() } else { set })
    }

    fn class(&self, name: &str) -> Result<&'static [(u32, u32)], Error> {
        Ok(match name {
            "digit" => &[(0x30, 0x39)],
            "xdigit" => &[(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)],
            "blank" => &[(0x09, 0x09), (0x20, 0x20)],
            "ascii" => &[(0x01, 0x7F)],
            "space" => self.spaces,
            _ => {
                return Err(
                    self.refuse(&format!("the members of [:{name}:] follow the server's LC_CTYPE"))
                );
            }
        })
    }

    /// Adds `low` to `high`, with the other case of its letters where the
    /// operator ignores case.
    fn add_range(&self, low: char, high: char, ranges: &mut Vec<(u32, u32)>) -> Result<(), Error> {
        let (low, high) = (u32::from(low), u32::from(high));
        ranges.push((low, high));
        if !self.ignores_case {
            return Ok(());
        }
        if high > 0x7F {
            return Err(
                self.refuse("the case of a character outside ASCII folds by the server's LC_CTYPE")
            );
        }
        for (first, last, other) in [(0x41, 0x5A, 0x61), (0x61, 0x7A, 0x41)] {
            let (from, to) = (low.max(first), high.min(last));
            if from <= to {
                ranges.push((from - first + other, to - first + other));
            }
        }
        Ok(())
    }
}

/// A condition on the matched text.
enum Condition {
    /// The text matches this `GLOB`.
    Matches(String),
    /// The text holds only characters of a set, past the first `skipped` and
    /// before the last `kept`, whose complement this `GLOB` finds.
    Lacks {
        glob: String,
        skipped: usize,
        kept: usize,
    },
    AtMost(usize),
}

impl Condition {
    fn over(self, subject: &Expr) -> Expr {
        let length = || simple_function_expr("length", vec![subject.clone()], None);
        match self {
            Self::Matches(glob) => glob_expr(subject.clone(), BinaryOperator::Glob, &glob),
            Self::Lacks { glob, skipped: 0, kept: 0 } => {
                glob_expr(subject.clone(), BinaryOperator::NotGlob, &glob)
            }
            Self::Lacks { glob, skipped, kept } => {
                let mut arguments = vec![subject.clone(), count_literal(skipped + 1)];
                if kept > 0 {
                    arguments.push(Expr::BinaryOp {
                        left: Box::new(length()),
                        op: BinaryOperator::Minus,
                        right: Box::new(count_literal(skipped + kept)),
                    });
                }
                let part = simple_function_expr("substr", arguments, None);
                glob_expr(part, BinaryOperator::NotGlob, &glob)
            }
            Self::AtMost(limit) => {
                Expr::BinaryOp {
                    left: Box::new(length()),
                    op: BinaryOperator::LtEq,
                    right: Box::new(count_literal(limit)),
                }
            }
        }
    }
}

/// A count of characters, which `PgRegex` holds under ten thousand.
fn count_literal(count: usize) -> Expr {
    integer_literal(i64::try_from(count).unwrap_or(i64::MAX))
}

/// One alternative of a pattern.
struct Shape {
    from_start: bool,
    to_end: bool,
    items: Vec<Item>,
}

impl Shape {
    fn new(pieces: Vec<Piece>, pattern: &str) -> Result<Self, Error> {
        let from_start = matches!(pieces.first(), Some(Piece::Start));
        let to_end = matches!(pieces.last(), Some(Piece::End));
        let mut items = Vec::with_capacity(pieces.len());
        let mut ended = false;
        for piece in pieces {
            match piece {
                Piece::Start if items.is_empty() && from_start && !ended => {}
                Piece::End => ended = true,
                Piece::Item(item) if !ended => {
                    if item.max != Some(0) {
                        items.push(item);
                    }
                }
                Piece::Start | Piece::Item(_) => {
                    return Err(refusal(pattern, "it holds ^ or $ away from its ends"));
                }
            }
        }
        reduce_beside_openings(&mut items, !from_start);
        items.reverse();
        reduce_beside_openings(&mut items, !to_end);
        items.reverse();
        Ok(Self { from_start, to_end, items })
    }

    fn conditions(&self, pattern: &str) -> Result<Vec<Condition>, Error> {
        let mut varying =
            self.items.iter().enumerate().filter(|(_, item)| !item.is_fixed() && !item.is_gap());
        let Some((position, run)) = varying.next() else {
            return Ok(vec![Condition::Matches(self.glob())]);
        };
        let anchored = self.from_start && self.to_end && !self.items.iter().any(Item::is_gap);
        if !anchored || varying.next().is_some() {
            return Err(refusal(
                pattern,
                "more than one of its items, open ends included, matches a varying number of \
                 characters",
            ));
        }
        let (before, after) = (&self.items[..position], &self.items[position + 1..]);
        let width = |items: &[Item]| items.iter().map(|item| item.min).sum::<usize>();
        let (skipped, kept) = (width(before), width(after));

        let mut conditions = Vec::with_capacity(3);
        if skipped + run.min + kept > 0 {
            conditions.push(Condition::Matches(self.glob()));
        }
        if !run.set.is_any() {
            let mut glob = String::from("*");
            run.set.complement().write(&mut glob);
            glob.push('*');
            let whole = before.iter().chain(after).all(|item| item.set.is_within(&run.set));
            let (skipped, kept) = if whole { (0, 0) } else { (skipped, kept) };
            conditions.push(Condition::Lacks { glob, skipped, kept });
        }
        if let Some(max) = run.max {
            conditions.push(Condition::AtMost(skipped + max + kept));
        }
        Ok(conditions)
    }

    /// The items as one `GLOB`, a varying one as its fewest characters and
    /// then anything.
    fn glob(&self) -> String {
        let mut glob = String::new();
        if !self.from_start {
            glob.push('*');
        }
        for item in &self.items {
            for _ in 0..item.min {
                item.set.write(&mut glob);
            }
            if !item.is_fixed() && !glob.ends_with('*') {
                glob.push('*');
            }
        }
        if !self.to_end && !glob.ends_with('*') {
            glob.push('*');
        }
        glob
    }
}

/// Holds an item beside an opening, an end the pattern leaves open or a gap,
/// to its fewest characters, since the opening matches the rest.
fn reduce_beside_openings(items: &mut Vec<Item>, mut open: bool) {
    items.retain_mut(|item| {
        if item.is_gap() {
            open = true;
        } else if open {
            item.max = Some(item.min);
            open = item.min == 0;
        }
        item.min > 0 || item.max != Some(0)
    });
}
