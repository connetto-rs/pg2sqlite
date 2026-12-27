//! A policy or a query comparing a computed value with a string literal holds
//! for the rows and callers PostgreSQL holds it for, the literal written with
//! its cast or bare.

use std::fmt::Write as _;

use diesel::RunQueryDsl;
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};

use crate::helpers::{
    acting::ActingAs,
    apply_translated_ddl,
    deployment::{caller, deployment},
    establish_connection, set_session_user_id, translate_statements,
};

const ALLOWED: &str = "f7d8be13-2a72-5104-bd02-7a5964737a91";
const OTHER: &str = "f7d8be13-2a72-5104-bd02-7a5964737a92";
const CALLER: &str = "NULLIF(current_setting('app.user_id', true), '')::uuid";

#[derive(diesel::QueryableByName)]
struct Id {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_deployment(deployment(["member"], [caller("app.user_id", "uuid")]))
        .acting_as("member")
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
}

/// Each condition with whether it holds for `ALLOWED` and for `OTHER`.
fn conditions() -> Vec<(String, bool, bool)> {
    let mut conditions = Vec::new();
    for literal in [format!("'{ALLOWED}'::uuid"), format!("'{ALLOWED}'")] {
        for (condition, allowed, other) in [
            (format!("{CALLER} = {literal}"), true, false),
            (format!("{literal} = {CALLER}"), true, false),
            (format!("{CALLER} <> {literal}"), false, true),
            (format!("{literal} <> {CALLER}"), false, true),
            (format!("{CALLER} <= {literal}"), true, false),
            (format!("{CALLER} > {literal}"), false, true),
            (format!("{CALLER} IS DISTINCT FROM {literal}"), false, true),
            (format!("{CALLER} IS NOT DISTINCT FROM {literal}"), true, false),
            (format!("{CALLER} IN ({literal}, '{ALLOWED}')"), true, false),
            (format!("{CALLER} NOT IN ({literal}, '{ALLOWED}')"), false, true),
            (format!("{CALLER} BETWEEN {literal} AND {literal}"), true, false),
            (format!("(SELECT {CALLER} AS own) = {literal}"), true, false),
            (format!("COALESCE({CALLER}, {literal}) = {literal}"), true, false),
            (format!("NULLIF({CALLER}, {literal}) IS NULL"), true, false),
            (format!("CASE WHEN id = 1 THEN {CALLER} ELSE {literal} END = {literal}"), true, false),
            (format!("{CALLER} = CASE WHEN id = 1 THEN {literal} ELSE {CALLER} END"), true, false),
            (format!("CASE {CALLER} WHEN {literal} THEN true ELSE false END"), true, false),
        ] {
            conditions.push((condition, allowed, other));
        }
    }
    conditions
}

