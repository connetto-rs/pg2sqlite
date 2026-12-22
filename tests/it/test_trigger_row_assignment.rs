//! A plpgsql trigger assigning to `NEW.<column>`, which changes the row being
//! written.
//!
//! SQLite has no writable `NEW`, so the assignment is emulated with an
//! `UPDATE ... WHERE rowid = NEW.rowid` over the row just written. The
//! assigned value is PostgreSQL and has to be translated like any other
//! expression, which is what these tests execute.
//!
//! Expected values measured on PostgreSQL 16 with the session zone at UTC:
//! `json_typeof('1'::json)` is `number`, `greatest(0, 1)` is 1,
//! `'abc' ILIKE 'A%'` is true, and `'2023-01-15 12:00:00'::timestamp AT TIME
//! ZONE 'UTC'` read back as a timestamp is unchanged.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// Translates `pg`, asserts the refusal names `target` as the thing being
/// assigned to, and returns the message so a caller can pin which of the two
/// wordings it got.
///
/// Also asserts the parser's own complaint is gone. Before this rule existed
/// the rewrite produced `NEW.SET txt = ...` and the failure read
/// `Expected: an SQL statement, found: NEW`, whose body dump happens to contain
/// the target too, so an assertion that only looked for the target would pass
/// on the old behaviour.
fn assert_refuses(pg: &str, target: &str) -> String {
    let message = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("an assignment to a qualified target outside the recognised shape")
        .to_string();

    assert!(
        message.contains(&format!("assigning to `{target}`")),
        "the refusal should name the assignment target: {message}"
    );
    assert!(
        !message.contains("Expected: an SQL statement"),
        "the refusal should replace the parser's complaint, not sit behind it: {message}"
    );
    message
}

/// The wording for a target that is a plpgsql local, which is everything else.
const RECORD_LOCAL: &str = "no plpgsql record variable to hold the change";

/// A trigger function whose body is `body`, on a table with a text column.
fn script_with_body(body: &str) -> String {
    format!(
        "CREATE TABLE t (id INT PRIMARY KEY, txt TEXT);
         CREATE FUNCTION f() RETURNS TRIGGER AS $$
         BEGIN
             {body}
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
    )
}

/// The refusal names the statement that keeps the body from being emulated,
/// where the function body writes it, counting lines from the one `$$` opens.
#[test]
fn an_assignment_beside_another_statement_is_refused() {
    let message = assert_refuses(
        &format!(
            "CREATE TABLE audit (note TEXT);
             {}",
            script_with_body(
                "NEW.txt := upper(NEW.txt); INSERT INTO audit (note) VALUES ('touched');"
            )
        ),
        "NEW.txt",
    );
    assert!(
        message.contains(
            "In the body of `f`, `INSERT INTO audit (note) VALUES ('touched');` at line 3, \
             column 41 neither assigns a column of NEW nor is an IF over such assignments."
        ),
        "the refusal should name the INSERT and where it is: {message}"
    );
}

/// A field of a record variable takes the same mangling, into `rec.SET a = 1`,
/// and the same wording as `OLD`.
#[test]
fn an_assignment_to_a_record_field_is_refused() {
    let message = assert_refuses(
        "CREATE TABLE t (id INT PRIMARY KEY, txt TEXT);
         CREATE FUNCTION f() RETURNS TRIGGER AS $$
         DECLARE
             rec RECORD;
         BEGIN
             rec.a := 1;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();",
        "rec.a",
    );
    assert!(message.contains(RECORD_LOCAL), "a record field is a plpgsql local: {message}");
}
