//! A view keeps the output names PostgreSQL gave it when it was created.
//!
//! PostgreSQL binds a view's query at `CREATE VIEW`, expanding `*` and fixing
//! each output's name, so a later added column leaves the view's columns
//! alone. Each scenario was measured on PostgreSQL 18.

use diesel::{Connection, RunQueryDsl, SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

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
    assert_eq!(count_after(&source, &Pg2SqliteOptions::default(), query), expected, "{source}");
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

/// `source` translated over both catalogs and run on SQLite, answering the
/// count `query` reads.
fn count_after(source: &str, options: &Pg2SqliteOptions, query: &str) -> i64 {
    let emitted = BothCatalogs::default()
        .sql(source)
        .unwrap()
        .translate_to_sql(options)
        .unwrap_or_else(|error| panic!("{error}"))
        .into_vec()
        .join(";\n");
    let mut connection = SqliteConnection::establish(":memory:").unwrap();
    connection.batch_execute(&emitted).unwrap_or_else(|error| panic!("{error}\n{emitted}"));
    diesel::sql_query(format!("SELECT count(*) AS n FROM ({query})"))
        .get_result::<Count>(&mut connection)
        .unwrap_or_else(|error| panic!("{error}"))
        .n
}

const LISTED: &str = "CREATE TABLE s (x INT PRIMARY KEY, y TEXT NOT NULL);
     CREATE VIEW v (a, b) AS SELECT x, y FROM s;";

#[test]
fn a_write_through_a_view_lands_on_the_columns_its_list_names() {
    let source = format!(
        "{LISTED}
         INSERT INTO v (b, a) VALUES ('q', 1), ('w', 2);
         UPDATE v SET b = 'r' WHERE a = 1;
         DELETE FROM v WHERE a = 2;"
    );
    let options = Pg2SqliteOptions::default();
    assert_eq!(count_after(&source, &options, "SELECT 1 FROM s WHERE x = 1 AND y = 'r'"), 1);
    assert_eq!(count_after(&source, &options, "SELECT 1 FROM s"), 1);
}

#[test]
fn a_view_held_as_a_table_takes_its_listed_names() {
    let source = format!(
        "CREATE ROLE app;
         CREATE ROLE mover;
         {LISTED}
         ALTER TABLE s OWNER TO mover;
         ALTER VIEW v OWNER TO mover;
         GRANT SELECT ON v TO app;"
    );
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_delivery_function("server_delivery")
        .with_deployment(crate::helpers::deployment::deployment(["app"], []))
        .acting_as("app");
    let columns = "SELECT 1 FROM pragma_table_info('v') WHERE name IN ('a', 'b')";
    assert_eq!(count_after(&source, &options, columns), 2);
    assert_eq!(
        count_after(
            &source,
            &options,
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'v'"
        ),
        1
    );
}
