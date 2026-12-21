//! Character storage and expression parity.

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use diesel::{pg::PgConnection, prelude::*, sql_types::BigInt, sqlite::SqliteFunctionBehavior};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    character_functions, establish_connection, postgres,
    run_translated::{run_translated_on, run_translated_with},
};

diesel::table! {
    characters (id) {
        id -> Integer,
        value -> Nullable<Text>,
    }
}

diesel::table! {
    character_audit (phase) {
        phase -> Text,
        width -> Integer,
        content -> Text,
    }
}

#[derive(QueryableByName)]
struct CharacterValue {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    value: Option<String>,
}

/// Executes PostgreSQL expression spellings whose translation the typed query
/// DSL cannot exercise.
fn postgres_values(connection: &mut PgConnection, query: &str) -> Vec<Option<String>> {
    diesel::sql_query(query)
        .load::<CharacterValue>(connection)
        .expect("PostgreSQL expression")
        .into_iter()
        .map(|row| row.value)
        .collect()
}

#[derive(Debug, PartialEq, QueryableByName)]
struct CharacterPredicate {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Bool>)]
    value: Option<bool>,
}

#[test]
fn character_in_lists_resolve_variable_comparisons_individually() {
    let setup = "CREATE TABLE characters (id INTEGER, value CHARACTER(3));
                 INSERT INTO characters VALUES (1, 'a');";
    let mut connection = postgres::fresh_database();
    postgres::apply(&mut connection, setup).expect("PostgreSQL character rows");
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    let mut sqlite =
        crate::helpers::apply_with_options(setup, &options).expect("SQLite character rows");
    for expression in [
        "'a '::varchar IN (value, 'b'::character(3))",
        "'a '::varchar IN ((SELECT value), 'b'::character(3))",
        "(SELECT 'a '::varchar IN (characters.value, 'b'::character(3)))",
    ] {
        let query = format!("SELECT ({expression}) AS value FROM characters");
        let translated = pg2sqlite::prelude::Pg2Sqlite::default()
            .sql(&format!("{setup} {query}"))
            .expect("parse predicate")
            .translate_to_sql(&options)
            .expect("translate predicate")
            .into_vec()
            .pop()
            .expect("predicate query");
        assert_eq!(
            diesel::sql_query(translated)
                .load::<CharacterPredicate>(&mut sqlite)
                .expect("SQLite predicate"),
            diesel::sql_query(&query)
                .load::<CharacterPredicate>(&mut connection)
                .expect("PostgreSQL predicate"),
            "{expression}",
        );
    }
}

#[test]
fn character_casts_and_text_consumers_match_postgres() {
    let mut connection = postgres::fresh_database();
    for expression in [
        "'writer'::character(3)",
        "'ab'::character(3)",
        "'äöüß'::character(2)",
        "NULL::character(3)",
        "'writer'::character",
        "CAST('a'::character(3) AS text)",
        "CAST('a'::character(3) AS varchar(3))",
        "'a'::character(3) || 'x'",
        "CASE WHEN true THEN 'a'::character(3) ELSE 'b'::text END",
        "CASE WHEN true THEN 'a'::character(3) ELSE 'b'::varchar END",
        "CASE 'a'::character(3) WHEN 'a '::text THEN 'yes' ELSE 'no' END",
        "CASE 'a'::character(3) WHEN 'a '::varchar THEN 'yes' ELSE 'no' END",
        "CASE 'a '::text WHEN 'a'::character(3) THEN 'yes' ELSE 'no' END",
        "CASE 'a '::varchar WHEN 'a'::character(3) THEN 'yes' ELSE 'no' END",
        "upper('a'::character(3))",
        "length('a'::character(3))::text",
        "octet_length('a'::character(3))::text",
        "('a'::character(2) = 'a '::character(3))::text",
        "('a'::character(2) = 'a '::text)::text",
        "('a '::varchar = 'a'::character(3))::text",
        "('a'::character(3) IS DISTINCT FROM 'a '::text)::text",
        "('a'::character(3) IS NOT DISTINCT FROM 'a '::varchar)::text",
        "('a '::varchar IN ('a'::character(3)))::text",
        "('a '::varchar IN ('a'::character(3), 'b'::character(3)))::text",
        "('a'::character(3) IN ('a '::text, 'b'::text))::text",
        "('a'::character(3) BETWEEN 'a '::varchar AND 'a '::text)::text",
        "('a '::varchar BETWEEN 'a'::character(3) AND 'a'::text)::text",
        "('a'::character(3) LIKE 'a')::text",
        "('a'::character(3) LIKE 'a  ')::text",
    ] {
        let query = format!("SELECT {expression} AS value;");
        assert_eq!(
            run_translated_with(
                &query,
                &character_functions::with_functions(
                    crate::helpers::case_fold_functions::with_functions(Pg2SqliteOptions::default())
                )
            ),
            postgres_values(&mut connection, &query),
            "{expression}"
        );
    }
}

