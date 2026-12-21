use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{character_functions, postgres, run_translated::run_translated_with};

diesel::table! {
    observed (id) {
        id -> Integer,
        value -> Nullable<Text>,
    }
}

diesel::table! {
    audit (id) {
        id -> Integer,
        kind -> Text,
        value -> Nullable<Text>,
    }
}

fn values(script: &str) -> Vec<Option<String>> {
    run_translated_with(script, &character_functions::with_functions(Pg2SqliteOptions::default()))
}

#[test]
fn character_defaults_and_generated_columns_store_declared_widths() {
    assert_eq!(
        values(
            "CREATE TABLE characters (
                id INTEGER PRIMARY KEY,
                source TEXT DEFAULT 'ä',
                value CHARACTER(3) DEFAULT ('a' || 'b'),
                single CHARACTER DEFAULT 'x',
                derived CHARACTER(3) GENERATED ALWAYS AS (source) STORED
             );
             INSERT INTO characters (id) VALUES (1);
             SELECT value FROM characters;"
        ),
        vec![Some("ab ".to_string())],
    );
    assert_eq!(
        values(
            "CREATE TABLE characters (
                id INTEGER PRIMARY KEY,
                source TEXT,
                value CHARACTER(3) GENERATED ALWAYS AS (source) STORED
             );
             INSERT INTO characters VALUES (1, 'ä', DEFAULT), (2, NULL, DEFAULT);
             SELECT value FROM characters ORDER BY id;"
        ),
        vec![Some("ä  ".to_string()), None],
    );
}

#[test]
fn added_character_defaults_are_constants_and_future_writes_are_padded() {
    assert_eq!(
        values(
            "CREATE TABLE characters (id INTEGER PRIMARY KEY);
             INSERT INTO characters VALUES (1);
             ALTER TABLE characters ADD COLUMN value CHARACTER(3) DEFAULT ('a' || 'b');
             INSERT INTO characters (id, value) VALUES (2, 'x');
             SELECT value FROM characters ORDER BY id;"
        ),
        vec![Some("ab ".to_string()), Some("x  ".to_string())],
    );
}

#[test]
fn tuple_subquery_assignments_apply_character_storage_coercion() {
    assert_eq!(
        values(
            "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3), other TEXT);
             INSERT INTO characters VALUES (1, 'a', 'initial');
             UPDATE characters SET (value, other) = (SELECT 'xy   ', 'changed') WHERE id = 1;
             SELECT value FROM characters;"
        ),
        vec![Some("xy ".to_string())],
    );
}

#[test]
fn character_sources_lose_padding_when_assigned_to_text() {
    assert_eq!(
        values(
            "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3));
             CREATE TABLE texts (id INTEGER PRIMARY KEY, value TEXT, bounded VARCHAR(3));
             INSERT INTO characters VALUES (1, 'ab'), (2, NULL);
             INSERT INTO texts SELECT id, value, value FROM characters;
             UPDATE texts SET (value, bounded) =
                 (SELECT value, value FROM characters WHERE id = 1) WHERE id = 2;
             SELECT value FROM texts ORDER BY id;"
        ),
        vec![Some("ab".to_string()), Some("ab".to_string())],
    );
}

#[test]
fn conflict_updates_return_padded_character_assignments() {
    assert_eq!(
        values(
            "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3));
             INSERT INTO characters VALUES (1, 'ab');
             INSERT INTO characters VALUES (1, 'xy   ')
                 ON CONFLICT (id) DO UPDATE SET value = EXCLUDED.value
                 RETURNING value;"
        ),
        vec![Some("xy ".to_string())],
    );
}

