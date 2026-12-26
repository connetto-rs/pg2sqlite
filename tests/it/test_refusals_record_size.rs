//! The record of what each role is refused, over a schema wide enough that
//! SQLite would not compile it as one statement.

use diesel::{SqliteConnection, result::Error, sqlite::SqliteLimit};
use pg2sqlite_runtime::statement_refusals::Authorizer;

use crate::{
    helpers::{establish_connection, raw_query::execute},
    test_runtime_role::{act_as, authorize, batch, options, register},
};

const TABLES: usize = 20;
const COLUMNS: usize = 60;

/// The translated script of tables `alice` and `bob` may read alone, so the
/// record refuses each an update of every column.
fn wide_script() -> Vec<String> {
    let columns: Vec<String> = (0..COLUMNS).map(|column| format!("c{column} TEXT")).collect();
    let columns = columns.join(", ");
    let tables: Vec<String> = (0..TABLES)
        .map(|table| {
            format!(
                "CREATE TABLE t{table} (id INT PRIMARY KEY, {columns});
                 GRANT SELECT ON t{table} TO alice, bob;"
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