#[test]
fn character_in_lists_preserve_join_and_correlated_scope() {
    let setup = "
        CREATE TABLE characters (id INTEGER, value CHARACTER(3));
        CREATE TABLE character_peers (id INTEGER, value CHARACTER(3));
        INSERT INTO characters VALUES (1, 'a'), (2, 'c'), (3, NULL);
        INSERT INTO character_peers VALUES (1, 'a'), (2, 'b'), (3, NULL);";
    let mut connection = postgres::fresh_database();
    postgres::apply(&mut connection, setup).expect("PostgreSQL character scopes");
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    // Written `SQL` preserves `IN` coercion and scope that the typed DSL cannot
    // express.
    for query in [
        "SELECT ('a '::varchar IN (value, 'b'::character(3), 'c'::character(3)))::text AS value
         FROM characters ORDER BY id",
        "SELECT ('a '::varchar NOT IN (value, 'b'::character(3), 'c'::character(3)))::text AS value
         FROM characters ORDER BY id",
        "SELECT ('a '::varchar IN (character_peers.value, 'b'::character(3)))::text AS value
         FROM characters JOIN character_peers ON characters.id = character_peers.id
         ORDER BY characters.id",
        "SELECT ('a '::varchar IN
             (characters.value, character_peers.value, 'b'::character(3)))::text AS value
         FROM characters JOIN character_peers ON characters.id = character_peers.id
         ORDER BY characters.id",
        "SELECT ('a '::varchar IN (character_peers.value, 'b'::character(3)))::text AS value
         FROM (characters JOIN character_peers ON characters.id = character_peers.id)
         ORDER BY characters.id",
        "SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
         FROM characters JOIN character_peers USING (id, value) ORDER BY id",
        "SELECT (SELECT ('a '::varchar IN
             (characters.value, 'b'::character(3), 'c'::character(3)))::text
             FROM character_peers WHERE character_peers.id = characters.id) AS value
         FROM characters ORDER BY id",
        "(SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
          FROM characters WHERE id = 1)",
        "SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
         FROM characters WHERE id = 1
         UNION ALL
         SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
         FROM character_peers WHERE id = 1",
        "(SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
          FROM characters WHERE id = 1)
         UNION ALL
         (SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
          FROM character_peers WHERE id = 1)",
        "(SELECT 'false'::text AS value)
         UNION ALL
         SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
         FROM characters WHERE id = 1",
        "SELECT 'false'::text AS value
         UNION ALL VALUES ('false'::text)
         UNION ALL
         SELECT ('a '::varchar IN (value, 'b'::character(3)))::text AS value
         FROM characters WHERE id = 1",
    ] {
        assert_eq!(
            run_translated_with(&format!("{setup}{query}"), &options),
            postgres_values(&mut connection, query),
            "{query}",
        );
    }
}

#[test]
fn character_in_lists_reject_unresolved_references() {
    let setup = "
        CREATE TABLE characters (id INTEGER, value CHARACTER(3));
        CREATE TABLE character_peers (id INTEGER, value CHARACTER(3));";
    let mut connection = postgres::fresh_database();
    postgres::apply(&mut connection, setup).expect("PostgreSQL character references");
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    // Unresolved references cannot be represented by the typed query DSL.
    for query in [
        "SELECT 'a'::character(3) IN (missing, 'b') FROM characters",
        "SELECT 'a'::character(3) IN (value, 'b')
         FROM characters CROSS JOIN character_peers",
    ] {
        assert!(diesel::sql_query(query).execute(&mut connection).is_err(), "{query}");
        assert!(
            pg2sqlite::prelude::Pg2Sqlite::default()
                .sql(&format!("{setup}{query}"))
                .expect("parse unresolved character reference")
                .translate_to_sql(&options)
                .is_err(),
            "{query}",
        );
    }
}

