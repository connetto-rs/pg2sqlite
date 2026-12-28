//! Parity for a full-text phrase running from one searched column into the
//! next.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{prelude::Pg2SqliteOptions, warnings::TranslationWarning};

use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

/// Two tables of the same columns, `notes` keyed by its rowid and `tags` by a
/// text.
const SCHEMA: &str = r#"
CREATE TABLE notes (id INT PRIMARY KEY, a TEXT, "B ""b" TEXT NOT NULL, c TEXT NOT NULL);
CREATE INDEX notes_search ON notes
    USING GIN (to_tsvector('simple', a || ' ' || "B ""b" || ' ' || c));
CREATE INDEX notes_english ON notes
    USING GIN (to_tsvector('english', a), to_tsvector('english', c));
CREATE TABLE tags (id TEXT PRIMARY KEY, a TEXT, "B ""b" TEXT NOT NULL, c TEXT NOT NULL);
CREATE INDEX tags_search ON tags
    USING GIN (to_tsvector('simple', a || ' ' || "B ""b" || ' ' || c));
"#;

diesel::table! {
    notes (id) {
        id -> Integer,
        a -> Nullable<Text>,
        #[sql_name = "B \"b"]
        b -> Text,
        c -> Text,
    }
}

diesel::table! {
    tags (id) {
        id -> Text,
        a -> Nullable<Text>,
        #[sql_name = "B \"b"]
        b -> Text,
        c -> Text,
    }
}

const ROWS: [(i32, Option<&str>, &str, &str); 12] = [
    (1, Some("the quick"), "brown fox", "jumps"),
    (2, Some("quick the"), "brown", "fox"),
    (3, Some("quick"), "", "brown fox"),
    (4, Some("quick"), "brown", "fox jumps"),
    (5, Some("fox"), "quick", "brown"),
    (6, Some("quick brown fox"), "hen", "hen"),
    (7, Some("brown"), "fox", "quick"),
    (8, None, "quick", "brown"),
    (9, Some(""), "Quick, ", " (brown) foxes"),
    (10, Some("gone quick"), "gone", "gone"),
    (11, Some("quick"), "brown", "fox"),
    (12, Some("quick-fox"), "jumps", "generally speaking"),
];

/// Writes the rows, then moves the text of one and deletes another. The diesel
/// is the same either way, but each connection type needs its own copy.
macro_rules! seed {
    ($name:ident, $connection:ty) => {
        fn $name(connection: &mut $connection) {
            for (id, a, b, c) in ROWS {
                diesel::insert_into(notes::table)
                    .values((notes::id.eq(id), notes::a.eq(a), notes::b.eq(b), notes::c.eq(c)))
                    .execute(connection)
                    .expect("seed notes");
                diesel::insert_into(tags::table)
                    .values((
                        tags::id.eq(id.to_string()),
                        tags::a.eq(a),
                        tags::b.eq(b),
                        tags::c.eq(c),
                    ))
                    .execute(connection)
                    .expect("seed tags");
            }
            diesel::update(notes::table.find(10))
                .set((notes::b.eq("brown"), notes::a.eq("slow quick")))
                .execute(connection)
                .expect("update notes");
            diesel::update(tags::table.find("10"))
                .set((tags::b.eq("brown"), tags::a.eq("slow quick")))
                .execute(connection)
                .expect("update tags");
            diesel::delete(notes::table.find(11)).execute(connection).expect("delete notes");
            diesel::delete(tags::table.find("11")).execute(connection).expect("delete tags");
        }
    };
}

seed!(seed_postgres, PgConnection);
seed!(seed_sqlite, SqliteConnection);

#[derive(QueryableByName, PartialEq, Eq, Debug)]
struct Found {
    #[diesel(sql_type = diesel::sql_types::Text)]
    id: String,
}

