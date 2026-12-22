//! Where a statement sits relative to a transaction block decides what
//! PostgreSQL does with it, and the translation ignored the question.
//!
//! A second `BEGIN` and an unmatched `COMMIT` are warnings the server shrugs
//! off, and both hard-failed the emitted script. A savepoint outside a
//! transaction block and `CREATE INDEX CONCURRENTLY` inside one are errors the
//! server refuses, and both went through. `SET TRANSACTION` was refused as
//! though it were a configuration parameter deciding name resolution.
//!
//! Every expected value is what PostgreSQL 17.3 answers, measured.

use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};
use run_translated_helper::run_translated_with;

use crate::helpers::{catalogs::BothCatalogs, run_translated as run_translated_helper};

const TABLE: &str = "CREATE TABLE t (a int);";

/// The rows `pg` answers.
fn answer(pg: &str) -> Vec<Option<String>> {
    run_translated_with(pg, &Pg2SqliteOptions::default())
}

/// The refusal `pg` earns.
fn refusal(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("expected a refusal")
        .to_string()
}

fn refusal_parserdb(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("fixture parses")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("expected a refusal")
        .to_string()
}

/// The warnings `pg` emits.
fn warnings(pg: &str) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(pg)
        .expect("fixture parses")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("fixture translates")
        .warnings
}

/// Whether any warning names `construct`.
fn warned_about(pg: &str, construct: &str) -> bool {
    warnings(pg).iter().any(|warning| format!("{warning:?}").contains(construct))
}

#[test]
fn a_table_created_in_a_transaction_left_open_is_rolled_back_with_it() {
    let manifest = BothCatalogs::default()
        .sql(&format!("{TABLE} BEGIN; CREATE TABLE rolled_back (a int);"))
        .expect("fixture parses")
        .translation_manifest(&Pg2SqliteOptions::default())
        .expect("fixture translates");
    let tables: Vec<&str> = manifest.tables.iter().map(|table| table.logical.as_str()).collect();
    assert_eq!(tables, ["t"]);
}

#[test]
fn a_second_begin_inside_a_transaction_is_dropped() {
    // PostgreSQL: WARNING: there is already a transaction in progress, and the
    // insert commits, so the count is 1. SQLite failed the script at the
    // second BEGIN with `cannot start a transaction within a transaction`.
    assert_eq!(
        answer(&format!(
            "{TABLE} BEGIN; BEGIN; INSERT INTO t VALUES (1); COMMIT; SELECT count(*) FROM t;"
        )),
        vec![Some("1".to_string())]
    );
    assert!(
        warned_about(&format!("{TABLE} BEGIN; BEGIN; INSERT INTO t VALUES (1); COMMIT;"), "BEGIN"),
        "dropping the redundant BEGIN is reported"
    );
}

#[test]
fn a_savepoint_outside_a_transaction_block_is_refused() {
    // PostgreSQL: ERROR: SAVEPOINT can only be used in transaction blocks.
    // SQLite opened an implicit transaction and the following write committed.
    let message = refusal(&format!("{TABLE} SAVEPOINT z; INSERT INTO t VALUES (1);"));
    assert!(message.contains("SAVEPOINT"), "{message}");
    assert!(message.contains("transaction block"), "{message}");
}

#[test]
fn savepoints_inside_a_transaction_block_still_work() {
    // Measured on the server: 1 and 3 survive, 2 is rolled back to the
    // savepoint.
    assert_eq!(
        answer(&format!(
            "{TABLE} BEGIN; INSERT INTO t VALUES (1); SAVEPOINT z; \
             INSERT INTO t VALUES (2); ROLLBACK TO SAVEPOINT z; RELEASE SAVEPOINT z; \
             INSERT INTO t VALUES (3); COMMIT; SELECT a FROM t ORDER BY a;"
        )),
        vec![Some("1".to_string()), Some("3".to_string())]
    );
}

#[test]
fn creating_an_index_concurrently_inside_a_transaction_block_is_refused() {
    // PostgreSQL: ERROR: CREATE INDEX CONCURRENTLY cannot run inside a
    // transaction block. The replica built the index and warned only that the
    // lock differs.
    let message =
        refusal(&format!("{TABLE} BEGIN; CREATE INDEX CONCURRENTLY i ON t (a); ROLLBACK;"));
    assert!(message.contains("CONCURRENTLY"), "{message}");
    assert!(message.contains("transaction block"), "{message}");
}

#[test]
fn a_read_only_transaction_is_refused_and_the_message_says_why() {
    // Measured: the insert inside it earns `cannot execute INSERT in a
    // read-only transaction` and the table stays empty, so dropping the clause
    // would turn that error into a write that succeeds.
    let message = refusal_parserdb(&format!(
        "{TABLE} BEGIN; SET TRANSACTION READ ONLY; INSERT INTO t VALUES (1); COMMIT;"
    ));
    assert!(message.contains("read-only"), "{message}");
    assert!(message.contains("query_only"), "{message}");
    assert!(
        !message.contains("resolve"),
        "the old message described a configuration parameter deciding name resolution: {message}"
    );
}

#[test]
fn importing_another_transactions_snapshot_is_refused() {
    // The transaction is meant to see exactly what another one sees, and
    // SQLite has no way to join a snapshot, so dropping it would leave the
    // transaction reading its own.
    let message = refusal_parserdb(&format!(
        "{TABLE} BEGIN; SET TRANSACTION SNAPSHOT '00000003-0000001B-1';"
    ));
    assert!(message.contains("SNAPSHOT"), "{message}");
    assert!(message.to_lowercase().contains("another transaction"), "{message}");
}
