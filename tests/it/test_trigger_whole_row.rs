//! The whole row a trigger reads as `NEW` or `OLD`.
//!
//! `tests/it/gauntlet/parity_whole_row.rs` compares the values with
//! PostgreSQL. These pin what SQLite stores and what is refused.

use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{
    catalogs::BothCatalogs, jsonb_functions, run_translated::run_translated_with,
};

fn options() -> Pg2SqliteOptions {
    jsonb_functions::with_functions(
        Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Text),
    )
}

/// A script whose trigger on `r` runs `body` for `event`, ending with `tail`.
fn script(event: &str, condition: &str, body: &str, tail: &str) -> String {
    format!(
        r#"CREATE TABLE r (id UUID PRIMARY KEY, "Label" TEXT, n INTEGER);
           CREATE TABLE audit (body JSONB, json_body JSON);
           CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
               {body}
               RETURN NULL;
           END $$;
           CREATE TRIGGER t AFTER {event} ON r FOR EACH ROW {condition} EXECUTE FUNCTION f();
           {tail}"#
    )
}

fn refusal(event: &str, condition: &str, body: &str) -> String {
    BothCatalogs::default()
        .sql(&script(event, condition, body, ""))
        .expect("parse")
        .translate(&options())
        .expect_err("the whole row has no translation here")
        .to_string()
}

#[test]
fn a_whole_row_compared_with_equals_is_refused() {
    let message = refusal("UPDATE", "WHEN (OLD = NEW)", "INSERT INTO audit (body) VALUES (NULL);");
    assert!(message.contains("`OLD` reads the whole row of `r`"), "{message}");
}

/// PostgreSQL reads `OLD` in an insert trigger as `NULL`, and SQLite refuses
/// to prepare `OLD.id` inside an insert trigger, so the row is never read.
#[test]
fn a_whole_row_the_event_does_not_have_is_null() {
    let rows = run_translated_with(
        &script(
            "INSERT",
            "",
            "INSERT INTO audit (body, json_body) VALUES (to_jsonb(OLD), row_to_json(OLD));",
            "INSERT INTO r VALUES ('00010203-0405-0607-0809-0a0b0c0d0e0f', 'x', NULL);
             SELECT coalesce(body::text, 'none') || coalesce(json_body::text, 'none') FROM audit;",
        ),
        &options(),
    );
    assert_eq!(rows, [Some("nonenone".to_owned())]);
}

#[test]
fn a_record_assigned_a_row_in_some_branches_only_is_refused() {
    let message = refusal(
        "UPDATE",
        "",
        "DECLARE rec RECORD;
         BEGIN
             IF NEW.n > 0 THEN rec := NEW; END IF;
             INSERT INTO audit (body) VALUES (to_jsonb(rec.n));
         END;",
    );
    assert!(message.contains("`rec` holds a row only after some branches"), "{message}");
}

/// PostgreSQL keeps the row the `IF` chose. SQLite would test the condition
/// again at each field read, over the rows written since.
#[test]
fn a_record_whose_if_condition_reads_a_table_written_before_the_read_is_refused() {
    let message = refusal(
        "UPDATE",
        "",
        "DECLARE rec RECORD;
         BEGIN
             IF EXISTS (SELECT 1 FROM audit) THEN rec := NEW; ELSE rec := OLD; END IF;
             INSERT INTO audit (body) VALUES (NULL);
             INSERT INTO audit (body) VALUES (to_jsonb(rec.n));
         END;",
    );
    assert!(message.contains("`rec` reads `audit`, which the body writes"), "{message}");
}

/// A script whose insert trigger on `r` runs `body` with `r_log` to write,
/// inserting one row and reading back what `r_log` holds.
fn logged(body: &str) -> Vec<Option<String>> {
    run_translated_with(
        &format!(
            r#"CREATE TABLE r (id UUID PRIMARY KEY, "Label" TEXT, n INTEGER);
               CREATE TABLE r_log (id UUID, "Label" TEXT, n INTEGER, extra TEXT);
               CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
               DECLARE rec RECORD;
               BEGIN
                   {body}
                   RETURN NULL;
               END $$;
               CREATE TRIGGER t AFTER INSERT ON r FOR EACH ROW EXECUTE FUNCTION f();
               INSERT INTO r VALUES ('00010203-0405-0607-0809-0a0b0c0d0e0f', 'x', 7);
               SELECT coalesce(id::text, 'null') || ' ' || coalesce("Label", 'null') || ' '
                   || coalesce(n::text, 'null') || ' ' || coalesce(extra, 'none')
               FROM r_log ORDER BY coalesce(extra, '');"#
        ),
        &options(),
    )
}

/// `NEW.*` at the top of a select list or a `VALUES` row stands for each
/// column of the row in order, as does a record holding the row.
#[test]
fn a_starred_row_in_a_list_is_its_columns() {
    let rows = logged(
        r#"INSERT INTO r_log (id, "Label", n) SELECT NEW.*;
           INSERT INTO r_log VALUES (NEW.*, 'values');
           INSERT INTO r_log (extra, id, "Label", n) SELECT NEW."Label", NEW.*;
           rec := NEW;
           INSERT INTO r_log SELECT rec.*, 'record';"#,
    );
    let uuid = "00010203-0405-0607-0809-0a0b0c0d0e0f";
    assert_eq!(
        rows,
        [
            Some(format!("{uuid} x 7 none")),
            Some(format!("{uuid} x 7 record")),
            Some(format!("{uuid} x 7 values")),
            Some(format!("{uuid} x 7 x")),
        ]
    );
}