#[test]
fn character_trim_sets_and_text_between_bounds_match_postgres() {
    let mut connection = postgres::fresh_database();
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    for expression in [
        "trim('xyabcxy'::character(10), 'xy'::character(4))",
        "trim(leading from 'xyabcxy'::character(10), 'xy'::character(4))",
        "trim(trailing from 'xyabcxy'::character(10), 'xy'::character(4))",
        "trim(both from 'xyabcxy'::character(10), 'xy'::character(4))",
        "('a '::text BETWEEN 'a'::character(3) AND 'a'::character(3))::text",
        "('a'::text BETWEEN 'a'::character(3) AND 'a'::character(3))::text",
        "('a '::text NOT BETWEEN 'a'::character(3) AND 'a'::character(3))::text",
        "(NULL::text BETWEEN 'a'::character(3) AND 'a'::character(3))::text",
    ] {
        let query = format!("SELECT {expression} AS value");
        assert_eq!(
            run_translated_with(&query, &options),
            postgres_values(&mut connection, &query),
            "{expression}",
        );
    }
}

#[test]
fn character_tuple_assignments_and_update_predicates_match_postgres() {
    let setup = "
        CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3), content TEXT);
        INSERT INTO characters VALUES (1, 'a', 'old'), (2, 'b', 'old'), (3, NULL, 'old');";
    let mut connection = postgres::fresh_database();
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    // Tuple assignments and mixed-type `IN` lists require their PostgreSQL
    // syntax.
    for update in [
        "UPDATE characters SET (content, value) = (value, 'xy');",
        "UPDATE characters SET (content, value) = (SELECT value, 'xy');",
        "UPDATE characters SET content = 'matched'
         WHERE 'a '::varchar IN (value, 'c'::character(3), 'd'::character(3));",
        "UPDATE characters SET content = 'matched'
         WHERE 'a '::varchar NOT IN (value, 'c'::character(3), 'd'::character(3));",
    ] {
        postgres::apply(&mut connection, "DROP TABLE IF EXISTS characters;")
            .expect("reset PostgreSQL character assignments");
        postgres::apply(&mut connection, setup).expect("PostgreSQL character assignments");
        postgres::apply(&mut connection, update).expect("PostgreSQL character update");
        let query = "SELECT content || ':' || value::text AS value FROM characters ORDER BY id";
        assert_eq!(
            run_translated_with(&format!("{setup}{update}{query}"), &options),
            postgres_values(&mut connection, query),
            "{update}",
        );
    }
}

#[test]
fn character_tuple_assignments_reject_invalid_values_and_references() {
    let setup = "
        CREATE TABLE characters (
            id INTEGER PRIMARY KEY, value CHARACTER(3), content TEXT, identifier UUID
        );
        INSERT INTO characters (id, value) VALUES (1, 'a');";
    let mut connection = postgres::fresh_database();
    postgres::apply(&mut connection, setup).expect("PostgreSQL tuple rejection setup");
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    // Invalid tuple assignments require syntax unavailable in the typed DSL.
    for update in [
        "UPDATE characters SET (identifier, value) = (SELECT 'invalid-uuid', 'x');",
        "UPDATE characters SET (content, value) = (missing, 'x');",
        "UPDATE characters SET (content, value) = (TRIM(1), 'x');",
    ] {
        assert!(postgres::apply(&mut connection, update).is_err(), "{update}");
        assert!(
            pg2sqlite::prelude::Pg2Sqlite::default()
                .sql(&format!("{setup}{update}"))
                .expect("parse invalid tuple assignment")
                .translate_to_sql(&options)
                .is_err(),
            "{update}",
        );
    }
}

#[test]
fn character_tuple_assignments_refuse_postgres_array_parameters() {
    let setup = "
        CREATE TABLE characters (
            id INTEGER PRIMARY KEY, value CHARACTER(3), numbers INTEGER[]
        );
        INSERT INTO characters (id, value) VALUES (1, 'a');";
    let update = "UPDATE characters SET (numbers, value) = (SELECT $1, 'x');";
    let mut connection = postgres::fresh_database();
    postgres::apply(&mut connection, setup).expect("PostgreSQL array parameter setup");
    postgres::apply(
        &mut connection,
        &format!(
            "PREPARE assign_numbers(INTEGER[]) AS {update} EXECUTE assign_numbers('{{1,2}}');"
        ),
    )
    .expect("PostgreSQL array parameter assignment");
    assert_eq!(
        postgres_values(&mut connection, "SELECT numbers::text AS value FROM characters"),
        [Some("{1,2}".to_owned())],
    );
    let options = character_functions::with_functions(
        Pg2SqliteOptions::default()
            .with_array_representation(pg2sqlite::prelude::ArrayRepresentation::Json),
    );
    let error = pg2sqlite::prelude::Pg2Sqlite::default()
        .sql(&format!("{setup}{update}"))
        .expect("parse array parameter assignment")
        .translate_to_sql(&options)
        .expect_err("PostgreSQL array text requires client conversion");
    assert!(error.to_string().contains("a bound parameter in an array column"), "{error}");
}