#[test]
fn a_policy_compares_the_caller_with_a_uuid_literal_as_stored() {
    let conditions = conditions();
    let mut batch = "CREATE ROLE member;".to_owned();
    for (table, (condition, ..)) in conditions.iter().enumerate() {
        write!(
            batch,
            "CREATE TABLE notes_{table} (id INT PRIMARY KEY);
             GRANT SELECT, INSERT ON notes_{table} TO member;
             ALTER TABLE notes_{table} ENABLE ROW LEVEL SECURITY;
             CREATE POLICY notes_all ON notes_{table} TO member
               USING ({condition}) WITH CHECK ({condition});"
        )
        .expect("a string takes any text");
    }
    let mut connection = apply_translated_ddl(&batch, &options());
    let mut wrong = Vec::new();
    for (table, (condition, allowed, other)) in conditions.iter().enumerate() {
        for (user, expected) in [(OTHER, *other), (ALLOWED, *allowed)] {
            set_session_user_id(&user.parse().expect("a uuid"));
            let written = diesel::sql_query(format!("INSERT INTO notes_{table} (id) VALUES (1)"))
                .execute(&mut connection);
            let as_expected = match &written {
                Ok(_) => expected,
                Err(error) => !expected && error.to_string().contains("row-level security"),
            };
            if !as_expected {
                wrong.push(format!("{condition} for {user}: {written:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_query_compares_the_caller_with_a_uuid_literal_as_stored() {
    let conditions = conditions();
    let mut batch = "CREATE ROLE member; CREATE TABLE notes (id INT PRIMARY KEY); \
                     GRANT SELECT, INSERT ON notes TO member; INSERT INTO notes VALUES (1);"
        .to_owned();
    for (condition, ..) in &conditions {
        write!(batch, "SELECT id FROM notes WHERE {condition};").expect("a string takes any text");
    }
    let statements =
        translate_statements(&batch, &options()).unwrap_or_else(|error| panic!("{error}"));
    let (schema, queries) = statements.split_at(statements.len() - conditions.len());
    let mut connection = establish_connection();
    for statement in schema {
        diesel::sql_query(statement.to_string()).execute(&mut connection).expect("the batch runs");
    }
    let mut wrong = Vec::new();
    for (query, (condition, allowed, other)) in queries.iter().zip(&conditions) {
        for (user, expected) in [(OTHER, *other), (ALLOWED, *allowed)] {
            set_session_user_id(&user.parse().expect("a uuid"));
            let rows: Vec<Id> = diesel::sql_query(query.to_string())
                .load(&mut connection)
                .unwrap_or_else(|error| panic!("{query}: {error}"));
            if rows.iter().any(|row| row.id == 1) != expected {
                wrong.push(format!("{condition} for {user}: {query}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each condition holds for the row `(1, true, '\x01', ALLOWED)` alone.
#[test]
fn a_policy_compares_a_column_expression_with_a_literal_as_stored() {
    let conditions: Vec<String> = [
        ("flag", "true", "boolean"),
        ("COALESCE(flag, false)", "true", "boolean"),
        ("COALESCE(flag, 'false')", "yes", "boolean"),
        ("payload", "\\x01", "bytea"),
        ("COALESCE(payload, '\\x02')", "\\x01", "bytea"),
        ("owner", ALLOWED, "uuid"),
        ("COALESCE(owner, '00000000-0000-0000-0000-000000000000')", ALLOWED, "uuid"),
    ]
    .into_iter()
    .flat_map(|(operand, text, data_type)| {
        [format!("{operand} = '{text}'::{data_type}"), format!("{operand} = '{text}'")]
    })
    .collect();
    let mut batch = "CREATE ROLE member;".to_owned();
    for (table, condition) in conditions.iter().enumerate() {
        write!(
            batch,
            "CREATE TABLE notes_{table}
               (id INT PRIMARY KEY, flag BOOLEAN, payload BYTEA, owner UUID);
             GRANT SELECT ON notes_{table} TO member;
             ALTER TABLE notes_{table} ENABLE ROW LEVEL SECURITY;
             CREATE POLICY notes_read ON notes_{table} FOR SELECT TO member USING ({condition});"
        )
        .expect("a string takes any text");
    }
    let mut connection = apply_translated_ddl(&batch, &options());
    let [allowed, other] = [ALLOWED, OTHER].map(|uuid| uuid.replace('-', ""));
    let mut wrong = Vec::new();
    for (table, condition) in conditions.iter().enumerate() {
        diesel::sql_query(format!(
            "INSERT INTO notes_{table}_rls VALUES (1, 1, x'01', x'{allowed}'), \
             (2, 0, x'03', x'{other}'), (3, NULL, NULL, NULL)"
        ))
        .execute(&mut connection)
        .expect("the rows store");
        let ids: Vec<Id> = diesel::sql_query(format!("SELECT id FROM notes_{table}"))
            .load(&mut connection)
            .expect("the view reads");
        let ids: Vec<i32> = ids.into_iter().map(|row| row.id).collect();
        if ids != [1] {
            wrong.push(format!("{condition}: {ids:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
