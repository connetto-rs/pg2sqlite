//! PostgreSQL regex parity over nullable text.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, RegexFunctions};

use super::harness::apply_with_seed;
use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

diesel::table! { regex_texts (id) { id -> Integer, content -> Nullable<Text>, } }
diesel::table! { regex_matches (id) { id -> Integer, } }

const TEXTS: &[Option<&str>] = &[
    None,
    Some(""),
    Some("a"),
    Some("abc"),
    Some("aaa"),
    Some("abab"),
    Some("a\nb"),
    Some("\n"),
    Some("Äé"),
    Some("a1"),
    Some("users:read"),
    Some("users:read,bots:update"),
    Some("users:read,"),
    Some("1users:read"),
    Some("users:drop"),
];

const PATTERNS: &[&str] = &[
    "",
    "^$",
    "^a",
    "a$",
    "^a.b$",
    ".",
    "^[a-z][a-z0-9_]*$",
    "^[^a-z]+$",
    "^(ab|a)+$",
    "^a{2,3}$",
    "^a{2,}$",
    "^a?$",
    "^Äé$",
    "^[a-z_][a-z0-9_]*:(read|insert|update|delete)(,[a-z_][a-z0-9_]*:(read|insert|update|delete))*$",
];

macro_rules! seed {
    ($connection:expr) => {
        for (index, content) in TEXTS.iter().enumerate() {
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

#[test]
fn regex_constant_patterns_match_postgresql_rows() {
    let functions = RegexFunctions::new("pg_regex_match");
    let options = Pg2SqliteOptions::default().with_regex_functions(functions.clone());
    for pattern in PATTERNS {
        for operator in ["~", "!~"] {
            let document = format!(
                "CREATE TABLE regex_texts (id INTEGER PRIMARY KEY, content TEXT); \
                 CREATE VIEW regex_matches AS SELECT id FROM regex_texts WHERE content {operator} '{pattern}';"
            );
            let mut source = postgres_harness::fresh_database();
            postgres_harness::apply(source.connection(), &document)
                .expect("apply PostgreSQL schema");
            seed!(source.connection());
            let translated = BothCatalogs::default()
                .sql(&document)
                .expect("parse")
                .translate(&options)
                .expect("translate regex view");
            let mut replica = SqliteConnection::establish(":memory:").expect("open SQLite");
            functions.register(&mut replica).expect("register regex functions");
            apply_with_seed(&mut replica, &translated.into_vec(), |connection| {
                seed!(connection);
            });
            let expected = regex_matches::table
                .select(regex_matches::id)
                .order(regex_matches::id)
                .load::<i32>(source.connection())
                .expect("PostgreSQL matched rows");
            let actual = regex_matches::table
                .select(regex_matches::id)
                .order(regex_matches::id)
                .load::<i32>(&mut replica)
                .expect("SQLite matched rows");
            assert_eq!(actual, expected, "{operator} {pattern:?}");
        }
    }
}