fn search(table: &str, configuration: &str, document: &str, query: &str) -> String {
    format!(
        "SELECT CAST(id AS TEXT) AS id FROM {table} WHERE to_tsvector('{configuration}', \
         {document}) @@ to_tsquery('{configuration}', '{query}') ORDER BY 1"
    )
}

#[test]
fn a_phrase_runs_from_one_column_into_the_next() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("create the PostgreSQL tables");
    seed_postgres(postgres.connection());

    let mut searches = Vec::new();
    for table in ["notes", "tags"] {
        for document in [
            r#"a || ' ' || "B ""b" || ' ' || c"#,
            r#"a || ' ' || "B ""b""#,
            r#"c || ' ' || "B ""b" || ' ' || a"#,
            "a || ' ' || c",
            "a || ' ' || a",
            "lower(a || '\n') || ((\"B \"\"b\"))::text || ' ' || C",
        ] {
            for query in [
                "quick <-> brown",
                "quick <-> brown <-> fox",
                "quick <-> brown <-> fox <-> jumps",
                "quick <-> bro:*",
                "brown <-> fo:*",
                "quick <-> quick",
                "(slow | the) <-> quick <-> brown",
                "quick <-> (brown | hen)",
                "!(quick <-> brown)",
                "fox & !(quick <-> brown)",
                "fox & (quick <-> brown)",
                "(quick <-> brown) | hen",
                "quick-fox <-> jumps",
                "quick-fox",
            ] {
                searches.push(search(table, "simple", document, query));
            }
        }
    }
    for query in ["quick <-> foxes", "quick <-> brown", "fox <-> general", "jumps <-> the"] {
        searches.push(search("notes", "english", "a || ' ' || c", query));
    }
    // Hundreds of ways to split the phrase.
    let long = format!("hen | {}", ["quick"; 20].join(" <-> "));
    searches.push(search("notes", "simple", r#"a || ' ' || "B ""b" || ' ' || c"#, &long));

    // One batch, since each one reads a server's catalog of its own.
    let mut statements = BothCatalogs::default()
        .sql(&format!("{SCHEMA}{};", searches.join(";\n")))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("the searches translate")
        .into_vec();
    let translations = statements.split_off(statements.len() - searches.len());
    let mut sqlite = establish_connection();
    for statement in statements {
        // Translator output, which has no typed form.
        diesel::sql_query(&statement)
            .execute(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    seed_sqlite(&mut sqlite);

    let mut mismatches = Vec::new();
    for (search, translated) in searches.iter().zip(translations) {
        // `@@` and `to_tsquery` have no typed form.
        let expected = diesel::sql_query(search)
            .load::<Found>(postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {search}: {error}"));
        let actual = diesel::sql_query(&translated).load::<Found>(&mut sqlite);
        if !matches!(&actual, Ok(actual) if *actual == expected) {
            mismatches.push(format!(
                "{search}\n  postgres: {expected:?}\n  sqlite:   {actual:?}\n  {translated}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn a_phrase_that_may_be_missed_between_columns_warns() {
    let warns = |document: &str, query: &str| {
        let search = search("notes", "simple", document, query);
        BothCatalogs::default()
            .sql(&format!("{SCHEMA}{search};"))
            .expect("parse")
            .translate_with_report(&Pg2SqliteOptions::default())
            .expect("translate")
            .warnings
            .iter()
            .any(|warning| {
                matches!(warning, TranslationWarning::LossyDowngrade { construct, .. }
                    if construct == "full-text search phrase")
            })
    };
    let long = ["word"; 20].join(" <-> ");
    let every = r#"a || ' ' || "B ""b" || ' ' || c"#;
    assert!(!warns(every, "quick <-> brown"));
    assert!(warns("a || c", "quick <-> brown"));
    assert!(!warns("a || c", "quick & brown"));
    assert!(!warns("a", "quick <-> brown"));
    assert!(!warns(every, &long));
    let longer = ["word"; 40].join(" <-> ");
    assert!(warns(every, &longer));
}
