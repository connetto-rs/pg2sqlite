//! Parity for the text of a full-text search, over a document of two columns.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const SCHEMA: &str = "
CREATE TABLE d (id INT PRIMARY KEY, a TEXT, b TEXT);
CREATE INDEX d_s ON d USING GIN (to_tsvector('simple', a || ' ' || b));
";

diesel::table! {
    d (id) {
        id -> Integer,
        a -> Nullable<Text>,
        b -> Nullable<Text>,
    }
}

/// Writes the rows. The diesel is the same either way, but each connection
/// type needs its own copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            let row = |id: i32, a: &'static str, b: Option<&'static str>| {
                (d::id.eq(id), d::a.eq(a), d::b.eq(b))
            };
            diesel::insert_into(d::table)
                .values(&vec![
                    row(1, "quick brown", Some("fox")),
                    row(2, "brown quick", Some("fox")),
                    row(3, "slow", None),
                    row(4, "plain", Some("hen")),
                    row(5, "it's quick-fox, near and not or", Some("a")),
                    row(6, "quick brown fox jumps", Some("quickly")),
                    row(7, "caf\u{e9} 12", Some("example.com")),
                ])
                .execute(connection)
                .expect("seed");
        }
    };
}

seed!(seed_postgres, PgConnection);
seed!(seed_sqlite, SqliteConnection);

#[derive(QueryableByName, PartialEq, Eq, Debug)]
struct Found {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
}

/// The search as written, in which `query` is the call on the right of `@@`.
fn search(query: &str) -> String {
    format!("SELECT id FROM d WHERE to_tsvector('simple', a || ' ' || b) @@ {query} ORDER BY id")
}

fn translate(source: &str) -> Result<Vec<String>, Error> {
    Ok(BothCatalogs::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())?
        .into_vec())
}

/// What the translation of a search for `query` reports.
fn warnings(query: &str) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(&format!("{SCHEMA}{};", search(query)))
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate")
        .warnings
}

