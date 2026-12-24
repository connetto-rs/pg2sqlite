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
    diesel::table! {
        coded (id) {
            id -> Integer,
            slug -> Nullable<Text>,
            code -> Nullable<Text>,
        }
    }
    diesel::table! {
        /// The table behind the `coded` view on the SQLite side.
        coded_rls (id) {
            id -> Integer,
            slug -> Nullable<Text>,
            code -> Nullable<Text>,
        }
    }
    diesel::table! {
        asked (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        priced (id) {
            id -> Integer,
            price -> Nullable<Integer>,
            note -> Nullable<Text>,
        }
    }
    diesel::table! {
        /// The table behind the `priced` view on the SQLite side.
        priced_rls (id) {
            id -> Integer,
            price -> Nullable<Integer>,
            note -> Nullable<Text>,
        }
    }
}

use schema::{
    asked, coded, coded_rls, codes, codes_rls, docs, docs_rls, notes, notes_rls, priced,
    priced_rls, uses,
};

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

const CODED: &str = "
CREATE TABLE coded (id INTEGER PRIMARY KEY, slug TEXT, code TEXT);
GRANT SELECT (id, slug), INSERT (id, slug) ON coded TO alice;
";

/// The table `priced`, whose `net` alice cannot read, with `constraint` on the
/// column, `key` in the table and `index` after it.
fn priced_tables(net: &str, constraint: &str, key: &str, index: &str, readable: &str) -> String {
    format!(
        "CREATE TABLE priced (
             id INTEGER PRIMARY KEY,
             price INTEGER,
             note TEXT,
             net INTEGER GENERATED ALWAYS AS ({net}) STORED {constraint}
             {key}
         );
         GRANT SELECT ({readable}), INSERT (id, note) ON priced TO alice;
         {index}"
    )
}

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

#[test]
fn a_replica_stores_rows_a_unique_index_over_a_withheld_column_would_refuse() {
    for index in [
        "ON coded (coalesce(code, ''))",
        "ON coded (slug) WHERE code IS NULL",
        "ON coded (id, (code IS NULL)) WHERE slug = 's'",
        "ON coded ((slug || 'x'), coalesce(code, ''))",
        "ON coded (coalesce(code, '')) NULLS NOT DISTINCT",
        "ON coded (slug) NULLS NOT DISTINCT WHERE code IS NULL",
    ] {
        let tables = format!("{CODED} CREATE UNIQUE INDEX judged {index};");
        let mut postgres = postgres_harness::fresh_database();
        postgres_harness::apply(postgres.connection(), &tables)
            .unwrap_or_else(|error| panic!("PostgreSQL refused {index}: {error}"));
        diesel::insert_into(coded::table)
            .values(&vec![
                (coded::id.eq(1), coded::slug.eq("s"), coded::code.eq("x")),
                (coded::id.eq(2), coded::slug.eq("s"), coded::code.eq("y")),
            ])
            .execute(postgres.connection())
            .expect("store the rows");
        // A role switch has no typed DSL form.
        diesel::sql_query("SET ROLE alice").execute(postgres.connection()).expect("act as alice");

        let (mut replica, exempt, _) = translated(&tables);
        exempt.store(true, Ordering::Relaxed);
        for id in [1, 2] {
            diesel::insert_into(coded_rls::table)
                .values((coded_rls::id.eq(id), coded_rls::slug.eq("s")))
                .execute(&mut replica)
                .unwrap_or_else(|error| panic!("{index} refused row {id}: {error}"));
        }
        exempt.store(false, Ordering::Relaxed);

        let readable = coded::table.select((coded::id, coded::slug)).order(coded::id);
        let expected = vec![(1, Some("s".to_owned())), (2, Some("s".to_owned()))];
        assert_eq!(
            readable.load::<(i32, Option<String>)>(postgres.connection()).expect("read"),
            expected
        );
        assert_eq!(readable.load::<(i32, Option<String>)>(&mut replica).expect("read"), expected);
    }
}

#[test]
fn a_replica_keeps_a_unique_index_over_readable_columns() {
    let (mut replica, exempt, _) = translated(&format!(
        "{CODED} CREATE UNIQUE INDEX judged ON coded (coalesce(slug, '')) WHERE id > 0;"
    ));
    exempt.store(true, Ordering::Relaxed);
    let mut store = |id: i32| {
        diesel::insert_into(coded_rls::table)
            .values((coded_rls::id.eq(id), coded_rls::slug.eq("s")))
            .execute(&mut replica)
    };
    store(1).expect("the first slug");
    let error = store(2).expect_err("the slug is taken").to_string();
    exempt.store(false, Ordering::Relaxed);
    assert!(error.contains("UNIQUE constraint failed"), "{error}");
}

