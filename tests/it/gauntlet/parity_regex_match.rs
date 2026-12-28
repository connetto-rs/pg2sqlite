//! PostgreSQL regex parity over nullable text.

use std::fmt::Write as _;

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use super::harness::apply_with_seed;
use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

diesel::table! { regex_texts (id) { id -> Integer, content -> Nullable<Text>, } }
diesel::table! { regex_matches (probe, id) { probe -> Integer, id -> Integer, } }

const TEXTS: &[&str] = &[
    "",
    "a",
    "A",
    "abc",
    "aBc",
    "ABC",
    "aaa",
    "aaaa",
    "abab",
    "ac",
    "abbbc",
    "abxbc",
    "xaby",
    "a\nb",
    "a\n",
    "\n",
    "Äé",
    "é",
    "a1",
    "1a",
    "_a",
    "users",
    "user_roles2",
    "Users",
    "users-x",
    "usérs",
    "users\n",
    "https://x/y",
    "https://?",
    "https://",
    "https:// x",
    "https://\u{3000}x",
    "https://\u{2003}x",
    "xhttps://x",
    "HTTPS://x",
    " a",
    "a ",
    "N₂",
    "a b",
    "a\u{2003}",
    " ",
    "a,b",
    "b,a,c",
    "ab,",
    "a*b",
    "a?b",
    "a[b",
    "a]b",
    "a-b",
    "a^b",
    "]",
    "[",
    "-",
    "^",
    "\\",
    "\u{212a}",
    "k",
    "K",
    "ſ",
    "0123456789",
    "012345678901234567890",
    "cat",
    "dog",
    "cats",
];

const PATTERNS: &[&str] = &[
    // `table_name`, `provider`, `wake_url`, `system_identifier`, coolant
    // symbols.
    "^[a-z_][a-z0-9_]*$",
    "^[a-z][a-z0-9_]{0,62}$",
    "^https://[^[:space:]/?#]+",
    "^[0-9]{1,20}$",
    "^[^[:space:]](.*[^[:space:]])?$",
    "^[^[:space:]]+$",
    "[^[:space:]]",
    "",
    "^$",
    "^",
    "$",
    "^a",
    "a$",
    "b",
    "^a.b$",
    ".",
    "a.+b",
    "^a.{0,3}c$",
    "^.{2,}b$",
    "^[^a-z]+$",
    "^a{2,3}$",
    "^a{2,}$",
    "^a?$",
    "^ab*c$",
    "^ab*?c$",
    "^ab{0}c$",
    "^a{0}$",
    "a{0}",
    "^a[b-y]{1,3}bc$",
    "a{2}",
    "xa?",
    "[0-9]+$",
    "^(cat|dog)$",
    "^(?:cat|dog)s?$",
    "(^|,)a(,|$)",
    "^(ab){2}$",
    "cat|^a$",
    "a\\*b",
    "a\\?b",
    "a\\[b",
    "[*?]",
    "^[[]$",
    "^[a^]$",
    "^[-^]$",
    "^[+-]$",
    "^[^-]$",
    "^[X-_]$",
    "^[^X-_]$",
    "^[!-~]+$",
    "k",
    "[J-L]",
    "s",
    "^[^k]$",
    "[[:digit:]]",
    "^[[:xdigit:]]+$",
    "[[:blank:]]",
    "^[[:ascii:]]+$",
    "[^[:ascii:]]",
];

macro_rules! seed {
    ($connection:expr, $texts:expr) => {
        for (index, content) in $texts.iter().enumerate() {
            diesel::insert_into(regex_texts::table)
                .values((
                    regex_texts::id.eq(i32::try_from(index).expect("small fixture")),
                    regex_texts::content.eq(*content),
                ))
                .execute($connection)
                .expect("seed regex texts");
        }
    };
}

/// The rows each `(operator, pattern)` matches are the same on both engines,
/// over a column declared `declaration`.
fn assert_probes_agree(declaration: &str, probes: &[(&str, &str)]) {
    let long = ["a".repeat(63), "a".repeat(64)];
    let texts: Vec<Option<&str>> = [None]
        .into_iter()
        .chain(TEXTS.iter().copied().chain(long.iter().map(String::as_str)).map(Some))
        .collect();
    let mut document = format!(
        "CREATE TABLE regex_texts (id INTEGER PRIMARY KEY, content {declaration}); \
         CREATE VIEW regex_matches AS"
    );
    for (probe, (operator, pattern)) in probes.iter().enumerate() {
        let union = if probe == 0 { "" } else { " UNION ALL" };
        write!(
            document,
            "{union} SELECT {probe} AS probe, id FROM regex_texts WHERE content {operator} '{pattern}'"
        )
        .expect("write the view");
    }
    document.push(';');

    let mut source = postgres_harness::fresh_database();
    postgres_harness::apply(source.connection(), &document).expect("apply PostgreSQL schema");
    seed!(source.connection(), texts);
    let translated = BothCatalogs::default()
        .sql(&document)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate regex view");
    let mut replica = SqliteConnection::establish(":memory:").expect("open SQLite");
    apply_with_seed(&mut replica, &translated.into_vec(), |connection| {
        seed!(connection, texts);
    });
    for (probe, (operator, pattern)) in probes.iter().enumerate() {
        let rows = regex_matches::table
            .filter(regex_matches::probe.eq(i32::try_from(probe).expect("few probes")))
            .select(regex_matches::id)
            .order(regex_matches::id);
        let expected = rows.load::<i32>(source.connection()).expect("PostgreSQL matched rows");
        let actual = rows.load::<i32>(&mut replica).expect("SQLite matched rows");
        let named = |ids: &[i32]| {
            ids.iter()
                .map(|&id| texts[usize::try_from(id).expect("a seeded id")])
                .collect::<Vec<_>>()
        };
        assert_eq!(named(&actual), named(&expected), "{operator} {pattern:?}");
    }
}

#[test]
fn regex_constant_patterns_match_postgresql_rows() {
    let probes: Vec<_> = PATTERNS
        .iter()
        .chain(&["^Äé$", "^[à-ÿ]$"])
        .flat_map(|pattern| [("~", *pattern), ("!~", *pattern)])
        .collect();
    assert_probes_agree("TEXT", &probes);
}

#[test]
fn case_insensitive_patterns_match_postgresql_rows() {
    let probes: Vec<_> =
        PATTERNS.iter().flat_map(|pattern| [("~*", *pattern), ("!~*", *pattern)]).collect();
    assert_probes_agree("TEXT", &probes);
}

/// Under `C` the class holds ASCII spaces alone.
#[test]
fn spaces_follow_the_collation_of_the_text() {
    assert_probes_agree("TEXT COLLATE \"C\"", &[("~", "[[:space:]]"), ("!~", "[[:space:]]")]);
}
