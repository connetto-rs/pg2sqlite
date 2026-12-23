//! A name a PL/pgSQL trigger body reads as a column stays a column on the
//! replica.
//!
//! PostgreSQL resolves the SQL of a PL/pgSQL body when a run first reaches it,
//! so a body naming a column no relation holds loads and fails each run that
//! reaches that statement with `42703`. SQLite reads a double-quoted name no
//! column in scope holds as a string, so the translated body aborts with
//! PostgreSQL's error where the run reaches the statement instead.

use diesel::{
    Connection, ExpressionMethods, QueryDsl, RunQueryDsl, SqliteConnection,
    connection::SimpleConnection, result::Error as DieselError,
};
use pg2sqlite::prelude::{Pg2SqliteOptions, postgres_error};
use sqlstate::pg;

use crate::helpers::catalogs::BothCatalogs;

diesel::table! {
    docs (id) {
        id -> Integer,
        owner -> Text,
        body -> Nullable<Text>,
    }
}

diesel::table! {
    audit (id) {
        id -> Integer,
        note -> Nullable<Text>,
    }
}

/// The replica of `schema` on SQLite with its default flags.
fn replica(schema: &str) -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(schema)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("{error}"));
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    connection.batch_execute(&script.into_vec().join(";\n")).unwrap();
    connection
}

fn insert(connection: &mut SqliteConnection, id: i32, owner: &str) -> Result<usize, DieselError> {
    diesel::insert_into(docs::table)
        .values((docs::id.eq(id), docs::owner.eq(owner), docs::body.eq("text")))
        .execute(connection)
}

/// Asserts that `inserted` failed with SQLSTATE `42703` and `message`.
fn assert_undefined_column(inserted: Result<usize, DieselError>, message: &str) {
    let Err(DieselError::DatabaseError(_, information)) = inserted else {
        panic!("the insert answered {inserted:?}");
    };
    let refused = postgres_error(information.message())
        .unwrap_or_else(|| panic!("{:?} is no replica refusal", information.message()));
    assert_eq!((refused.sqlstate(), refused.message()), (pg::UNDEFINED_COLUMN, message));
}

fn ids(connection: &mut SqliteConnection) -> Vec<i32> {
    docs::table.select(docs::id).order(docs::id).load(connection).unwrap()
}

/// A later `ELSIF` naming an unknown column fails only where the branches
/// before it do not run, and the statements before it run.
#[test]
fn an_elsif_naming_an_unknown_column_fails_only_where_it_is_tested() {
    let mut connection = replica(
        r#"
        CREATE TABLE docs (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, body TEXT);
        CREATE TABLE audit (id INTEGER);
        CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE
          seen integer := NEW.id;
        BEGIN
          INSERT INTO audit (id) VALUES (seen);
          IF NEW.owner = 'alice' THEN
            INSERT INTO audit (id) VALUES (NEW.id * 10);
          ELSIF "nosuch" IS NULL THEN
            INSERT INTO audit (id) VALUES (-1);
          END IF;
          RETURN NEW;
        END $$;
        CREATE TRIGGER audit AFTER INSERT ON docs FOR EACH ROW EXECUTE FUNCTION audit();
        "#,
    );
    insert(&mut connection, 1, "alice").unwrap();
    assert_undefined_column(insert(&mut connection, 2, "bob"), r#"column "nosuch" does not exist"#);
    assert_eq!(ids(&mut connection), [1]);
    let audited: Vec<i32> = audit::table.select(audit::id).load(&mut connection).unwrap();
    assert_eq!(audited, [1, 10]);
}

/// A field of `NEW` or `OLD` the trigger's table lacks fails a run reaching
/// it, and a statement naming both an unknown column and such a field fails
/// on the one written first, as on PostgreSQL 18.
#[test]
fn a_missing_field_of_a_row_fails_in_written_order() {
    let cases = [
        (
            r#"INSERT INTO audit (note) VALUES ("nosuch" || NEW.zz);"#,
            r#"column "nosuch" does not exist"#,
        ),
        (
            r#"INSERT INTO audit (note) VALUES (NEW.zz || "nosuch");"#,
            r#"record "new" has no field "zz""#,
        ),
        (
            "IF NEW.id > 5 AND OLD.zz > 0 THEN RETURN NULL; END IF;",
            r#"record "old" has no field "zz""#,
        ),
    ];
    for (statement, message) in cases {
        let mut connection = replica(&format!(
            "
            CREATE TABLE docs (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, body TEXT);
            CREATE TABLE audit (id INTEGER, note TEXT);
            CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
              {statement}
              RETURN NEW;
            END $$;
            CREATE TRIGGER audit AFTER INSERT ON docs FOR EACH ROW EXECUTE FUNCTION audit();
            "
        ));
        assert_undefined_column(insert(&mut connection, 1, "alice"), message);
        assert_eq!(ids(&mut connection), Vec::<i32>::new());
    }
}