#[test]
fn character_tuple_assignments_refuse_duplicating_volatile_temporal_values() {
    let setup = "
        CREATE TABLE characters (
            id INTEGER PRIMARY KEY, value CHARACTER(3), recorded TIMESTAMP(3)
        );
        INSERT INTO characters (id, value) VALUES (1, 'a');";
    let update = "UPDATE characters SET (recorded, value) = (clock_timestamp(), 'x');";
    let mut connection = postgres::fresh_database();
    postgres::apply(&mut connection, &format!("{setup}{update}"))
        .expect("PostgreSQL volatile timestamp assignment");
    assert_eq!(
        postgres_values(&mut connection, "SELECT value::text AS value FROM characters"),
        [Some("x".to_owned())],
    );
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    let error = pg2sqlite::prelude::Pg2Sqlite::default()
        .sql(&format!("{setup}{update}"))
        .expect("parse volatile timestamp assignment")
        .translate_to_sql(&options)
        .expect_err("temporal rounding must not duplicate a volatile value");
    assert!(
        error.to_string().contains("rounding a temporal value to its declared precision"),
        "{error}",
    );
}

#[test]
fn raw_character_writes_are_normalized_and_reject_nonspace_overflow() {
    let mut connection = establish_connection();
    let options = character_functions::with_functions(Pg2SqliteOptions::default());
    run_translated_on(
        &mut connection,
        "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3) UNIQUE);
         SELECT value FROM characters;",
        &options,
        &[],
    );
    diesel::sql_query("PRAGMA recursive_triggers = ON")
        .execute(&mut connection)
        .expect("enable recursive triggers");
    diesel::insert_into(characters::table)
        .values((characters::id.eq(1), characters::value.eq("ab")))
        .execute(&mut connection)
        .expect("insert raw character");
    assert_eq!(
        characters::table
            .select(characters::value)
            .first::<Option<String>>(&mut connection)
            .unwrap(),
        Some("ab ".to_owned())
    );
    diesel::update(characters::table)
        .set(characters::value.eq("xy   "))
        .execute(&mut connection)
        .expect("discard excess spaces");
    assert_eq!(
        characters::table
            .select(characters::value)
            .first::<Option<String>>(&mut connection)
            .unwrap(),
        Some("xy ".to_owned())
    );
    let error = diesel::update(characters::table)
        .set(characters::value.eq("abcd"))
        .execute(&mut connection)
        .expect_err("reject nonspace overflow");
    assert!(error.to_string().contains("value too long for type character(3)"));
    assert_eq!(
        characters::table
            .select(characters::value)
            .first::<Option<String>>(&mut connection)
            .unwrap(),
        Some("xy ".to_owned())
    );
    diesel::insert_into(characters::table)
        .values((characters::id.eq(2), characters::value.eq("xy  ")))
        .execute(&mut connection)
        .expect_err("unique character values ignore trailing spaces");
}