#[test]
fn a_search_reads_its_text_as_postgresql_does() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL table");
    seed_postgres(postgres.connection());
    let mut sqlite = establish_connection();
    for statement in translate(SCHEMA).expect("the schema translates") {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);

    let mut mismatches = Vec::new();
    for query in [
        // The searches of the issue.
        "to_tsquery('simple', 'quick <-> brown')",
        "phraseto_tsquery('simple', 'quick brown')",
        "to_tsquery('simple', '')",
        "to_tsquery('simple', '!quick')",
        "to_tsquery('simple', 'fox & (quick | hen)')",
        "to_tsquery('simple', 'quick:A')",
        "plainto_tsquery('simple', 'it''s quick-fox')",
        // Operators and groups.
        "to_tsquery('simple', 'quick')",
        "to_tsquery('simple', 'quick & fox')",
        "to_tsquery('simple', 'quick&fox|hen')",
        "to_tsquery('simple', 'hen | quick & fox <-> jumps')",
        "to_tsquery('simple', '(hen | quick) & (fox | plain) & !brown')",
        "to_tsquery('simple', '!(quick | hen)')",
        "to_tsquery('simple', '!!quick')",
        "to_tsquery('simple', '!quick & !hen')",
        "to_tsquery('simple', '!quick & hen')",
        "to_tsquery('simple', '!quick | hen')",
        "to_tsquery('simple', 'quick | !fox')",
        "to_tsquery('simple', '!quick | !fox')",
        "to_tsquery('simple', 'fox & !(quick <-> brown)')",
        "to_tsquery('simple', '(quick & brown | hen) & !jumps')",
        "to_tsquery('simple', 'plain & !(quick & fox)')",
        // Phrases.
        "to_tsquery('simple', 'quick <-> brown <-> fox <-> jumps')",
        "to_tsquery('simple', 'brown <1> (fox <-> jumps)')",
        "to_tsquery('simple', '(quick | slow) <-> (brown | hen)')",
        "to_tsquery('simple', 'fox <-> ju:*')",
        "to_tsquery('simple', '''fox jumps'' & quick')",
        "to_tsquery('simple', 'it''s')",
        r"to_tsquery('simple', 'fox\ jumps | ''it\''s''')",
        r"to_tsquery('simple', '''it''''s''')",
        // Prefixes and weights.
        "to_tsquery('simple', 'qui:*')",
        "to_tsquery('simple', 'quick-f:*')",
        "to_tsquery('simple', 'quick:AD')",
        "to_tsquery('simple', 'qui:d*')",
        "to_tsquery('simple', '!quick:A')",
        "to_tsquery('simple', 'quick:B <-> brown')",
        "to_tsquery('simple', 'hen | quick:C')",
        "to_tsquery('simple', 'hen & quick:C')",
        "to_tsquery('simple', 'hen & !quick:C')",
        "to_tsquery('simple', 'quick:')",
        // Text holding no word.
        "to_tsquery('simple', '   ')",
        "to_tsquery('simple', ',')",
        "to_tsquery('simple', '!,')",
        "to_tsquery('simple', ', | hen')",
        "to_tsquery('simple', 'hen & ,')",
        "plainto_tsquery('simple', ' , ')",
        "phraseto_tsquery('simple', '')",
        // Words FTS5 reads as its own syntax.
        "to_tsquery('simple', 'AND & NOT & OR')",
        "to_tsquery('simple', 'NEAR')",
        "to_tsquery('simple', 'caf\u{e9}')",
        "to_tsquery('simple', '12')",
        "to_tsquery('simple', 'example.com')",
        // Plain text, whose operators are punctuation.
        "plainto_tsquery('simple', 'fox quick')",
        "plainto_tsquery('simple', '!quick | (fox):*')",
        "phraseto_tsquery('simple', 'brown \"fox\", jumps')",
        "phraseto_tsquery('simple', 'quick-fox near')",
    ] {
        let search = search(query);
        // `@@` and the search functions have no typed form.
        let expected = diesel::sql_query(&search)
            .load::<Found>(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {search}: {error}"));
        let answer = translate(&format!("{SCHEMA}{search};")).map(|mut statements| {
            let translated = statements.pop().expect("the search is emitted");
            (diesel::sql_query(&translated).load::<Found>(&mut sqlite), translated)
        });
        if !matches!(&answer, Ok((Ok(actual), _)) if *actual == expected) {
            mismatches.push(format!("{query}\n  postgres: {expected:?}\n  sqlite:   {answer:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn a_text_postgresql_rejects_is_refused() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL table");
    let mut mismatches = Vec::new();
    for text in [
        "a b",
        "a & ",
        "()",
        "(a",
        "a)",
        "a:x",
        "a :*",
        "a < b",
        "a <> b",
        "a<b",
        "<a",
        ":a",
        "& a",
        "a !b",
        "(a)(b)",
        "''''",
        "''a",
        "''a''b",
        r"a\",
        "a <-1> b",
        "a <16385> b",
        "a <99999> b",
    ] {
        let search = search(&format!("to_tsquery('simple', '{text}')"));
        let expected = diesel::sql_query(&search)
            .execute(postgres.connection())
            .expect_err("PostgreSQL rejects the text")
            .to_string();
        // Over a server's catalog PostgreSQL refuses the batch itself.
        let refusal = Pg2Sqlite::default()
            .sql(&format!("{SCHEMA}{search};"))
            .expect("parse")
            .translate(&Pg2SqliteOptions::default())
            .expect_err(text)
            .to_string();
        if !refusal.contains(&expected) {
            mismatches.push(format!("{text}: {expected}\n{refusal}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn a_search_fts5_cannot_express_is_refused() {
    let wide = "(a | b) <-> ".repeat(9) + "c";
    for (query, reason) in [
        ("to_tsquery('simple', 'a <2> b')", "<2>"),
        ("to_tsquery('simple', 'a <0> b')", "<0>"),
        ("to_tsquery('simple', 'a:* <-> b')", "prefix"),
        ("to_tsquery('simple', '''a b'':*')", "prefix"),
        ("to_tsquery('simple', 'a <-> !b')", "phrase"),
        ("to_tsquery('simple', '(a & b) <-> c')", "phrase"),
        ("to_tsquery('simple', 'a <-> , <-> b')", "phrase"),
        (&format!("to_tsquery('simple', '{wide}')"), "phrase"),
        ("to_tsquery('simple', a)", "Only string literal arguments"),
    ] {
        let refusal =
            translate(&format!("{SCHEMA}{};", search(query))).expect_err(query).to_string();
        assert!(refusal.contains(reason), "{query}: {refusal}");
    }
}

#[test]
fn a_search_matching_other_rows_than_postgresql_warns() {
    let downgraded = |query: &str| {
        warnings(query)
            .into_iter()
            .filter_map(|warning| {
                match warning {
                    TranslationWarning::LossyDowngrade { construct, from, .. } => {
                        Some((construct, from))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>()
    };
    let expected = |construct: &str, from: &str| vec![(construct.to_owned(), from.to_owned())];
    assert_eq!(downgraded("to_tsquery('simple', 'quick & fox')"), []);
    assert_eq!(
        downgraded("to_tsquery('simple', 'slow | quick-fox')"),
        expected("full-text search word", "quick-fox")
    );
    assert_eq!(
        downgraded("phraseto_tsquery('simple', 'brown fox')"),
        expected("full-text search phrase", "to_tsvector('simple', a || ' ' || b)")
    );
}
