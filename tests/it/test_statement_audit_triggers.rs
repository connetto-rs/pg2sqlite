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
    refusal_of(&script(event, referencing, body))
}

fn refusal_of(source: &str) -> String {
    Pg2Sqlite::default()
        .sql(source)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the trigger cannot run once per changed row")
        .to_string()
}

#[test]
fn each_body_not_correct_once_per_changed_row_is_refused() {
    let insert = |body: &str| ("INSERT", "NEW TABLE AS new_rows", body.to_owned());
    let update = |body: &str| ("UPDATE", BOTH, body.to_owned());
    let cases = [
        (
            insert("RETURN (SELECT NULL FROM new_rows LIMIT 1);"),
            "returns a value read from a transition table",
        ),
        (insert("PERFORM 1;"), "runs a step other than an INSERT or a RETURN"),
        (
            insert("INSERT INTO item_audit (id) SELECT id FROM new_rows ON CONFLICT DO NOTHING;"),
            "ON CONFLICT or RETURNING",
        ),
        (insert("INSERT INTO item_audit DEFAULT VALUES;"), "inserts rows read from no transition"),
        (insert("INSERT INTO item_audit (id) SELECT 1;"), "inserts rows read from no transition"),
        (insert("INSERT INTO item_audit (id) VALUES (1);"), "inserts rows that are not one SELECT"),
        (
            insert("INSERT INTO item_audit (id) SELECT OLD.id FROM new_rows;"),
            "reads OLD or NEW, which a statement trigger holds as NULL",
        ),
        (
            insert("INSERT INTO item_audit (id) SELECT n.id FROM new_rows n WHERE NEW IS NULL;"),
            "reads OLD or NEW, which a statement trigger holds as NULL",
        ),
        (
            insert(
                "INSERT INTO item_audit (id) SELECT n.id FROM items i \
                 JOIN new_rows n ON n.id = i.id;",
            ),
            "FROM does not start with a transition table",
        ),
        (
            insert("INSERT INTO item_audit (id) SELECT n.k FROM new_rows AS n (a, k, b);"),
            "renaming its columns",
        ),
        (
            update(
                "INSERT INTO item_audit (id) SELECT id FROM old_rows o \
                 JOIN new_rows AS n (namespace_id, id, label) USING (namespace_id, id);",
            ),
            "renaming its columns",
        ),
        (
            update(
                "INSERT INTO item_audit (id) SELECT n.id FROM old_rows o JOIN new_rows n \
                 ON o.namespace_id = n.namespace_id AND o.id = n.id;",
            ),
            "joins its transition tables other than with USING",
        ),
        (
            update(
                "INSERT INTO item_audit (name) SELECT name FROM old_rows o \
                 JOIN new_rows n USING (namespace_id, id);",
            ),
            "reads a column of a transition table without naming the table",
        ),
        (
            insert(
                "INSERT INTO item_audit (id) SELECT n.id FROM new_rows n \
                 LEFT JOIN items i ON i.id = n.id;",
            ),
            "joins another relation other than with an inner join",
        ),
        (
            insert(
                "INSERT INTO item_audit (id) SELECT n.id FROM new_rows n \
                 JOIN (items i JOIN new_rows m ON m.id = i.id) ON i.id = n.id;",
            ),
            "reads a transition table more than once",
        ),
        (
            insert(
                "INSERT INTO item_audit (id) SELECT n.id FROM new_rows n \
                 WHERE EXISTS (SELECT 1 FROM items n WHERE n.id = 1);",
            ),
            "names another relation as it names a transition table",
        ),
        (
            update(
                "INSERT INTO item_audit SELECT * FROM old_rows \
                 JOIN new_rows USING (namespace_id, id);",
            ),
            "reads * over more than one relation",
        ),
        (
            insert("INSERT INTO item_audit (id) SELECT DISTINCT id FROM new_rows;"),
            "groups, deduplicates or orders the rows it reads",
        ),
    ];
    for ((event, referencing, body), reason) in cases {
        let message = refusal(event, referencing, &body);
        assert!(message.contains(reason), "{body}\n{message}");
    }
    let declaring = script("INSERT", "NEW TABLE AS new_rows", "")
        .replace("BEGIN", "DECLARE counted integer; BEGIN");
    let message = refusal_of(&declaring);
    assert!(message.contains("declares variables or handles errors"), "{message}");
}

#[test]
fn a_statement_trigger_without_its_function_is_refused() {
    let message = refusal_of(
        "CREATE TABLE items (id INTEGER PRIMARY KEY);
         CREATE TRIGGER items_audit AFTER INSERT ON items REFERENCING NEW TABLE AS new_rows
             FOR EACH STATEMENT EXECUTE FUNCTION audit_items();",
    );
    assert!(message.contains("body not found"), "{message}");
}

/// A shared conjunct that calls a function, reads another relation or holds
/// a subquery answers per statement, so each statement keeps testing it.
#[test]
fn a_filter_answering_per_statement_stays_in_each_statement() {
    let filter = "n.id > 0 AND random() > 0.5 AND one = 1 \
                  AND NOT EXISTS (SELECT 1 FROM item_audit WHERE item_audit.id = n.id)";
    let source = script(
        "INSERT",
        "NEW TABLE AS new_rows",
        &format!(
            "INSERT INTO item_audit (id) SELECT n.id FROM new_rows n \
             CROSS JOIN (SELECT 1 AS one) extra WHERE {filter};
             INSERT INTO item_audit (id) SELECT n.id FROM new_rows n \
             CROSS JOIN (SELECT 1 AS one) extra WHERE {filter};"
        ),
    );
    let statements = helpers::translate_pg(&source, &Pg2SqliteOptions::default())
        .expect("the source translates");
    let trigger = statements
        .iter()
        .find(|statement| statement.starts_with("CREATE TRIGGER"))
        .expect("the trigger is translated");
    let (head, body) = trigger.split_once(" BEGIN ").expect("the trigger has a body");
    assert!(head.ends_with("WHEN NEW.id > 0"), "{trigger}");
    for kept in ["random()", "one = 1", "NOT EXISTS"] {
        assert_eq!(body.matches(kept).count(), 2, "{kept} in {trigger}");
    }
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
        .parse(&SQLiteDialect {}, &script)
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