#[test]
fn physical_normalization_does_not_fire_user_update_triggers() {
    let mut connection = crate::helpers::apply_with_options(
        "CREATE TABLE observed (id INTEGER PRIMARY KEY, value CHARACTER(3));
         CREATE TABLE audit (id SERIAL PRIMARY KEY, kind TEXT NOT NULL, value TEXT);
         CREATE FUNCTION record_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO audit (kind, value) VALUES ('insert', NEW.value);
             RETURN NEW;
         END $$;
         CREATE FUNCTION record_update() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO audit (kind, value) VALUES ('update', NEW.value);
             RETURN NEW;
         END $$;
         CREATE TRIGGER record_insert BEFORE INSERT ON observed
             FOR EACH ROW EXECUTE FUNCTION record_insert();
         CREATE TRIGGER record_update AFTER UPDATE ON observed
             FOR EACH ROW EXECUTE FUNCTION record_update();",
        &character_functions::with_functions(Pg2SqliteOptions::default()),
    )
    .expect("translated trigger setup");
    // Diesel has no pragma builder.
    connection.batch_execute("PRAGMA recursive_triggers = ON").expect("recursive triggers");
    diesel::insert_into(observed::table)
        .values((observed::id.eq(1), observed::value.eq("ab")))
        .execute(&mut connection)
        .expect("raw insert");
    diesel::update(observed::table.find(1))
        .set(observed::value.eq("xy"))
        .execute(&mut connection)
        .expect("raw update");
    let records = audit::table
        .order(audit::id)
        .select((audit::kind, audit::value))
        .load::<(String, Option<String>)>(&mut connection)
        .expect("audit rows");
    assert_eq!(
        records,
        vec![
            ("insert".to_string(), Some("ab".to_string())),
            ("update".to_string(), Some("xy".to_string())),
        ]
    );
    assert_eq!(
        observed::table
            .find(1)
            .select(observed::value)
            .first::<Option<String>>(&mut connection)
            .expect("stored character"),
        Some("xy ".to_string()),
    );
}

#[test]
fn character_ctas_outputs_keep_declared_widths() {
    let mut connection = crate::helpers::apply_with_options(
        "CREATE TABLE observed AS SELECT 1::integer AS id, 'a'::character(3) AS value,
             'a'::varchar(4) AS varying, 1::numeric(5,2) AS amount;",
        &character_functions::with_functions(Pg2SqliteOptions::default()),
    )
    .expect("translated character CTAS");
    diesel::insert_into(observed::table)
        .values((observed::id.eq(2), observed::value.eq("b")))
        .execute(&mut connection)
        .expect("raw CTAS insert");
    assert_eq!(
        observed::table
            .order(observed::id)
            .select(observed::value)
            .load::<Option<String>>(&mut connection)
            .expect("CTAS stored characters"),
        vec![Some("a  ".into()), Some("b  ".into())],
    );
}

#[test]
fn character_ctas_assignments_keep_declared_widths() {
    assert_eq!(
        values(
            "CREATE TABLE characters AS SELECT 1::integer AS id, 'a'::character(3) AS value;
             INSERT INTO characters VALUES (2, 'b');
             UPDATE characters SET value = 'c' WHERE id = 1;
             SELECT value FROM characters ORDER BY id;"
        ),
        vec![Some("c  ".to_string()), Some("b  ".to_string())],
    );
}

#[test]
fn character_view_writes_resolve_new_and_old_columns() {
    assert_eq!(
        values(
            "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3));
             CREATE VIEW shown AS SELECT id, value AS tag FROM characters;
             INSERT INTO shown VALUES (1, 'ab'), (2, 'xy');
             UPDATE shown SET tag = 'c' WHERE id = 2;
             DELETE FROM shown WHERE id = 1;
             SELECT value FROM characters;"
        ),
        vec![Some("c  ".to_string())],
    );
}

fn assert_storage_matches_postgres(setup: &str) {
    let mut connection = postgres::fresh_database();
    // These scripts exercise PostgreSQL DDL and translated assignment syntax.
    postgres::apply(&mut connection, setup).expect("PostgreSQL storage setup");
    let expected = observed::table
        .order(observed::id)
        .select(observed::value)
        .load::<Option<String>>(&mut connection)
        .expect("PostgreSQL stored values");
    assert_eq!(values(&format!("{setup} SELECT value FROM observed ORDER BY id;")), expected,);
}

#[test]
fn character_null_and_typed_defaults_match_postgres() {
    for default in ["NULL", "NULL::character(3)", "character(2) 'a'", "'a'::character(2)"] {
        assert_storage_matches_postgres(&format!(
            "CREATE TABLE observed (id INTEGER PRIMARY KEY, value CHARACTER(3) DEFAULT {default});
             INSERT INTO observed (id) VALUES (1), (2);"
        ));
    }
}

#[test]
fn unbounded_bpchar_and_bare_character_defaults_match_postgres() {
    for spelling in ["bpchar", "pg_catalog.bpchar", "CHARACTER"] {
        assert_storage_matches_postgres(&format!(
            "CREATE TABLE observed (id INTEGER PRIMARY KEY, value {spelling} DEFAULT 'a');
             INSERT INTO observed (id) VALUES (1);
             INSERT INTO observed VALUES (2, 'b');"
        ));
    }
}

