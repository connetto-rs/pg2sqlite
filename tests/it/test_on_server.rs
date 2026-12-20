//! Batches translated over the catalog of the PostgreSQL server they run on.

use std::sync::LazyLock;

use pg_diesel::test_support::Pool;
use pg2sqlite::{
    postgres::Server,
    prelude::{Error, Pg2Sqlite, Pg2SqliteOptions, Script},
};

static POOL: LazyLock<Pool> =
    LazyLock::new(|| Pool::from_env(std::env::temp_dir()).expect("the pool's variables parse"));

/// The SQL `sql` translates to when run on an empty database of a leased
/// cluster.
fn on_server(sql: &str) -> Result<Script<String>, Error> {
    let lease = POOL.lease().expect("a cluster comes free");
    let translated = {
        let database = lease.create_database().expect("the database is created");
        let mut connection = database.connect().expect("the database accepts");
        let mut server = Server::new(&mut connection, ["public"]);
        Pg2Sqlite::default()
            .sql(sql)?
            .on_server(&mut server)
            .translate_to_sql(&Pg2SqliteOptions::default())
    };
    lease.close().expect("the cluster resets");
    translated
}

/// The SQL `sql` translates to over the catalog parsed from it.
fn local(sql: &str) -> Script<String> {
    Pg2Sqlite::default()
        .sql(sql)
        .expect("the batch parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("the batch translates")
}

#[test]
fn an_unnamed_index_in_a_transaction_block_translates_alike_over_both_catalogs() {
    let sql = r#"CREATE TABLE t (id INT, "Name" TEXT);
                 BEGIN;
                 CREATE INDEX ON t ("Name");
                 ALTER TABLE t ADD COLUMN extra INT;
                 COMMIT;"#;
    assert_eq!(on_server(sql).expect("the server runs the batch"), local(sql));
}

#[test]
fn a_transaction_block_left_open_rolls_back_alike_over_both_catalogs() {
    let sql = "CREATE TABLE kept (id INT);
               BEGIN;
               CREATE TABLE gone (id INT);";
    assert_eq!(on_server(sql).expect("the server runs the batch"), local(sql));
}

#[test]
fn a_statement_the_server_refuses_reports_its_sqlstate_text_and_offset() {
    let sql = "CREATE TABLE t (id INT);\nINSERT INTO t VALUES ('x');";
    let Err(Error::ServerRefusal(refusal)) = on_server(sql) else {
        panic!("the server refuses the insert");
    };
    assert_eq!(refusal.sqlstate(), sqlstate::pg::INVALID_TEXT_REPRESENTATION);
    assert_eq!(refusal.message(), r#"invalid input syntax for type integer: "x""#);
    assert_eq!(refusal.statement(), "INSERT INTO t VALUES ('x')");
    assert_eq!(refusal.offset(), 25);
}
