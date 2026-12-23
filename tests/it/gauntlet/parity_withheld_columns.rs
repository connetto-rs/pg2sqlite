//! Parity test: a column the acting role cannot read reaches its replica as
//! NULL, since the server sends a reader of part of a table only the columns
//! it may read. The backing table stores such a row whatever the column's
//! `NOT NULL`, `CHECK` or `NULLS NOT DISTINCT` key declares, and whatever
//! foreign key references the column, and the role's own writes are still
//! held to the first three, so both engines answer each write alike.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use diesel::{prelude::*, result::Error as DieselError, sql_types::Bool, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, SqlState, TranslationWarning, postgres_error};
use sqlstate::pg;

use crate::helpers::{
    catalogs::BothCatalogs, deployment::deployment, establish_connection,
    postgres as postgres_harness,
};

mod schema {
    diesel::table! {
        docs (id) {
            id -> Integer,
            owner -> Text,
            secret -> Nullable<Text>,
        }
    }
    diesel::table! {
        /// The table behind the `docs` view on the SQLite side.
        docs_rls (id) {
            id -> Integer,
            owner -> Text,
            secret -> Nullable<Text>,
            tag -> Nullable<Text>,
        }
    }
    diesel::table! {
        notes (id) {
            id -> Integer,
            body -> Text,
            state -> Nullable<Text>,
        }
    }
    diesel::table! {
        /// The table behind the `notes` view on the SQLite side.
        notes_rls (id) {
            id -> Integer,
            body -> Text,
            state -> Nullable<Text>,
        }
    }
    diesel::table! {
        codes (id) {
            id -> Integer,
            label -> Nullable<Text>,
            code -> Nullable<Text>,
        }
    }
    diesel::table! {
        /// The table behind the `codes` view on the SQLite side.
        codes_rls (id) {
            id -> Integer,
            label -> Nullable<Text>,
            code -> Nullable<Text>,
        }
    }
    diesel::table! {
        uses (id) {
            id -> Integer,
            code -> Nullable<Text>,
        }
    }
}

use schema::{codes, codes_rls, docs, docs_rls, notes, notes_rls, uses};

const TABLES: &str = "
CREATE TABLE docs (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL,
    secret TEXT,
    CONSTRAINT docs_secret_present NOT NULL secret,
    CONSTRAINT docs_secret_key UNIQUE NULLS NOT DISTINCT (secret)
);
ALTER TABLE docs ADD COLUMN tag TEXT NOT NULL DEFAULT 'none' CHECK (tag IS NOT NULL);
CREATE TABLE notes (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'open' CHECK (coalesce(state, '') <> ''),
    CONSTRAINT notes_body_known CHECK (body <> 'withdrawn'),
    CONSTRAINT notes_open_body CHECK (state <> 'open' OR body <> '')
);
GRANT SELECT (id, owner), INSERT (id, owner) ON docs TO alice;
GRANT SELECT (id, body), INSERT (id, body) ON notes TO alice;
GRANT UPDATE (body) ON notes TO alice;
CREATE UNIQUE INDEX notes_state_key ON notes (state) NULLS NOT DISTINCT;
";

const KEYS: &str = "
CREATE TABLE codes (id INTEGER PRIMARY KEY, label TEXT, code TEXT UNIQUE);
CREATE TABLE uses (id INTEGER PRIMARY KEY, code TEXT REFERENCES codes (code));
GRANT SELECT (id, label) ON codes TO alice;
GRANT SELECT ON uses TO alice;
";

#[declare_sql_function]
extern "SQL" {
    fn write_exempt() -> Bool;
}

/// What an insert answered.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Wrote,
    Refused(SqlState, String),
}

/// What `result` answered, reading a refusal's SQLSTATE from PostgreSQL or
/// from the replica's message.
fn answer(result: QueryResult<usize>) -> Answer {
    match result {
        Ok(_) => Answer::Wrote,
        Err(DieselError::DatabaseError(_, information)) => {
            let message = information.message();
            if let Some(sqlstate) = information.sqlstate() {
                return Answer::Refused(sqlstate, message.to_owned());
            }
            let refusal = postgres_error(message)
                .unwrap_or_else(|| panic!("{message:?} is no replica refusal"));
            Answer::Refused(refusal.sqlstate(), refusal.message().to_owned())
        }
        Err(error) => panic!("not a database answer: {error}"),
    }
}

