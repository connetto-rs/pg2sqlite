//! Parity for the text search configuration a full-text search reads in.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

const TABLE: &str = "CREATE TABLE c (id INT PRIMARY KEY, body TEXT);";

const INDEXES: &str = "
CREATE INDEX c_simple ON c USING GIN (to_tsvector('simple', body));
CREATE INDEX c_english ON c USING GIN (to_tsvector('english', body));
";

diesel::table! {
    c (id) {
        id -> Integer,
        body -> Text,
    }
}

/// Writes the rows. The diesel is the same either way, but each connection
/// type needs its own copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            let bodies = [
                "the dogs of war",
                "dog war",
                "caf\u{e9}",
                "cafe",
                "running",
                "The Dog",
                "the",
                "war of dogs",
                "a cat and dogs",
                "dog the cat",
                "runs",
                "dog cat",
            ];
            let rows: Vec<_> =
                (1..).zip(bodies).map(|(id, body)| (c::id.eq(id), c::body.eq(body))).collect();
            diesel::insert_into(c::table).values(&rows).execute(connection).expect("seed");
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

fn search(vector: &str, query: &str) -> String {
    format!("SELECT id FROM c WHERE {vector} @@ {query} ORDER BY id")
}

fn translate(source: &str) -> Result<Vec<String>, Error> {
    Ok(BothCatalogs::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())?
        .into_vec())
}

#[test]
fn a_search_reads_words_in_its_configuration() {
    let schema = format!("{TABLE}{INDEXES}");
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), &schema).expect("create the PostgreSQL table");
    seed_postgres(postgres.connection());
    let mut sqlite = establish_connection();
    for statement in translate(&schema).expect("the schema translates") {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);

    let texts = [
        "dog",
        "dogs",
        "run",
        "running",
        "caf\u{e9}",
        "cafe",
        "the",
        "The",
        "THE | dog",
        "the & dog",
        "the | dog",
        "!the & dog",
        "dog & !the",
        "dog <-> the",
        "the <-> dog",
        "!the",
        "the:*",
        "ca:*",
        "the & of",
        "(the | dog) <-> cat",
        "dog <-> cat",
        "!dog",
        "!(the & dog)",
        "war | the & cat",
    ];
    let mut searches: Vec<String> = Vec::new();
    for configuration in ["simple", "english"] {
        let vector = format!("to_tsvector('{configuration}', body)");
        for text in texts {
            searches.push(search(&vector, &format!("to_tsquery('{configuration}', '{text}')")));
        }
        for text in ["the dogs", "war of", "of war", "dog war", "the of"] {
            for function in ["plainto_tsquery", "phraseto_tsquery"] {
                searches.push(search(&vector, &format!("{function}('{configuration}', '{text}')")));
            }
        }
    }
    // Spellings of a configuration, and calls naming none.
    searches.extend([
        search("to_tsvector('English', body)", "to_tsquery('pg_catalog.english', 'dogs')"),
        search("to_tsvector('simple'::regconfig, body)", "to_tsquery('\"simple\"', 'dogs')"),
        search("to_tsvector('english', body)", "plainto_tsquery('english', 'the dogs of war')"),
        search("to_tsvector(body)", "to_tsquery('dogs')"),
        search("to_tsvector('english', body)", "to_tsquery('dogs')"),
    ]);

    let mut mismatches = Vec::new();
    for search in &searches {
        // `@@` and the search functions have no typed form.
        let expected = diesel::sql_query(search)
            .load::<Found>(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {search}: {error}"));
        let answer = translate(&format!("{schema}{search};")).map(|mut statements| {
            let translated = statements.pop().expect("the search is emitted");
            (diesel::sql_query(&translated).load::<Found>(&mut sqlite), translated)
        });
        if !matches!(&answer, Ok((Ok(actual), _)) if *actual == expected) {
            mismatches.push(format!("{search}\n  postgres: {expected:?}\n  sqlite:   {answer:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn a_configuration_fts5_cannot_stand_for_is_refused() {
    let english = "CREATE INDEX c_e ON c USING GIN (to_tsvector('english', body));";
    let both = |vector: &str, query: &str| format!("{english}{};", search(vector, query));
    for (statements, reason) in [
        (
            "CREATE INDEX c_f ON c USING GIN (to_tsvector('french', body));".to_owned(),
            "'simple' and 'english' alone",
        ),
        (
            "CREATE INDEX c_m ON c USING GIN (to_tsvector('simple', body), \
             to_tsvector('english', body));"
                .to_owned(),
            "one tokenizer",
        ),
        (
            both("to_tsvector('french', body)", "to_tsquery('french', 'chien')"),
            "'simple' and 'english' alone",
        ),
        (both("to_tsvector('\"English\"', body)", "to_tsquery('english', 'dog')"), "alone"),
        (both("to_tsvector('english', body)", "to_tsquery('simple', 'dog')"), "two configurations"),
        (both("to_tsvector('simple', body)", "to_tsquery('simple', 'dog')"), "c_e"),
        (
            both("to_tsvector('english', body)", "to_tsquery('english', 'dog <-> the <-> cat')"),
            "<2>",
        ),
        (both("to_tsvector('english', body)", "phraseto_tsquery('english', 'dogs of war')"), "<2>"),
    ] {
        // PostgreSQL rejects the name `"English"` itself.
        let refusal = Pg2Sqlite::default()
            .sql(&format!("{TABLE}{statements}"))
            .expect("parse")
            .translate(&Pg2SqliteOptions::default())
            .expect_err(&statements)
            .to_string();
        assert!(refusal.contains(reason), "{statements}: {refusal}");
    }
}

#[test]
fn a_call_naming_no_configuration_is_refused_once_a_role_sets_one() {
    let refusal = Pg2Sqlite::default()
        .sql(&format!(
            "{TABLE}{INDEXES}CREATE ROLE reader;
             ALTER ROLE reader SET default_text_search_config = 'simple';
             {};",
            search("to_tsvector(body)", "to_tsquery('dogs')")
        ))
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the role decides the configuration")
        .to_string();
    assert!(refusal.contains("default_text_search_config"), "{refusal}");
}

#[test]
fn an_english_search_warns_of_the_other_rows_it_finds() {
    let warned = |construct: &str, configuration: &str, text: &str| {
        BothCatalogs::default()
            .sql(&format!(
                "{TABLE}{INDEXES}{};",
                search(
                    &format!("to_tsvector('{configuration}', body)"),
                    &format!("to_tsquery('{configuration}', '{text}')")
                )
            ))
            .expect("parse")
            .translate_with_report(&Pg2SqliteOptions::default())
            .expect("translate")
            .warnings
            .iter()
            .filter(|warning| {
                matches!(warning, TranslationWarning::LossyDowngrade { construct: found, .. }
                    if found == construct)
            })
            .count()
    };
    for (construct, configuration, text, expected) in [
        ("full-text search stemming", "english", "generally", 1),
        ("full-text search stemming", "english", "the", 0),
        ("full-text search stemming", "simple", "generally", 0),
        ("full-text search prefix", "english", "Th:*", 1),
        ("full-text search prefix", "english", "prog:*", 0),
        ("full-text search prefix", "english", "the:*", 0),
        ("full-text search prefix", "english", "th", 0),
        ("full-text search prefix", "simple", "th:*", 0),
    ] {
        assert_eq!(warned(construct, configuration, text), expected, "{configuration} {text}");
    }
}
