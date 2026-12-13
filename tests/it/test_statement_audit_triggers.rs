//! Statement triggers reading transition tables, whose body runs as a row
//! trigger only when it is correct once per changed key.
//!
//! `tests/it/gauntlet/parity_statement_audit_triggers.rs` compares the audit
//! rows of the accepted shapes with PostgreSQL.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlippy::prelude::{
    Constrainer, GenericConstrainer, IdentifierCase, ParseOptions, ParserDB, TriggerFilterInBody,
};
use sqlparser::dialect::SQLiteDialect;

use crate::helpers;

/// The batch whose statement trigger on `items`, firing after `event` with
/// `referencing`, runs `body`.
fn script(event: &str, referencing: &str, body: &str) -> String {
    format!(
        "CREATE TABLE items (namespace_id INTEGER, id INTEGER, name TEXT, \
             PRIMARY KEY (namespace_id, id));
         CREATE TABLE item_audit (namespace_id INTEGER, id INTEGER, name TEXT);
         CREATE FUNCTION audit_items() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             {body}
             RETURN NULL;
         END $$;
         CREATE TRIGGER items_audit AFTER {event} ON items REFERENCING {referencing}
             FOR EACH STATEMENT EXECUTE FUNCTION audit_items();"
    )
}

fn refusal(event: &str, referencing: &str, body: &str) -> String {
    Pg2Sqlite::default()
        .sql(&script(event, referencing, body))
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the body depends on the whole set of changed rows")
        .to_string()
}

const BOTH: &str = "OLD TABLE AS old_rows NEW TABLE AS new_rows";

#[test]
fn the_filter_every_statement_tests_is_the_trigger_condition() {
    let source = script(
        "INSERT",
        "NEW TABLE AS new_rows",
        "INSERT INTO item_audit (namespace_id, id, name) SELECT n.namespace_id, n.id, n.name \
         FROM new_rows n WHERE n.name IS NOT NULL OR n.id > 3;
         INSERT INTO item_audit (namespace_id, id) SELECT added.namespace_id, added.id \
         FROM new_rows added WHERE added.id > 0 AND (added.name IS NOT NULL OR added.id > 3);",
    );
    let statements = helpers::translate_pg(&source, &Pg2SqliteOptions::default())
        .expect("the source translates");
    let script = format!("{};", statements.join(";\n"));
    let replica = ParseOptions::default()
        .with_identifier_case(IdentifierCase::Folded)
        .parse::<SQLiteDialect>(&script)
        .expect("the translation parses as SQLite");
    let constrainer: GenericConstrainer<ParserDB> = TriggerFilterInBody::default().into();
    assert!(constrainer.validate_schema(&replica).is_ok(), "{script}");
}

#[test]
fn an_aggregate_over_the_changed_rows_is_refused() {
    let message = refusal(
        "INSERT",
        "NEW TABLE AS new_rows",
        "INSERT INTO item_audit (id) SELECT count(*) FROM new_rows;",
    );
    assert!(message.contains("aggregates the rows it reads"), "{message}");
}

#[test]
fn a_join_on_part_of_the_primary_key_is_refused() {
    let message = refusal(
        "UPDATE",
        BOTH,
        "INSERT INTO item_audit (id, name) SELECT id, n.name \
         FROM old_rows o JOIN new_rows n USING (id);",
    );
    assert!(message.contains("on other than the primary key"), "{message}");
}

#[test]
fn a_transition_table_read_again_in_a_subquery_is_refused() {
    let message = refusal(
        "INSERT",
        "NEW TABLE AS new_rows",
        "INSERT INTO item_audit (id) SELECT id FROM new_rows \
         WHERE id = (SELECT max(id) FROM new_rows);",
    );
    assert!(message.contains("reads a transition table more than once"), "{message}");
}

#[test]
fn a_limited_read_of_the_changed_rows_is_refused() {
    let message = refusal(
        "DELETE",
        "OLD TABLE AS old_rows",
        "INSERT INTO item_audit (id) SELECT id FROM old_rows ORDER BY id LIMIT 1;",
    );
    assert!(message.contains("orders, limits"), "{message}");
}

#[test]
fn a_body_doing_more_than_inserting_the_changed_rows_is_refused() {
    let message = refusal(
        "INSERT",
        "NEW TABLE AS new_rows",
        "DELETE FROM item_audit WHERE id IN (SELECT id FROM new_rows);",
    );
    assert!(message.contains("runs a statement other than an INSERT"), "{message}");
}
