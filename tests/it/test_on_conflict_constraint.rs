//! `ON CONFLICT ON CONSTRAINT <name> DO UPDATE` must name columns in the
//! output, because SQLite's conflict target accepts a column list or nothing.
//!
//! The clause used to be cloned through, emitting `ON CONFLICT ON CONSTRAINT
//! t_v_key DO UPDATE ...`, which SQLite rejects with `near "ON": syntax error`.
//! Dropping the target instead is not an option: `ON CONFLICT DO UPDATE` with
//! no target is a syntax error in SQLite too, and even where it parses it would
//! change which conflicts are caught.
//!
//! Resolution covers the three ways a PostgreSQL constraint gets its name,
//! verified against PostgreSQL 16 by reading `pg_constraint` for a table
//! declaring all of them: an explicit `CONSTRAINT <name> UNIQUE (...)` keeps
//! that name, a unique constraint is auto-named `<table>_<column>_key` with
//! every column joined by an underscore, and a primary key is auto-named
//! `<table>_pkey`.
//!
//! `DO NOTHING` needs the same resolution, and gets it through the same
//! lookup. It used to become `INSERT OR IGNORE`, which discarded the target
//! entirely, until F4 made it keep the upsert clause so a CHECK or NOT NULL
//! violation stops being suppressed along with the conflict.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;
mod schema {
    diesel::table! {
        t (id) {
            id -> Integer,
            v -> Text,
            n -> Integer,
        }
    }

    diesel::table! {
        pair (id) {
            id -> Integer,
            a -> Integer,
            b -> Integer,
            n -> Integer,
        }
    }
}

fn translate_err(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("expected a translation error")
        .to_string()
}

/// A table whose unique constraint is named explicitly.
const NAMED: &str = "CREATE TABLE t (
        id INTEGER PRIMARY KEY,
        v TEXT NOT NULL,
        n INTEGER NOT NULL,
        CONSTRAINT v_is_unique UNIQUE (v)
    );
    INSERT INTO t (id, v, n) VALUES (1, 'a', 1);";

/// The same table relying on PostgreSQL's automatic constraint naming.
const AUTO: &str = "CREATE TABLE t (
        id INTEGER PRIMARY KEY,
        v TEXT NOT NULL UNIQUE,
        n INTEGER NOT NULL
    );
    INSERT INTO t (id, v, n) VALUES (1, 'a', 1);";

/// Asserts the upsert landed on the existing row rather than inserting a
/// second one, which is what proves the conflict target survived.
fn assert_upserted(conn: &mut SqliteConnection) {
    let rows: Vec<(i32, String, i32)> = schema::t::table
        .select((schema::t::id, schema::t::v, schema::t::n))
        .load(conn)
        .expect("load");
    assert_eq!(rows, vec![(1, "a".to_owned(), 5)]);
}

#[test]
fn named_conflict_constraints_resolve_to_their_columns() {
    let pair_rows = |connection: &mut SqliteConnection| {
        let rows: Vec<(i32, i32, i32, i32)> = schema::pair::table
            .select((schema::pair::id, schema::pair::a, schema::pair::b, schema::pair::n))
            .load(connection)
            .expect("load");
        assert_eq!(rows, vec![(1, 1, 2, 5)]);
    };
    for (name, source, check) in [
        (
            "explicit unique",
            format!(
                "{NAMED}
         INSERT INTO t (id, v, n) VALUES (2, 'a', 5)
         ON CONFLICT ON CONSTRAINT v_is_unique DO UPDATE SET n = EXCLUDED.n;"
            ),
            assert_upserted as fn(&mut SqliteConnection),
        ),
        (
            "automatic unique",
            format!(
                "{AUTO}
         INSERT INTO t (id, v, n) VALUES (2, 'a', 5)
         ON CONFLICT ON CONSTRAINT t_v_key DO UPDATE SET n = EXCLUDED.n;"
            ),
            assert_upserted as fn(&mut SqliteConnection),
        ),
        (
            "primary key",
            format!(
                "{AUTO}
         INSERT INTO t (id, v, n) VALUES (1, 'a', 5)
         ON CONFLICT ON CONSTRAINT t_pkey DO UPDATE SET n = EXCLUDED.n;"
            ),
            assert_upserted as fn(&mut SqliteConnection),
        ),
        (
            "multiple columns",
            "CREATE TABLE pair (
            id INTEGER PRIMARY KEY,
            a INTEGER NOT NULL,
            b INTEGER NOT NULL,
            n INTEGER NOT NULL,
            UNIQUE (a, b)
         );
         INSERT INTO pair (id, a, b, n) VALUES (1, 1, 2, 1);
         INSERT INTO pair (id, a, b, n) VALUES (2, 1, 2, 5)
         ON CONFLICT ON CONSTRAINT pair_a_b_key DO UPDATE SET n = EXCLUDED.n;"
                .to_owned(),
            pair_rows as fn(&mut SqliteConnection),
        ),
    ] {
        std::panic::catch_unwind(|| {
            let mut connection = helpers::apply_default(&source).expect("apply");
            check(&mut connection);
        })
        .unwrap_or_else(|failure| panic!("{name} failed {failure:?}"));
    }
}

/// A constraint the schema does not hold is refused. Dropping the target would
/// change which conflicts are caught, so guessing is not acceptable.
#[test]
fn an_unknown_constraint_is_rejected() {
    let error = translate_err(&format!(
        "{AUTO}
         INSERT INTO t (id, v, n) VALUES (2, 'a', 5)
         ON CONFLICT ON CONSTRAINT no_such_constraint DO UPDATE SET n = EXCLUDED.n;"
    ));

    assert!(
        error.contains("no_such_constraint"),
        "expected the error to name the constraint, got {error}"
    );
}
