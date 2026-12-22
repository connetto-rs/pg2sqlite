//! A PL/pgSQL assignment in a trigger body runs where PostgreSQL runs it.
//!
//! A variable is read back by substituting its value at each read, so an
//! assignment is not a statement of its own. A value that raises, such as a
//! helper's check, has to run even when nothing reads the variable. A
//! PL/pgSQL helper assigned to a variable runs its body where the assignment
//! stands, and a call with no SQLite translation is refused wherever it is
//! assigned.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::{errors::Error, prelude::Pg2SqliteOptions};

use crate::{
    helpers::{catalogs::BothCatalogs, raw_query},
    params,
};

fn translated(body: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    let statements = BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE t (id INT PRIMARY KEY, val INT);
             CREATE FUNCTION require_positive(target INT) RETURNS BOOLEAN LANGUAGE plpgsql AS $$
             BEGIN
                 IF target < 0 THEN RAISE EXCEPTION 'negative'; END IF;
                 RETURN target > 10;
             END $$;
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$;
             CREATE TRIGGER go BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
        ))?
        .translate_to_sql(options)?;
    Ok(statements.into_vec().iter().map(ToString::to_string).collect())
}

fn applied(body: &str) -> SqliteConnection {
    let options = Pg2SqliteOptions::default();
    let statements = translated(body, &options)
        .unwrap_or_else(|error| panic!("the trigger should translate: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in &statements {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// Inserts `(id, val)`.
fn insert(connection: &mut SqliteConnection, id: i64, val: i64) -> QueryResult<usize> {
    raw_query::execute(connection, "INSERT INTO t VALUES (?1, ?2)", params![id, val])
}

/// Whether inserting `(id, val)` succeeds.
fn inserts(connection: &mut SqliteConnection, id: i64, val: i64) -> bool {
    insert(connection, id, val).is_ok()
}

/// The error inserting `(id, val)` fails with.
fn insert_error(connection: &mut SqliteConnection, id: i64, val: i64) -> String {
    insert(connection, id, val).expect_err("the insert should fail").to_string()
}

fn stored_ids(connection: &mut SqliteConnection) -> Vec<i64> {
    raw_query::query(connection, "SELECT id FROM t ORDER BY id", [])
        .expect("query")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The helper's body runs where the assignment stands, and the variable reads
/// what it returned.
#[test]
fn a_helper_assigned_to_a_read_variable_runs_its_body_and_returns_its_value() {
    let mut connection = applied(
        "DECLARE large BOOLEAN;
         BEGIN
             large := require_positive(NEW.val);
             IF large THEN RETURN NULL; END IF;
             RETURN NEW;
         END",
    );
    assert!(inserts(&mut connection, 1, 5));
    assert!(inserts(&mut connection, 2, 50), "50 is large and vetoed without an error");
    assert!(insert_error(&mut connection, 3, -1).contains("negative"));
    assert_eq!(stored_ids(&mut connection), vec![1]);
}

/// The assignment in the branch not taken runs no helper body.
#[test]
fn a_helper_assigned_inside_a_branch_runs_only_when_the_branch_does() {
    let mut connection = applied(
        "DECLARE large BOOLEAN;
         BEGIN
             IF NEW.val > 100 THEN
                 large := require_positive(NEW.val - 200);
             END IF;
             RETURN NEW;
         END",
    );
    assert!(inserts(&mut connection, 1, 50), "val 50 takes no branch");
    assert!(insert_error(&mut connection, 2, 150).contains("negative"), "val 150 checks -50");
    assert!(inserts(&mut connection, 3, 250), "val 250 checks 50");
    assert_eq!(stored_ids(&mut connection), vec![1, 3]);
}

/// PostgreSQL skips the right operand of `AND` once the left one is false, so
/// a body that would run on every test has no equivalent.
#[test]
fn a_helper_assigned_where_postgres_may_skip_it_is_refused() {
    let error = translated(
        "DECLARE large BOOLEAN;
         BEGIN
             large := NEW.val > 0 AND require_positive(NEW.val);
             RETURN NEW;
         END",
        &Pg2SqliteOptions::default(),
    )
    .expect_err("the helper may be skipped");
    let message = error.to_string();
    assert!(message.contains("require_positive()") && message.contains("skip"), "{message}");
}