fn refused(sqlstate: SqlState, message: &str) -> Answer {
    Answer::Refused(sqlstate, message.to_owned())
}

/// The writes the acting role makes, run alike on either engine.
macro_rules! writes {
    ($connection:expr) => {
        [
            answer(
                diesel::insert_into(docs::table)
                    .values((docs::id.eq(3), docs::owner.eq("c")))
                    .execute($connection),
            ),
            answer(
                diesel::insert_into(notes::table)
                    .values((notes::id.eq(2), notes::body.eq("y")))
                    .execute($connection),
            ),
            answer(
                diesel::insert_into(notes::table)
                    .values((notes::id.eq(3), notes::body.eq("")))
                    .execute($connection),
            ),
            answer(
                diesel::update(notes::table.find(1)).set(notes::body.eq("")).execute($connection),
            ),
            answer(
                diesel::update(notes::table.find(2)).set(notes::body.eq("")).execute($connection),
            ),
        ]
    };
}

fn postgres() -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database();
    postgres_harness::apply(connection.connection(), TABLES)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
    diesel::insert_into(docs::table)
        .values(&vec![
            (docs::id.eq(1), docs::owner.eq("a"), docs::secret.eq("s1")),
            (docs::id.eq(2), docs::owner.eq("b"), docs::secret.eq("s2")),
        ])
        .execute(connection.connection())
        .expect("store the documents");
    diesel::insert_into(notes::table)
        .values(&vec![
            (notes::id.eq(1), notes::body.eq("x"), notes::state.eq("closed")),
            (notes::id.eq(4), notes::body.eq("z"), notes::state.eq("archived")),
        ])
        .execute(connection.connection())
        .expect("store the notes");
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE alice").execute(connection.connection()).expect("act as alice");
    connection
}