#[test]
fn emitted_character_triggers_observe_normalized_raw_writes_once() {
    let mut setup = String::from(
        "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3));
         CREATE TABLE character_audit (phase TEXT, width INTEGER, content TEXT);",
    );
    for (phase, timing, event) in [
        ("before_insert", "BEFORE", "INSERT"),
        ("after_insert", "AFTER", "INSERT"),
        ("before_update", "BEFORE", "UPDATE"),
        ("after_update", "AFTER", "UPDATE"),
    ] {
        use core::fmt::Write as _;
        write!(
            setup,
            "CREATE FUNCTION {phase}() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO character_audit VALUES
                     ('{phase}', octet_length(NEW.value), NEW.value::text);
                 RETURN NEW;
             END $$;
             CREATE TRIGGER {phase} {timing} {event} ON characters
             FOR EACH ROW WHEN (octet_length(NEW.value) = 3)
             EXECUTE FUNCTION {phase}();"
        )
        .expect("write trigger definition");
    }
    let mut postgres_connection = postgres::fresh_database();
    postgres::apply(&mut postgres_connection, &setup).expect("PostgreSQL trigger setup");
    postgres::apply(
        &mut postgres_connection,
        "INSERT INTO characters VALUES (1, 'ab'); UPDATE characters SET value = 'xy';",
    )
    .expect("PostgreSQL writes");
    let expected = postgres_values(
        &mut postgres_connection,
        "SELECT phase || ':' || width::text || ':' || content AS value
         FROM character_audit ORDER BY phase;",
    );
    let mut connection = establish_connection();
    run_translated_on(
        &mut connection,
        &format!("{setup} SELECT value FROM characters;"),
        &character_functions::with_functions(Pg2SqliteOptions::default()),
        &[],
    );
    diesel::sql_query("PRAGMA recursive_triggers = ON")
        .execute(&mut connection)
        .expect("enable recursive triggers");
    diesel::insert_into(characters::table)
        .values((characters::id.eq(1), characters::value.eq("ab")))
        .execute(&mut connection)
        .expect("raw insert");
    diesel::update(characters::table)
        .set(characters::value.eq("xy"))
        .execute(&mut connection)
        .expect("raw update");
    let actual = character_audit::table
        .select((character_audit::phase, character_audit::width, character_audit::content))
        .order(character_audit::phase)
        .load::<(String, i32, String)>(&mut connection)
        .expect("audit rows")
        .into_iter()
        .map(|(phase, width, content)| Some(format!("{phase}:{width}:{content}")))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

#[test]
fn nullable_volatile_character_defaults_and_assignments_run_once_per_row() {
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = Arc::clone(&calls);
    let mut connection = establish_connection();
    connection
        .register_noarg_sql_function::<BigInt, i64, _>(
            "random",
            SqliteFunctionBehavior::empty(),
            move || {
                if callback_calls.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) {
                    0
                } else {
                    i64::MAX
                }
            },
        )
        .expect("register volatile input");
    let source = "
        CREATE TABLE characters (
            id INTEGER PRIMARY KEY,
            value CHARACTER(3) DEFAULT (CASE WHEN random() > 0.5 THEN 'a' ELSE NULL END)
        );
        INSERT INTO characters (id) VALUES (1), (2), (3), (4);
        UPDATE characters SET value = CASE WHEN random() > 0.5 THEN 'b' ELSE NULL END;
        SELECT value FROM characters ORDER BY id;";
    let values = run_translated_on(
        &mut connection,
        source,
        &character_functions::with_functions(Pg2SqliteOptions::default()),
        &[],
    );
    assert_eq!(calls.load(Ordering::Relaxed), 8);
    assert_eq!(values, [None, Some("b  ".to_owned()), None, Some("b  ".to_owned())]);
}

#[test]
fn translated_character_writes_return_postgres_values() {
    let mut connection = postgres::fresh_database();
    let setup = "
        CREATE TABLE characters (
            id INTEGER PRIMARY KEY,
            value CHARACTER(3) DEFAULT 'ab'
        );
        INSERT INTO characters VALUES (1, 'old');
        CREATE VIEW character_view AS SELECT id, value FROM characters;";
    for statement in [
        "INSERT INTO characters (id) VALUES (2) RETURNING value;",
        "INSERT INTO characters VALUES (2, 'ab') RETURNING value;",
        "INSERT INTO characters SELECT 2, 'ab'::text RETURNING value;",
        "INSERT INTO characters VALUES (1, 'xy   ')
         ON CONFLICT (id) DO UPDATE SET value = EXCLUDED.value RETURNING value;",
        "UPDATE characters SET value = 'xy   ' WHERE id = 1 RETURNING value;",
        "INSERT INTO character_view VALUES (2, 'ab') RETURNING value;",
    ] {
        postgres::apply(&mut connection, "DROP TABLE IF EXISTS characters CASCADE;")
            .expect("reset PostgreSQL table");
        postgres::apply(&mut connection, setup).expect("PostgreSQL write setup");
        assert_eq!(
            run_translated_with(
                &format!("{setup}{statement}"),
                &character_functions::with_functions(Pg2SqliteOptions::default()),
            ),
            postgres_values(&mut connection, statement),
            "{statement}",
        );
    }
}

#[test]
fn character_storage_and_updates_match_postgres() {
    let mut connection = postgres::fresh_database();
    let setup = "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3));
                 INSERT INTO characters VALUES (1, 'ab'), (2, 'abc   '), (3, NULL), (4, 'äö');";
    postgres::apply(&mut connection, setup).expect("PostgreSQL setup");
    let query = "SELECT value FROM characters ORDER BY id;";
    assert_eq!(
        run_translated_with(
            &format!("{setup}{query}"),
            &character_functions::with_functions(Pg2SqliteOptions::default())
        ),
        postgres_values(&mut connection, query)
    );
    let update = "UPDATE characters SET value = 'xy   ' WHERE id = 1;";
    postgres::apply(&mut connection, update).expect("PostgreSQL update");
    assert_eq!(
        run_translated_with(
            &format!("{setup}{update}{query}"),
            &character_functions::with_functions(Pg2SqliteOptions::default())
        ),
        postgres_values(&mut connection, query)
    );
}
