//! The record of what each role is refused, over a schema wide enough that
//! SQLite would not compile it as one statement.

use diesel::{prelude::*, result::Error, sqlite::SqliteLimit};
use pg2sqlite_runtime::statement_refusals::Authorizer;

use crate::{
    helpers::{establish_connection, raw_query::execute},
    test_runtime_role::{act_as, authorize, batch, count, options, register, replica},
};

const TABLES: usize = 20;
const COLUMNS: usize = 60;

/// The translated script of tables `alice` and `bob` may update one column of,
/// so the record names each other column.
fn wide_script() -> Vec<String> {
    let columns: Vec<String> = (0..COLUMNS).map(|column| format!("c{column} TEXT")).collect();
    let columns = columns.join(", ");
    let tables: Vec<String> = (0..TABLES)
        .map(|table| {
            format!(
                "CREATE TABLE t{table} (id INT PRIMARY KEY, {columns});
                 GRANT SELECT, UPDATE (id) ON t{table} TO alice, bob;"
            )
        })
        .collect();
    let script = batch(&tables.concat()).translate(&options()).expect("translate");
    script.iter().map(ToString::to_string).collect()
}

fn writes_the_record(statement: &str) -> bool {
    statement.starts_with("INSERT INTO pg2sqlite_statement_refusals")
}

/// A connection having run `statements` under the statement size diesel deems
/// safe.
fn limited<'a>(statements: impl IntoIterator<Item = &'a String>) -> SqliteConnection {
    let mut connection = establish_connection();
    register(&mut connection);
    connection
        .set_limit(SqliteLimit::VdbeOp, SqliteLimit::SAFE_VDBE_OP_LIMIT)
        .expect("set the limit");
    act_as(None);
    for statement in statements {
        execute(&mut connection, statement, []).unwrap_or_else(|error| {
            panic!("{error}\n{}", statement.chars().take(200).collect::<String>())
        });
    }
    connection
}

#[test]
fn a_wide_schema_records_every_refusal_under_the_safe_statement_size() {
    let mut connection = limited(&wide_script());
    for role in ["alice", "bob"] {
        let authorizer = authorize(&mut connection, role);
        for table in 0..TABLES {
            for column in [0, COLUMNS - 1] {
                let update = format!("UPDATE t{table} SET c{column} = 'x'");
                let error = execute(&mut connection, &update, []).expect_err("a refused update");
                assert_eq!(
                    authorizer.refusal(&error).as_deref(),
                    Some(format!("42501: permission denied for table t{table}").as_str()),
                    "{role}: {update}"
                );
            }
        }
    }
}

#[test]
fn a_record_cut_short_covers_no_role_it_left_unfinished() {
    let script = wide_script();
    let writes: Vec<usize> =
        (0..script.len()).filter(|&index| writes_the_record(&script[index])).collect();
    assert!(writes.len() > 1, "the record should take several statements");
    let mut connection = limited(&script[..writes[0]]);
    for &write in &writes[..writes.len() - 1] {
        execute(&mut connection, &script[write], []).expect("a part of the record");
        for role in ["alice", "bob"] {
            assert!(
                matches!(Authorizer::load(&mut connection, role), Err(Error::NotFound)),
                "{role} is covered by a part of the record"
            );
        }
    }
    execute(&mut connection, &script[writes[writes.len() - 1]], []).expect("the last part");
    for role in ["alice", "bob"] {
        Authorizer::load(&mut connection, role).expect("the whole record covers the role");
    }
}

/// `ledger` neither role may update, `notes` alice may update one column of,
/// a view of each, and `ledger_part`, whose columns alice is refused on the
/// view and on the table under it.
const SHARED: &str = "
CREATE TABLE ledger (id INT PRIMARY KEY, amount INT, note TEXT);
CREATE TABLE notes (id INT PRIMARY KEY, body TEXT, tag TEXT);
CREATE TABLE sealed (id INT PRIMARY KEY, word TEXT);
CREATE VIEW ledger_view WITH (security_invoker = true) AS SELECT id, amount FROM ledger;
CREATE VIEW notes_view WITH (security_invoker = true) AS SELECT id, body FROM notes;
GRANT SELECT ON ledger, notes TO alice, bob;
GRANT UPDATE (body) ON notes TO alice;
CREATE VIEW ledger_part WITH (security_invoker = true) AS SELECT id, amount FROM ledger;
GRANT SELECT, UPDATE ON ledger_view, notes_view TO alice, bob;
GRANT SELECT, UPDATE (id) ON ledger_part TO alice;";

