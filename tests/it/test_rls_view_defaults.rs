//! Writing through the view a policy-bearing table becomes must land the same
//! row writing the unsplit table would.
//!
//! A SQLite view carries no column defaults, so a column the caller omits
//! reaches the `INSTEAD OF INSERT` trigger as NULL. Forwarding that NULL
//! overrides the backing table's own `DEFAULT`, which is why a client-minted
//! primary key used to fail with a not-null violation. The trigger therefore
//! reproduces each column's emitted default itself, and its `WITH CHECK` guard
//! reads the same defaulted value the row will carry, or a default the policy
//! forbids would slip past the guard.
//!
//! Stored generated columns are the mirror case: SQLite refuses to be told
//! their value, so the trigger neither forwards nor assigns them, and a caller
//! who supplies one is refused the way PostgreSQL refuses it.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};

use crate::{
    helpers,
    helpers::deployment::{caller, deployment},
};

mod schema {
    diesel::table! {
        /// The view callers write through.
        docs (id) {
            id -> Text,
            owner -> Text,
            note -> Nullable<Text>,
            price -> Nullable<BigInt>,
            qty -> Integer,
        }
    }

    diesel::table! {
        /// The backing table, read directly so assertions see what was stored.
        docs_rls (id) {
            id -> Text,
            owner -> Text,
            note -> Nullable<Text>,
            price -> Nullable<BigInt>,
            qty -> Integer,
        }
    }

    diesel::table! {
        /// A view over a table carrying a computed column.
        items (id) {
            id -> Integer,
            qty -> Integer,
            owner -> Text,
            doubled -> Integer,
        }
    }

    diesel::table! {
        /// Backing table for `items`.
        items_rls (id) {
            id -> Integer,
            qty -> Integer,
            owner -> Text,
            doubled -> Integer,
        }
    }
}

use schema::{docs, docs_rls, items, items_rls};

/// Every column but `qty` declares a default, and the policy reads a defaulted
/// column.
const DOCS: &str = "
    CREATE TABLE docs (
        id TEXT PRIMARY KEY DEFAULT 'minted' NOT NULL,
        owner TEXT NOT NULL DEFAULT 'alice',
        note TEXT DEFAULT 'unset',
        price NUMERIC(10,2) DEFAULT 1.5,
        qty INTEGER NOT NULL
    );
    ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
    CREATE POLICY docs_p ON docs USING (owner = 'alice');
";

const ITEMS: &str = "
    CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        qty INTEGER NOT NULL,
        owner TEXT NOT NULL,
        doubled INTEGER GENERATED ALWAYS AS (qty * 2) STORED
    );
    ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY items_p ON items USING (owner = 'alice');
";

