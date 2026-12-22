//! A view keeps the output names PostgreSQL gave it when it was created.
//!
//! PostgreSQL binds a view's query at `CREATE VIEW`, expanding `*` and fixing
//! each output's name, so a later added column leaves the view's columns
//! alone. Each scenario was measured on PostgreSQL 18.

use diesel::{Connection, RunQueryDsl, SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

#[derive(diesel::QueryableByName)]
struct Count {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    n: i64,
}

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, a INT NOT NULL, c INT, b INT UNIQUE);
     INSERT INTO t (id, a, c, b) VALUES (1, 1, 0, 1);";

/// `view`, created on `t`, read by `query` once `changes` ran in the same
/// batch, asserting `query` counts `expected` rows.
fn assert_counts(view: &str, changes: &str, query: &str, expected: i64) {
    let source = format!("{TABLE}\n{view}\n{changes}");
    let emitted = BothCatalogs::default()
        .sql(&source)
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("{error}"))
        .into_vec()
        .join(";\n");
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    connection.batch_execute(&emitted).unwrap_or_else(|error| panic!("{error}\n{emitted}"));
    let counted = diesel::sql_query(format!("SELECT count(*) AS n FROM ({query})"))
        .get_result::<Count>(&mut connection)
        .unwrap_or_else(|error| panic!("{error}"))
        .n;
    assert_eq!(counted, expected, "{source}");
}

#[test]
fn a_wildcard_keeps_its_columns_across_an_added_column() {
    for view in [
        "CREATE VIEW v AS SELECT * FROM t;",
        "CREATE VIEW v AS SELECT * FROM (SELECT * FROM t) AS s;",
        "CREATE VIEW v AS WITH q AS (SELECT * FROM t) SELECT q.* FROM q;",
    ] {
        assert_counts(
            view,
            "ALTER TABLE t ADD COLUMN z INT;",
            "SELECT * FROM pragma_table_info('v')",
            4,
        );
    }
}

#[test]
fn a_wildcard_over_renamed_alias_columns_keeps_them() {
    assert_counts(
        "CREATE VIEW v AS SELECT p.* FROM t AS p(k, m);",
        "",
        "SELECT * FROM v WHERE c >= 0 AND k = 1",
        1,
    );
}