#[test]
fn an_update_refused_on_every_column_is_refused_whichever_it_assigns() {
    let mut connection = replica(SHARED);
    for (role, update, relation) in [
        ("alice", "UPDATE ledger SET amount = 1 WHERE false", Some("table ledger")),
        ("alice", "UPDATE ledger SET NOTE = 'x', id = 2 WHERE false", Some("table ledger")),
        ("alice", "UPDATE ledger_view SET amount = 1 WHERE false", Some("table ledger")),
        ("alice", "UPDATE ledger_part SET id = 2 WHERE false", Some("table ledger")),
        ("alice", "UPDATE ledger_part SET amount = 1 WHERE false", Some("view ledger_part")),
        ("alice", "UPDATE notes SET tag = 'x' WHERE false", Some("table notes")),
        ("alice", "UPDATE notes SET body = 'x', tag = 'x' WHERE false", Some("table notes")),
        ("alice", "UPDATE notes SET body = 'x' WHERE false", None),
        ("alice", "UPDATE notes_view SET id = 2 WHERE false", Some("table notes")),
        ("alice", "UPDATE notes_view SET body = 'x' WHERE false", None),
        ("bob", "UPDATE notes SET body = 'x' WHERE false", Some("table notes")),
        ("bob", "UPDATE notes_view SET body = 'x' WHERE false", Some("table notes")),
    ] {
        let authorizer = authorize(&mut connection, role);
        let answer = execute(&mut connection, update, []);
        let refused = answer.as_ref().err().and_then(|error| authorizer.refusal(error));
        let expected = relation.map(|relation| format!("42501: permission denied for {relation}"));
        assert_eq!(refused, expected, "{role}: {update}: {answer:?}");
        assert_eq!(answer.is_err(), relation.is_some(), "{role}: {update}: {answer:?}");
    }
}

#[test]
fn a_command_refused_whole_takes_one_row() {
    let mut connection = replica(SHARED);
    let mut rows = |role: &str, relation: &str, command: &str| {
        let recorded = |named: &str| {
            format!(
                "SELECT count(*) FROM pg2sqlite_statement_refusals WHERE role = '{role}' AND \
                 relation = '{relation}' AND command = '{command}' AND only_column IS {named} NULL"
            )
        };
        (count(&mut connection, &recorded("")), count(&mut connection, &recorded("NOT")))
    };
    assert_eq!(rows("alice", "ledger", "UPDATE"), (1, 0));
    assert_eq!(rows("alice", "ledger_view", "UPDATE"), (1, 0));
    assert_eq!(rows("alice", "ledger_part", "UPDATE"), (0, 2));
    assert_eq!(rows("alice", "notes", "UPDATE"), (0, 2));
    assert_eq!(rows("alice", "notes_view", "UPDATE"), (0, 1));
    assert_eq!(rows("bob", "notes", "UPDATE"), (1, 0));
    assert_eq!(rows("alice", "sealed", "SELECT"), (1, 0));
}

mod before {
    diesel::table! {
        /// The record as a runtime reads it that knows no `UPDATE` refused on
        /// every column.
        pg2sqlite_statement_refusals (id) {
            id -> Integer,
            role -> Text,
            column_name -> Nullable<Text>,
        }
    }
}

#[test]
fn a_runtime_that_would_misread_the_record_fails_to_load_it() {
    use before::pg2sqlite_statement_refusals::dsl;
    let mut connection = replica(SHARED);
    let error = dsl::pg2sqlite_statement_refusals
        .filter(dsl::role.eq("alice"))
        .select(dsl::column_name)
        .load::<Option<String>>(&mut connection)
        .expect_err("the column has another name");
    assert!(error.to_string().contains("no such column"), "{error}");
}