/// The policy reads the computed column, and the column the computation reads
/// declares a default, so the guard has to compute from the defaulted value.
const GUARDED_BY_COMPUTED: &str = "
    CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        qty INTEGER NOT NULL DEFAULT 4,
        owner TEXT NOT NULL,
        doubled INTEGER GENERATED ALWAYS AS (qty * 2) STORED
    );
    ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY items_p ON items USING (doubled < 100);
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_function_name("uuidv7".to_owned())
        .with_deployment(deployment([], [caller("app.user_id", "uuid")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
}

/// An `alice` row with `id` 1 and a given `qty`, for the computed-column cases.
fn seed_item(conn: &mut SqliteConnection, qty: i32) {
    diesel::insert_into(items::table)
        .values((items::id.eq(1), items::qty.eq(qty), items::owner.eq("alice")))
        .execute(conn)
        .expect("insert");
}

#[derive(Clone, Copy)]
enum Write {
    Omitted(&'static str, i32),
    Supplied(&'static str, &'static str, &'static str, i64, i32),
    ExplicitNull(&'static str, &'static str, i32),
    Update(&'static str, &'static str, &'static str, i32),
}

#[derive(Clone, Copy)]
enum Expected {
    Full(&'static str, &'static str, Option<&'static str>, Option<i64>, i32),
    Supplied(&'static str, Option<&'static str>, Option<i64>),
    Note(Option<&'static str>),
}

/// Omitted columns receive defaults and updates preserve assignments.
#[test]
fn inserts_apply_defaults_and_updates_preserve_assignments() {
    for (name, write, expected) in [
        (
            "omitted",
            Write::Omitted("alice", 7),
            Expected::Full("minted", "alice", Some("unset"), Some(150), 7),
        ),
        (
            "supplied",
            Write::Supplied("given", "alice", "written", 999, 1),
            Expected::Supplied("given", Some("written"), Some(999)),
        ),
        (
            "explicit null",
            Write::ExplicitNull("explicit", "alice", 1),
            Expected::Note(Some("unset")),
        ),
        ("update", Write::Update("row", "alice", "kept", 1), Expected::Note(None)),
    ] {
        assert_document_write(name, write, expected);
    }
}

/// Checks the stored columns after one write through the view.
fn assert_document_write(name: &str, write: Write, expected: Expected) {
    let mut connection = helpers::apply_translated_ddl(DOCS, &options());
    match write {
        Write::Omitted(owner, quantity) => {
            diesel::insert_into(docs::table)
                .values((docs::owner.eq(owner), docs::qty.eq(quantity)))
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
        }
        Write::Supplied(identifier, owner, note, price, quantity) => {
            diesel::insert_into(docs::table)
                .values((
                    docs::id.eq(identifier),
                    docs::owner.eq(owner),
                    docs::note.eq(note),
                    docs::price.eq(price),
                    docs::qty.eq(quantity),
                ))
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
        }
        Write::ExplicitNull(identifier, owner, quantity) => {
            diesel::insert_into(docs::table)
                .values((
                    docs::id.eq(identifier),
                    docs::owner.eq(owner),
                    docs::note.eq(None::<String>),
                    docs::qty.eq(quantity),
                ))
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
        }
        Write::Update(identifier, owner, note, quantity) => {
            diesel::insert_into(docs::table)
                .values((
                    docs::id.eq(identifier),
                    docs::owner.eq(owner),
                    docs::note.eq(note),
                    docs::qty.eq(quantity),
                ))
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
            diesel::update(docs::table.filter(docs::id.eq(identifier)))
                .set(docs::note.eq(None::<String>))
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
        }
    }
    match expected {
        Expected::Full(identifier, owner, note, price, quantity) => {
            let stored: (String, String, Option<String>, Option<i64>, i32) = docs_rls::table
                .select((
                    docs_rls::id,
                    docs_rls::owner,
                    docs_rls::note,
                    docs_rls::price,
                    docs_rls::qty,
                ))
                .first(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
            assert_eq!(
                stored,
                (identifier.to_owned(), owner.to_owned(), note.map(str::to_owned), price, quantity),
                "{name}"
            );
        }
        Expected::Supplied(identifier, note, price) => {
            let stored: (String, Option<String>, Option<i64>) = docs_rls::table
                .select((docs_rls::id, docs_rls::note, docs_rls::price))
                .first(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
            assert_eq!(stored, (identifier.to_owned(), note.map(str::to_owned), price), "{name}");
        }
        Expected::Note(expected_note) => {
            let stored: Option<String> = docs_rls::table
                .select(docs_rls::note)
                .first(&mut connection)
                .unwrap_or_else(|error| panic!("{name} {error}"));
            assert_eq!(stored, expected_note.map(str::to_owned), "{name}");
        }
    }
}

/// PostgreSQL refuses a non-default value for a generated column, so the view
/// must refuse it too rather than dropping it in silence.
#[test]
fn writing_a_computed_column_through_the_view_is_refused() {
    let mut conn = helpers::apply_translated_ddl(ITEMS, &options());

    let refused = diesel::insert_into(items::table)
        .values((
            items::id.eq(1),
            items::qty.eq(4),
            items::owner.eq("alice"),
            items::doubled.eq(99),
        ))
        .execute(&mut conn);

    let error = refused.expect_err("a value for a computed column must be refused").to_string();
    assert!(
        error.contains(r#"cannot write to generated column "doubled""#),
        "the trigger's own guard must be what refuses it, got: {error}"
    );
}

/// A policy reading a computed column has to judge the value SQLite will
/// compute. The view cannot supply it, so the guard computes it from the
/// columns the row carries, defaults included.
#[test]
fn computed_column_policies_judge_insert_defaults_and_update_assignments() {
    enum Operation {
        Insert(Option<i32>),
        Update(i32),
    }
    enum Expected {
        RefusedInsert(i64),
        Inserted(i32, i32, i64),
        RefusedUpdate(i32),
        Updated(i32, i32),
    }
    for (name, operation, expected) in [
        ("refused insert", Operation::Insert(Some(200)), Expected::RefusedInsert(0)),
        ("default insert", Operation::Insert(None), Expected::Inserted(4, 8, 1)),
        ("refused update", Operation::Update(300), Expected::RefusedUpdate(5)),
        ("allowed update", Operation::Update(6), Expected::Updated(6, 12)),
    ] {
        let mut connection = helpers::apply_translated_ddl(GUARDED_BY_COMPUTED, &options());
        let result = match operation {
            Operation::Insert(Some(quantity)) => {
                diesel::insert_into(items::table)
                    .values((items::id.eq(1), items::qty.eq(quantity), items::owner.eq("alice")))
                    .execute(&mut connection)
            }
            Operation::Insert(None) => {
                diesel::insert_into(items::table)
                    .values((items::id.eq(1), items::owner.eq("alice")))
                    .execute(&mut connection)
            }
            Operation::Update(quantity) => {
                seed_item(&mut connection, 5);
                diesel::update(items::table.filter(items::id.eq(1)))
                    .set(items::qty.eq(quantity))
                    .execute(&mut connection)
            }
        };
        match expected {
            Expected::RefusedInsert(_) | Expected::RefusedUpdate(_) => {
                let error = result.expect_err(name).to_string();
                assert!(
                    error.contains("new row violates row-level security policy"),
                    "{name} {error}"
                );
            }
            Expected::Inserted(..) | Expected::Updated(..) => {
                result.unwrap_or_else(|error| panic!("{name} {error}"));
            }
        }
        match expected {
            Expected::RefusedInsert(expected_count) => {
                let count: i64 = items_rls::table
                    .count()
                    .get_result(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(count, expected_count, "{name}");
            }
            Expected::Inserted(quantity, doubled, expected_visible) => {
                let stored: (i32, i32) = items_rls::table
                    .select((items_rls::qty, items_rls::doubled))
                    .first(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(stored, (quantity, doubled), "{name}");
                let visible: i64 = items::table
                    .count()
                    .get_result(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(visible, expected_visible, "{name}");
            }
            Expected::RefusedUpdate(quantity) => {
                let stored: i32 = items_rls::table
                    .select(items_rls::qty)
                    .first(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(stored, quantity, "{name}");
            }
            Expected::Updated(quantity, doubled) => {
                let stored: (i32, i32) = items_rls::table
                    .select((items_rls::qty, items_rls::doubled))
                    .first(&mut connection)
                    .unwrap_or_else(|error| panic!("{name} {error}"));
                assert_eq!(stored, (quantity, doubled), "{name}");
            }
        }
    }
}