#[test]
fn character_defaults_and_generated_values_assigned_to_text_match_postgres() {
    for spelling in ["TEXT", "VARCHAR(4)"] {
        assert_storage_matches_postgres(&format!(
            "CREATE TABLE observed (
                 id INTEGER PRIMARY KEY,
                 value {spelling} DEFAULT character(3) 'a'
             );
             INSERT INTO observed (id) VALUES (1);"
        ));
        assert_storage_matches_postgres(&format!(
            "CREATE TABLE observed (
                 id INTEGER PRIMARY KEY,
                 source CHARACTER(3),
                 value {spelling} GENERATED ALWAYS AS (source) STORED
             );
             INSERT INTO observed (id, source) VALUES (1, 'a'), (2, NULL);
             UPDATE observed SET source = 'b' WHERE id = 1;"
        ));
    }
}

#[test]
fn added_character_columns_preserve_generated_columns() {
    assert_storage_matches_postgres(
        "CREATE TABLE observed (
             id INTEGER PRIMARY KEY,
             source TEXT,
             value CHARACTER(3) GENERATED ALWAYS AS (source) STORED
         );
         INSERT INTO observed (id, source) VALUES (1, 'a');
         ALTER TABLE observed ADD COLUMN extra CHARACTER(2) DEFAULT NULL;
         INSERT INTO observed (id, source, extra) VALUES (2, 'b', 'c');
         UPDATE observed SET source = 'd', extra = 'e' WHERE id = 1;",
    );
}

#[test]
fn character_ctas_with_unknown_literal_outputs_matches_postgres() {
    assert_storage_matches_postgres(
        "CREATE TABLE observed AS
             SELECT 1::integer AS id, character(3) 'a' AS value, 'literal' AS label;
         INSERT INTO observed VALUES (2, 'b', 'another');
         UPDATE observed SET value = 'c' WHERE id = 1;",
    );
}

#[test]
fn schema_qualified_character_view_writes_match_postgres() {
    assert_storage_matches_postgres(
        "CREATE SCHEMA character_views;
         CREATE TABLE observed (id INTEGER PRIMARY KEY, value CHARACTER(3));
         CREATE VIEW character_views.shown AS
             SELECT id, value AS tag FROM observed WHERE id > 0 WITH CASCADED CHECK OPTION;
         INSERT INTO character_views.shown VALUES (1, 'a'), (2, 'b');
         UPDATE character_views.shown SET tag = 'c' WHERE id = 2;
         DELETE FROM character_views.shown WHERE id = 1;",
    );
}

#[test]
fn temporary_character_view_writes_match_postgres() {
    assert_storage_matches_postgres(
        "CREATE TABLE observed (id INTEGER PRIMARY KEY, value CHARACTER(3));
         CREATE TEMP VIEW shown AS
             SELECT id, value AS tag FROM observed WHERE id > 0 WITH CASCADED CHECK OPTION;
         INSERT INTO shown VALUES (1, 'a'), (2, 'b');
         UPDATE shown SET tag = 'c' WHERE id = 2;
         DELETE FROM shown WHERE id = 1;",
    );
}

#[test]
fn policy_table_character_defaults_match_postgres() {
    let setup = "CREATE TABLE observed (
                     id INTEGER PRIMARY KEY,
                     value TEXT DEFAULT character(3) 'a',
                     padded CHARACTER(3) DEFAULT 'b'
                 );
                 ALTER TABLE observed ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY observed_access ON observed USING (true);
                 INSERT INTO observed (id) VALUES (1);";
    let mut connection = postgres::fresh_database();
    // The policy and typed defaults require PostgreSQL DDL.
    postgres::apply(&mut connection, setup).expect("PostgreSQL policy defaults");
    let expected = observed::table
        .select(observed::value)
        .load::<Option<String>>(&mut connection)
        .expect("PostgreSQL default");
    assert_eq!(
        run_translated_with(
            &format!("{setup} SELECT value FROM observed;"),
            &character_functions::with_functions(
                Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
            ),
        ),
        expected,
    );
}

#[test]
fn copy_values_use_character_assignment_coercion() {
    assert_eq!(
        values(
            "CREATE TABLE characters (id INTEGER PRIMARY KEY, value CHARACTER(3));
             COPY characters (id, value) FROM stdin;
1\tab
2\txy   
\\.
             SELECT value FROM characters ORDER BY id;"
        ),
        vec![Some("ab ".to_string()), Some("xy ".to_string())],
    );
}
