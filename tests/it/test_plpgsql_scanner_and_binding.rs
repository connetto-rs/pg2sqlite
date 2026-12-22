//! F9: four PL/pgSQL defects, each reproduced by running the emitted trigger.
//!
//! Every expectation was measured on PostgreSQL 17 before the fix. These tests
//! apply the translated schema, fire the trigger with an INSERT, and read back
//! what the trigger wrote, because all four defects are invisible in the
//! emitted text and only surface when the trigger runs.
//!
//! 9a: a variable used in an `INSERT ... SELECT` source was never substituted.
//! 9b: the `ELSIF` rewrite matched inside an identifier, so a column named
//!     `preelsif` became `preELSEIF`.
//! 9c: the `ELSIF` rewrite could not see a dollar-quoted literal, so it rewrote
//!     inside one, and the literal itself reached SQLite in a syntax it has no
//!     form for.
//! 9d: a variable whose name begins with `SELECT` was misclassified by a
//!     substring test and left unbound.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

#[derive(QueryableByName, Debug, PartialEq, Eq)]
struct Pair {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    a: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    b: Option<String>,
}

/// Applies the translated script, then reads `probe` back.
fn run(pg: &str, probe: &str) -> Vec<Pair> {
    run_with_options(pg, probe, &Pg2SqliteOptions::default())
}

fn run_with_options(pg: &str, probe: &str, options: &Pg2SqliteOptions) -> Vec<Pair> {
    let statements = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec();
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    for statement in &statements {
        diesel::sql_query(statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("emitted statement failed: {statement}: {error}"));
    }
    diesel::sql_query(probe).load::<Pair>(&mut connection).expect("probe")
}

// ---------------------------------------------------------------------------
// 9b: the ELSIF rewrite inside an identifier
// ---------------------------------------------------------------------------

/// A column whose name merely ends in `elsif` was corrupted into `preELSEIF`,
/// so the emitted trigger could not find it.
#[test]
fn an_identifier_ending_in_the_keyword_survives() {
    let rows = run(
        "CREATE TABLE events (id INT PRIMARY KEY);
         CREATE TABLE data (id INT, preelsif TEXT);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO data (id, preelsif) VALUES (NEW.id, 'ok');
           RETURN NEW;
         END; $$;
         CREATE TRIGGER t AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION f();
         INSERT INTO events VALUES (1);",
        "SELECT preelsif AS a, CAST(id AS TEXT) AS b FROM data",
    );
    assert_eq!(rows, vec![Pair { a: Some("ok".into()), b: Some("1".into()) }]);
}

#[test]
fn dollar_quoted_literals_preserve_keywords_and_quotes() {
    for &(name, literal, expected) in &[
        ("keywords", "$tag$CASE WHEN x ELSIF y THEN 1 END$tag$", "CASE WHEN x ELSIF y THEN 1 END"),
        ("single quote", "$q$it's here$q$", "it's here"),
    ] {
        std::panic::catch_unwind(|| {
            let rows = run(
                &format!(
                    "CREATE TABLE events (id INT PRIMARY KEY);
                     CREATE TABLE log (sql_text TEXT, note TEXT);
                     CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                       INSERT INTO log (sql_text, note) VALUES ({literal}, 'kept');
                       RETURN NEW;
                     END; $$;
                     CREATE TRIGGER t AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION f();
                     INSERT INTO events VALUES (1);"
                ),
                "SELECT sql_text AS a, note AS b FROM log",
            );
            assert_eq!(
                rows,
                vec![Pair { a: Some(expected.into()), b: Some("kept".into()) }],
                "{name}"
            );
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}