#[test]
fn a_replica_stores_rows_a_unique_key_over_a_generated_column_would_refuse() {
    for (constraint, key, index) in [
        ("UNIQUE", "", ""),
        ("CONSTRAINT judged UNIQUE", "", ""),
        ("UNIQUE NULLS NOT DISTINCT", "", ""),
        ("", ", UNIQUE (note, net)", ""),
        ("", ", UNIQUE NULLS NOT DISTINCT (net, note)", ""),
        ("UNIQUE", ", UNIQUE (net, note)", ""),
        ("", "", "CREATE UNIQUE INDEX judged ON priced (net);"),
        ("", "", "CREATE UNIQUE INDEX judged ON priced (net) NULLS NOT DISTINCT;"),
        ("", "", "CREATE UNIQUE INDEX judged ON priced (net) WHERE id > 0;"),
    ] {
        let tables = priced_tables("coalesce(price, 0) * 2", constraint, key, index, "id, note");
        let mut postgres = postgres_harness::fresh_database();
        postgres_harness::apply(postgres.connection(), &tables)
            .unwrap_or_else(|error| panic!("PostgreSQL refused {tables}: {error}"));
        diesel::insert_into(priced::table)
            .values(&vec![
                (priced::id.eq(1), priced::price.eq(1), priced::note.eq("n")),
                (priced::id.eq(2), priced::price.eq(2), priced::note.eq("n")),
            ])
            .execute(postgres.connection())
            .expect("store the rows");
        // A role switch has no typed DSL form.
        diesel::sql_query("SET ROLE alice").execute(postgres.connection()).expect("act as alice");

        let (mut replica, exempt, _) = translated(&tables);
        exempt.store(true, Ordering::Relaxed);
        for id in [1, 2] {
            diesel::insert_into(priced_rls::table)
                .values((priced_rls::id.eq(id), priced_rls::note.eq("n")))
                .execute(&mut replica)
                .unwrap_or_else(|error| panic!("{tables} refused row {id}: {error}"));
        }
        exempt.store(false, Ordering::Relaxed);

        let readable = priced::table.select((priced::id, priced::note)).order(priced::id);
        let expected = vec![(1, Some("n".to_owned())), (2, Some("n".to_owned()))];
        assert_eq!(
            readable.load::<(i32, Option<String>)>(postgres.connection()).expect("read"),
            expected
        );
        assert_eq!(readable.load::<(i32, Option<String>)>(&mut replica).expect("read"), expected);
    }
}

#[test]
fn a_replica_keeps_a_unique_key_over_a_generated_column_it_computes() {
    for (net, readable) in [("coalesce(price, 0) * 2", "id, price, note"), ("id / 10", "id, note")]
    {
        let (mut replica, exempt, _) = translated(&priced_tables(net, "UNIQUE", "", "", readable));
        exempt.store(true, Ordering::Relaxed);
        let mut store = |id: i32| {
            diesel::insert_into(priced_rls::table)
                .values((priced_rls::id.eq(id), priced_rls::price.eq(5)))
                .execute(&mut replica)
        };
        store(1).expect("the first value");
        let error = store(2).expect_err("the value is taken").to_string();
        exempt.store(false, Ordering::Relaxed);
        assert!(error.contains("UNIQUE constraint failed"), "{net}: {error}");
    }
}

#[test]
fn an_owners_upsert_names_a_unique_key_over_a_generated_column() {
    for (constraint, index, target) in [
        ("UNIQUE", "", "(net)"),
        ("UNIQUE", "", "ON CONSTRAINT priced_net_key"),
        ("", "CREATE UNIQUE INDEX judged ON priced (net);", "(net)"),
        ("", "CREATE UNIQUE INDEX judged ON priced (net) WHERE id > 0;", "(net) WHERE id > 0"),
    ] {
        for action in ["DO NOTHING", "DO UPDATE SET note = 'z'"] {
            let tables = priced_tables("coalesce(price, 0) * 2", constraint, "", index, "id, note");
            let (mut replica, ..) = translated(&format!(
                "{tables}
                 CREATE TABLE asked (id INTEGER PRIMARY KEY);
                 GRANT SELECT, INSERT ON asked TO alice;
                 CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
                 BEGIN
                     INSERT INTO priced (id, note) VALUES (NEW.id, 'n')
                         ON CONFLICT {target} {action};
                     RETURN NEW;
                 END $$;
                 CREATE TRIGGER keep AFTER INSERT ON asked FOR EACH ROW EXECUTE FUNCTION keep();"
            ));
            diesel::insert_into(asked::table)
                .values(asked::id.eq(1))
                .execute(&mut replica)
                .unwrap_or_else(|error| panic!("{target} {action}: {error}"));
            let kept = priced_rls::table.select((priced_rls::id, priced_rls::note));
            assert_eq!(
                kept.load::<(i32, Option<String>)>(&mut replica).expect("read"),
                [(1, Some("n".to_owned()))],
                "{target} {action}"
            );
        }
    }
}

#[test]
fn an_owners_upsert_names_a_unique_index_over_a_withheld_column() {
    for action in ["DO NOTHING", "DO UPDATE SET slug = 'z'"] {
        let (mut replica, ..) = translated(&format!(
            "{CODED}
             CREATE UNIQUE INDEX judged ON coded (slug) WHERE code IS NULL;
             CREATE TABLE asked (id INTEGER PRIMARY KEY);
             GRANT SELECT, INSERT ON asked TO alice;
             CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN
                 INSERT INTO coded (id, slug) VALUES (NEW.id, 's')
                     ON CONFLICT (slug) WHERE code IS NULL {action};
                 RETURN NEW;
             END $$;
             CREATE TRIGGER keep AFTER INSERT ON asked FOR EACH ROW EXECUTE FUNCTION keep();"
        ));
        diesel::insert_into(asked::table)
            .values(asked::id.eq(1))
            .execute(&mut replica)
            .unwrap_or_else(|error| panic!("{action}: {error}"));
        let kept = coded_rls::table.select((coded_rls::id, coded_rls::slug));
        assert_eq!(
            kept.load::<(i32, Option<String>)>(&mut replica).expect("read"),
            [(1, Some("s".to_owned()))],
            "{action}"
        );
    }
}
