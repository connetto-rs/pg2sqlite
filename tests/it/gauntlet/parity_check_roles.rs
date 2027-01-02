//! Parity for a `CHECK` the acting roles evaluate differently, and the rows
//! the server delivers to a role that may not evaluate it.

use diesel::{ExpressionMethods, QueryDsl, QueryResult, RunQueryDsl, SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, SqlState, postgres_error};
use sqlstate::pg;

use crate::{
    helpers::postgres::{ServerDatabase, apply, fresh_database},
    test_runtime_role::{act_as, count, deliver, options, replica_with},
};

diesel::table! {
    boxes (id) {
        id -> Integer,
        size -> Nullable<Integer>,
    }
}

diesel::table! {
    orders (id) {
        id -> Integer,
    }
}

/// `alice` may call `fits` and `bob` may not.
const FITS: &str = "
    CREATE ROLE keeper BYPASSRLS;
    CREATE FUNCTION fits(size INT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE
        SET search_path = pg_catalog, pg_temp AS $$ SELECT size > 3 $$;
    REVOKE ALL ON FUNCTION fits(INT) FROM PUBLIC;
    GRANT EXECUTE ON FUNCTION fits(INT) TO alice, keeper;";

/// `boxes` held to `check`, declared on the column, on the table and with an
/// added column.
fn declared(check: &str, grants: &str) -> [String; 3] {
    [
        format!(
            "{FITS} CREATE TABLE boxes (id INT PRIMARY KEY, size INT CHECK ({check})); {grants}"
        ),
        format!(
            "{FITS} CREATE TABLE boxes (id INT PRIMARY KEY, size INT, CHECK ({check})); {grants}"
        ),
        format!(
            "{FITS} CREATE TABLE boxes (id INT PRIMARY KEY); {grants}
             ALTER TABLE boxes ADD COLUMN size INT CHECK ({check});"
        ),
    ]
}

/// The options of a deployment marking the rows it delivers.
fn delivering() -> Pg2SqliteOptions {
    options().with_delivery_function("write_is_exempt")
}

fn both(schema: &str, options: &Pg2SqliteOptions) -> (ServerDatabase, SqliteConnection) {
    let mut postgres = fresh_database();
    apply(postgres.connection(), schema).expect("PostgreSQL takes the schema");
    (postgres, replica_with(schema, options))
}

fn refused(sqlstate: SqlState, message: &str) -> Result<(), (SqlState, String)> {
    Err((sqlstate, message.to_owned()))
}

/// The SQLSTATE and message of a write the replica refuses. SQLite reports a
/// check the table holds in its own words, which stand for PostgreSQL's.
fn on_replica(error: &str, expected: &Result<(), (SqlState, String)>) -> (SqlState, String) {
    if let Err((pg::CHECK_VIOLATION, message)) = expected
        && error.starts_with("CHECK constraint failed: ")
    {
        return (pg::CHECK_VIOLATION, message.clone());
    }
    let refusal = postgres_error(error).unwrap_or_else(|| panic!("not read: {error}"));
    (refusal.sqlstate(), refusal.message().to_owned())
}

/// Whether a write of `role` is taken by both engines, which answer alike.
macro_rules! written {
    ($postgres:expr, $sqlite:expr, $role:expr, $statement:expr) => {{
        // Taking on a role is a session command the query DSL has no form for.
        apply($postgres.connection(), &format!("SET ROLE {}", $role)).expect("act as the role");
        act_as(Some($role));
        let answer: QueryResult<usize> = $statement.execute($postgres.connection());
        let expected = answer.map(drop).map_err(|error| {
            let diesel::result::Error::DatabaseError(_, information) = error else {
                panic!("PostgreSQL fails with {error}");
            };
            let sqlstate = information.sqlstate().expect("PostgreSQL reports a SQLSTATE");
            (sqlstate, information.message().to_owned())
        });
        apply($postgres.connection(), "RESET ROLE").expect("act as the owner");
        let answer: QueryResult<usize> = $statement.execute(&mut $sqlite);
        let answer = answer.map(drop).map_err(|error| on_replica(&error.to_string(), &expected));
        assert_eq!(answer, expected, "{}", $role);
        expected
    }};
}

fn sized(
    id: i32,
    size: i32,
) -> (diesel::dsl::Eq<boxes::id, i32>, diesel::dsl::Eq<boxes::size, i32>) {
    (boxes::id.eq(id), boxes::size.eq(size))
}

/// Delivers a box to the replica of `role`, which must hold it.
fn receives(sqlite: &mut SqliteConnection, role: &str, id: i32) {
    act_as(Some(role));
    deliver(sqlite, &format!("INSERT INTO boxes (id, size) VALUES ({id}, 9)"));
    let held = count(sqlite, &format!("SELECT count(*) FROM boxes WHERE id = {id} AND size = 9"));
    assert_eq!(held, 1, "{role} holds box {id}");
}

#[test]
fn a_role_that_only_reads_a_table_receives_rows_its_check_cannot_judge() {
    let grants = "GRANT SELECT, INSERT, UPDATE ON boxes TO alice; GRANT SELECT ON boxes TO bob;";
    for schema in declared("public.fits(size)", grants) {
        let (mut postgres, mut sqlite) = both(&schema, &options());
        receives(&mut sqlite, "alice", 1);
        receives(&mut sqlite, "bob", 2);
        let insert = |size| diesel::insert_into(boxes::table).values(sized(size, size));
        assert_eq!(written!(postgres, sqlite, "alice", insert(7)), Ok(()));
        let (sqlstate, message) =
            written!(postgres, sqlite, "alice", insert(3)).expect_err("a box too small");
        assert_eq!(sqlstate, pg::CHECK_VIOLATION, "{message}");
    }
}

#[test]
fn a_check_reading_the_role_lets_a_role_that_only_reads_the_table_receive_its_rows() {
    let grants = "GRANT SELECT, INSERT ON boxes TO alice; GRANT SELECT ON boxes TO bob;";
    for schema in declared("size > 3 AND current_user <> 'bob'", grants) {
        let (mut postgres, mut sqlite) = both(&schema, &options());
        receives(&mut sqlite, "bob", 1);
        let insert = diesel::insert_into(boxes::table).values(sized(5, 5));
        assert_eq!(written!(postgres, sqlite, "alice", insert), Ok(()));
    }
}

#[test]
fn a_table_no_role_writes_receives_rows_whatever_its_check_calls() {
    let grants = "GRANT SELECT ON boxes TO alice, bob;";
    let only_keeper = "REVOKE EXECUTE ON FUNCTION fits(INT) FROM alice;";
    for call in ["", only_keeper] {
        for schema in declared("public.fits(size)", &format!("{grants} {call}")) {
            let (_postgres, mut sqlite) = both(&schema, &options());
            receives(&mut sqlite, "alice", 1);
            receives(&mut sqlite, "bob", 2);
        }
    }
}

#[test]
fn a_writer_denied_its_check_is_refused_and_still_receives_rows() {
    for writers in ["alice, bob", "bob"] {
        let grants = format!(
            "GRANT SELECT ON boxes TO alice, bob; GRANT INSERT, UPDATE ON boxes TO {writers};"
        );
        for schema in declared("public.fits(size)", &grants) {
            let (mut postgres, mut sqlite) = both(&schema, &delivering());
            receives(&mut sqlite, "alice", 1);
            receives(&mut sqlite, "bob", 2);
            let insert = diesel::insert_into(boxes::table).values(sized(7, 7));
            assert_eq!(
                written!(postgres, sqlite, "bob", insert),
                refused(pg::INSUFFICIENT_PRIVILEGE, "permission denied for function fits")
            );
        }
    }
}

/// An insert into `orders` writes a box as `keeper`, whoever makes it.
const ORDERS: &str = "
    GRANT SELECT, INSERT ON boxes TO keeper;
    CREATE TABLE orders (id INT PRIMARY KEY);
    GRANT SELECT, INSERT ON orders TO alice, bob;
    CREATE FUNCTION pack() RETURNS TRIGGER LANGUAGE plpgsql SECURITY DEFINER
        SET search_path = pg_catalog, pg_temp
        AS $$ BEGIN INSERT INTO public.boxes (id, size) VALUES (NEW.id, NEW.id); RETURN NEW; END $$;
    ALTER FUNCTION pack() OWNER TO keeper;
    CREATE TRIGGER packed AFTER INSERT ON orders FOR EACH ROW EXECUTE FUNCTION pack();";

#[test]
fn a_body_writing_as_its_owner_is_judged_for_a_role_that_only_reads_the_table() {
    for writer in ["alice", "keeper"] {
        let grants = format!(
            "GRANT SELECT ON boxes TO alice, bob; GRANT INSERT ON boxes TO {writer}; {ORDERS}"
        );
        for schema in declared("public.fits(size)", &grants) {
            let (mut postgres, mut sqlite) = both(&schema, &options());
            receives(&mut sqlite, "bob", 1);
            for role in ["alice", "bob"] {
                let id = if role == "alice" { 7 } else { 8 };
                let insert = |id| diesel::insert_into(orders::table).values(orders::id.eq(id));
                assert_eq!(written!(postgres, sqlite, role, insert(id)), Ok(()));
                let (sqlstate, message) =
                    written!(postgres, sqlite, role, insert(3)).expect_err("a box too small");
                assert_eq!(sqlstate, pg::CHECK_VIOLATION, "{message}");
            }
        }
    }
}

diesel::table! {
    shelves (id) {
        id -> Integer,
    }
}

/// Deleting a shelf deletes its boxes, which evaluates no check.
#[test]
fn a_check_reading_the_role_is_added_to_a_table_a_key_only_deletes_from() {
    let (mut postgres, mut sqlite) = both(
        "CREATE TABLE shelves (id INT PRIMARY KEY);
         CREATE TABLE boxes (id INT PRIMARY KEY REFERENCES shelves ON DELETE CASCADE);
         GRANT SELECT, INSERT, DELETE ON shelves, boxes TO alice;
         GRANT SELECT ON shelves, boxes TO bob;
         ALTER TABLE boxes ADD COLUMN size INT CHECK (current_user <> 'bob');",
        &options(),
    );
    let shelf = diesel::insert_into(shelves::table).values(shelves::id.eq(1));
    assert_eq!(written!(postgres, sqlite, "alice", shelf), Ok(()));
    let insert = diesel::insert_into(boxes::table).values(sized(1, 1));
    assert_eq!(written!(postgres, sqlite, "alice", insert), Ok(()));
    assert_eq!(written!(postgres, sqlite, "alice", diesel::delete(shelves::table)), Ok(()));
    assert_eq!(count(&mut sqlite, "SELECT count(*) FROM boxes"), 0);
}

diesel::table! {
    /// `boxes`, each on a shelf.
    #[sql_name = "boxes"]
    shelved (id) {
        id -> Integer,
        shelf -> Nullable<Integer>,
        size -> Nullable<Integer>,
    }
}

/// Deleting a shelf writes its boxes as `keeper`, who may call `fits`.
#[test]
fn a_key_action_writes_a_table_no_role_writes_for_every_role() {
    for role in ["alice", "bob"] {
        let (mut postgres, mut sqlite) = both(
            &format!(
                "{FITS}
                 CREATE TABLE shelves (id INT PRIMARY KEY);
                 CREATE TABLE boxes (
                     id INT PRIMARY KEY,
                     shelf INT REFERENCES shelves ON DELETE SET NULL,
                     size INT CHECK (public.fits(size))
                 );
                 ALTER TABLE shelves OWNER TO keeper;
                 ALTER TABLE boxes OWNER TO keeper;
                 GRANT SELECT, DELETE ON shelves TO alice, bob;
                 GRANT SELECT ON boxes TO alice, bob;"
            ),
            &options(),
        );
        let rows = "INSERT INTO shelves (id) VALUES (1);
                    INSERT INTO boxes (id, shelf, size) VALUES (1, 1, 9);";
        apply(postgres.connection(), rows).expect("store the shelf");
        act_as(Some(role));
        for row in rows.split_inclusive(';') {
            deliver(&mut sqlite, row);
        }
        assert_eq!(written!(postgres, sqlite, role, diesel::delete(shelves::table)), Ok(()));
        let boxes = shelved::table.select((shelved::id, shelved::shelf, shelved::size));
        let expected = boxes.load::<(i32, Option<i32>, Option<i32>)>(postgres.connection());
        let held = boxes.load::<(i32, Option<i32>, Option<i32>)>(&mut sqlite);
        assert_eq!(held, expected, "{role}");
        assert_eq!(held, Ok(vec![(1, None, Some(9))]), "{role}");
    }
}

#[test]
fn a_check_no_role_may_evaluate_holds_no_row_missing_the_column_it_reads() {
    let grants = "GRANT SELECT ON boxes TO alice; GRANT SELECT (id) ON boxes TO bob;
                  REVOKE EXECUTE ON FUNCTION fits(INT) FROM alice;";
    for schema in declared("public.fits(size)", grants).into_iter().take(2) {
        let (_postgres, mut sqlite) = both(&schema, &delivering());
        for (role, row) in [("alice", "(1, 9)"), ("bob", "(2, NULL)")] {
            act_as(Some(role));
            deliver(&mut sqlite, &format!("INSERT INTO boxes_rls (id, size) VALUES {row}"));
        }
        assert_eq!(count(&mut sqlite, "SELECT count(*) FROM boxes_rls"), 2);
    }
}

/// `pack` writes the box as `keeper`, who may call `fits` where neither role
/// may, and `bob` reads no size.
#[test]
fn a_body_writes_a_column_a_role_cannot_read_under_a_check_it_may_not_evaluate() {
    let grants = format!(
        "GRANT SELECT ON boxes TO alice; GRANT SELECT (id) ON boxes TO bob;
         REVOKE EXECUTE ON FUNCTION fits(INT) FROM alice; {ORDERS}"
    );
    for schema in declared("public.fits(size)", &grants).into_iter().take(2) {
        let (mut postgres, mut sqlite) = both(&schema, &delivering());
        for (role, id) in [("alice", 7), ("bob", 8)] {
            let insert = diesel::insert_into(orders::table).values(orders::id.eq(id));
            assert_eq!(written!(postgres, sqlite, role, insert), Ok(()));
        }
        assert_eq!(count(&mut sqlite, "SELECT count(*) FROM boxes_rls"), 2);
    }
}