/// The replica for alice of `tables`, with the switch raised while it stores
/// the rows the server delivers and the warnings its translation reports.
fn translated(tables: &str) -> (SqliteConnection, Arc<AtomicBool>, Vec<TranslationWarning>) {
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["alice"], []))
        .with_acting_role("alice")
        .with_rls_exemption_function("write_exempt")
        .with_delivery_function("write_exempt");
    let report = BothCatalogs::default()
        .sql(&format!("CREATE ROLE alice;{tables}"))
        .expect("parse")
        .translate_with_report(&options)
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"));
    let mut connection = establish_connection();
    let exempt = Arc::new(AtomicBool::new(false));
    let state = Arc::clone(&exempt);
    write_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        state.load(Ordering::Relaxed)
    })
    .expect("register the exemption");
    for statement in report.script.into_vec() {
        // Translated DDL is runtime text no typed DSL carries.
        let statement = statement.to_string();
        diesel::sql_query(&statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    (connection, exempt, report.warnings)
}

/// The replica for alice, holding the rows the server sends her, with every
/// column she cannot read left NULL.
fn replica() -> SqliteConnection {
    let (mut connection, exempt, _) = translated(TABLES);
    exempt.store(true, Ordering::Relaxed);
    diesel::insert_into(docs_rls::table)
        .values(&vec![
            (
                docs_rls::id.eq(1),
                docs_rls::owner.eq("a"),
                docs_rls::secret.eq(None::<&str>),
                docs_rls::tag.eq(None::<&str>),
            ),
            (
                docs_rls::id.eq(2),
                docs_rls::owner.eq("b"),
                docs_rls::secret.eq(None),
                docs_rls::tag.eq(None),
            ),
        ])
        .execute(&mut connection)
        .expect("store the delivered documents");
    diesel::insert_into(notes_rls::table)
        .values(&vec![
            (notes_rls::id.eq(1), notes_rls::body.eq("x"), notes_rls::state.eq(None::<&str>)),
            (notes_rls::id.eq(4), notes_rls::body.eq("z"), notes_rls::state.eq(None)),
        ])
        .execute(&mut connection)
        .expect("store the delivered notes");
    exempt.store(false, Ordering::Relaxed);
    connection
}

#[test]
fn a_replica_stores_withheld_columns_as_null_and_checks_the_roles_own_writes() {
    let mut postgres = postgres();
    let mut replica = replica();

    let readable = docs::table.select((docs::id, docs::owner)).order(docs::id);
    let expected = vec![(1, "a".to_owned()), (2, "b".to_owned())];
    assert_eq!(readable.load::<(i32, String)>(postgres.connection()).expect("read docs"), expected);
    assert_eq!(readable.load::<(i32, String)>(&mut replica).expect("read docs"), expected);

    let expected = [
        refused(
            pg::NOT_NULL_VIOLATION,
            "null value in column \"secret\" of relation \"docs\" violates not-null constraint",
        ),
        Answer::Wrote,
        refused(
            pg::CHECK_VIOLATION,
            "new row for relation \"notes\" violates check constraint \"notes_open_body\"",
        ),
        Answer::Wrote,
        refused(
            pg::CHECK_VIOLATION,
            "new row for relation \"notes\" violates check constraint \"notes_open_body\"",
        ),
    ];
    assert_eq!(writes!(postgres.connection()), expected, "PostgreSQL");
    assert_eq!(writes!(&mut replica), expected, "the replica");

    let written = notes_rls::table.find(2).select(notes_rls::state);
    assert_eq!(
        written.first::<Option<String>>(&mut replica).expect("read the written note"),
        Some("open".to_owned()),
        "the role's insert takes the withheld column's default"
    );
}

#[test]
fn a_replica_stores_rows_referencing_a_withheld_column() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), KEYS)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
    diesel::insert_into(codes::table)
        .values((codes::id.eq(1), codes::label.eq("one"), codes::code.eq("x")))
        .execute(postgres.connection())
        .expect("store the code");
    diesel::insert_into(uses::table)
        .values((uses::id.eq(1), uses::code.eq("x")))
        .execute(postgres.connection())
        .expect("store the use");
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE alice").execute(postgres.connection()).expect("act as alice");

    let (mut replica, exempt, warnings) = translated(KEYS);
    let left: Vec<TranslationWarning> = warnings
        .into_iter()
        .filter(|warning| matches!(warning, TranslationWarning::LeftToServer { .. }))
        .collect();
    assert_eq!(
        left,
        [TranslationWarning::LeftToServer {
            construct: "FOREIGN KEY".to_owned(),
            name: "(code) REFERENCES codes".to_owned(),
            table: "uses".to_owned(),
            reason: "it references code of codes, which the acting role cannot read and the \
                     replica holds as NULL"
                .to_owned(),
        }]
    );
    exempt.store(true, Ordering::Relaxed);
    let delivered = replica.transaction(|connection| {
        diesel::insert_into(codes_rls::table)
            .values((
                codes_rls::id.eq(1),
                codes_rls::label.eq("one"),
                codes_rls::code.eq(None::<&str>),
            ))
            .execute(connection)?;
        diesel::insert_into(uses::table)
            .values((uses::id.eq(1), uses::code.eq("x")))
            .execute(connection)
    });
    exempt.store(false, Ordering::Relaxed);
    delivered.expect("store the delivered rows");

    let codes = codes::table.select((codes::id, codes::label)).order(codes::id);
    let expected = vec![(1, Some("one".to_owned()))];
    assert_eq!(
        codes.load::<(i32, Option<String>)>(postgres.connection()).expect("read codes"),
        expected
    );
    assert_eq!(codes.load::<(i32, Option<String>)>(&mut replica).expect("read codes"), expected);
    let uses = uses::table.select((uses::id, uses::code)).order(uses::id);
    let expected = vec![(1, Some("x".to_owned()))];
    assert_eq!(
        uses.load::<(i32, Option<String>)>(postgres.connection()).expect("read uses"),
        expected
    );
    assert_eq!(uses.load::<(i32, Option<String>)>(&mut replica).expect("read uses"), expected);
}
