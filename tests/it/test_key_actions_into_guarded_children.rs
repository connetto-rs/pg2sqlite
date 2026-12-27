//! Foreign key actions writing rows the acting role may not write itself.
//!
//! PostgreSQL runs a key's `CASCADE`, `SET NULL` and `SET DEFAULT` as the
//! referencing table's owner and without row security, so a role rekeying or
//! deleting a parent it may write moves or deletes child rows its grants and
//! policies keep it from writing.

use diesel::{
    connection::SimpleConnection,
    prelude::*,
    sql_types::{Integer, Nullable},
    sqlite::SqliteConnection,
};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
    support::transaction::transaction,
};

diesel::table! {
    /// The referenced table.
    parents (id) {
        /// Primary key.
        id -> Integer,
    }
}

diesel::define_sql_function! {
    /// Whether the connection writes past the generated guards.
    fn key_action_exempt() -> diesel::sql_types::Bool;
}

/// A row of a table holding one key column.
#[derive(QueryableByName, Debug, PartialEq, Eq)]
struct Row {
    #[diesel(sql_type = Integer)]
    id: i32,
    #[diesel(sql_type = Nullable<Integer>)]
    parent_id: Option<i32>,
}

/// How the acting role may write `children`, with the table its rows are
/// stored in.
struct Situation {
    name: &'static str,
    sql: &'static str,
    storage: &'static str,
}

const SITUATIONS: [Situation; 4] = [
    Situation {
        name: "read-only under row security",
        sql: "ALTER TABLE children ENABLE ROW LEVEL SECURITY;
              GRANT SELECT ON children TO app;
              CREATE POLICY children_select ON children FOR SELECT TO app USING (true);",
        storage: "children_rls",
    },
    Situation {
        name: "read-only without row security",
        sql: "GRANT SELECT ON children TO app;",
        storage: "children",
    },
    Situation {
        name: "writable, no row passing the update and delete policies",
        sql: "ALTER TABLE children ENABLE ROW LEVEL SECURITY;
              GRANT SELECT, UPDATE, DELETE ON children TO app;
              CREATE POLICY children_select ON children FOR SELECT TO app USING (true);
              CREATE POLICY children_update ON children FOR UPDATE TO app USING (false);
              CREATE POLICY children_delete ON children FOR DELETE TO app USING (false);",
        storage: "children_rls",
    },
    Situation {
        name: "writable, the select policy hiding the row the action leaves",
        sql: "ALTER TABLE children ENABLE ROW LEVEL SECURITY;
              GRANT SELECT, UPDATE, DELETE ON children TO app;
              CREATE POLICY children_select ON children FOR SELECT TO app
                  USING (parent_id = 1);
              CREATE POLICY children_update ON children FOR UPDATE TO app USING (true);
              CREATE POLICY children_delete ON children FOR DELETE TO app USING (true);",
        storage: "children_rls",
    },
];

/// `parents`, which the acting role reads and writes, and `children`, whose
/// `parent_id` declares `key`, followed by `situation`.
fn script(key: &str, situation: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE TABLE parents (id INT PRIMARY KEY);
         GRANT SELECT, UPDATE, DELETE ON parents TO app;
         CREATE TABLE children (id INT PRIMARY KEY, parent_id INT DEFAULT 2 {key});
         {situation}"
    )
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("key_action_exempt")
        .acting_as("app")
}

/// Runs `sql` as the server applies its rows, exempt from the generated
/// guards.
fn deliver(connection: &mut SqliteConnection, sql: &str) {
    key_action_exempt_utils::register_nondeterministic_impl(connection, || true)
        .expect("exempt the delivery");
    connection.batch_execute(sql).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    key_action_exempt_utils::register_nondeterministic_impl(connection, || false)
        .expect("end the exemption");
}

/// `pg` translated and applied to a fresh connection, with the statements a
/// `COMMIT` has to run first.
fn replica(pg: &str) -> (SqliteConnection, Vec<String>) {
    let script = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&options())
        .unwrap_or_else(|error| panic!("{error}\n{pg}"));
    let before_commit = script.before_commit.clone();
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    key_action_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("register the exemption");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    (connection, before_commit)
}

/// The replica of `children` declaring `key` in `situation`, holding parents
/// 1 and 2, child 1 referencing parent 1, child 2 referencing none and child
/// 3 referencing parent 2.
fn children_replica(key: &str, situation: &Situation) -> SqliteConnection {
    let (mut connection, _) = replica(&script(key, situation.sql));
    deliver(
        &mut connection,
        &format!(
            "INSERT INTO parents (id) VALUES (1), (2);
             INSERT INTO {} (id, parent_id) VALUES (1, 1), (2, NULL), (3, 2);",
            situation.storage
        ),
    );
    connection
}

/// Every row of `table`, in key order.
fn rows(connection: &mut SqliteConnection, table: &str) -> Vec<Row> {
    diesel::sql_query(format!("SELECT id, parent_id FROM {table} ORDER BY id"))
        .load(connection)
        .unwrap_or_else(|error| panic!("read {table}: {error}"))
}

fn row(id: i32, parent_id: Option<i32>) -> Row {
    Row { id, parent_id }
}

/// Runs `write` on the replica of `children` declaring `key` in every
/// situation, expecting `children` to hold `expected` after it.
fn assert_action(key: &str, write: &str, expected: &[Row]) {
    for situation in &SITUATIONS {
        let mut connection = children_replica(key, situation);
        connection
            .batch_execute(write)
            .unwrap_or_else(|error| panic!("{key}, {}: {error}", situation.name));
        assert_eq!(rows(&mut connection, situation.storage), expected, "{key}, {}", situation.name);
        assert_eq!(
            parents(&mut connection),
            if write.starts_with("UPDATE") { vec![2, 4] } else { vec![2] },
            "{key}, {}",
            situation.name
        );
    }
}

fn parents(connection: &mut SqliteConnection) -> Vec<i32> {
    parents::table.select(parents::id).order(parents::id).load(connection).expect("read parents")
}

#[test]
fn on_update_cascade_rekeys_the_children() {
    assert_action(
        "REFERENCES parents (id) ON UPDATE CASCADE",
        "UPDATE parents SET id = 4 WHERE id = 1",
        &[row(1, Some(4)), row(2, None), row(3, Some(2))],
    );
}

#[test]
fn a_deferred_key_runs_its_action_at_the_parent_write() {
    let pg = script(
        "REFERENCES parents (id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED",
        SITUATIONS[0].sql,
    );
    let (mut connection, before_commit) = replica(&pg);
    deliver(
        &mut connection,
        "INSERT INTO parents (id) VALUES (1); INSERT INTO children_rls VALUES (1, 1);",
    );
    connection.batch_execute("BEGIN; DELETE FROM parents WHERE id = 1;").expect("delete");
    assert_eq!(rows(&mut connection, "children_rls"), Vec::new());
    connection.batch_execute("ROLLBACK").expect("roll back");
    transaction(&mut connection, &before_commit, "DELETE FROM parents WHERE id = 1")
        .expect("the delete commits");
    assert_eq!(rows(&mut connection, "children_rls"), Vec::new());
}
