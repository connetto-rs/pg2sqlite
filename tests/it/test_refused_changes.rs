//! Forward translation builds the replica from statements that create and
//! alter objects. A drop or a rename of a table, a view, a column, a function,
//! a type or a schema is refused, and so is any schema change in a batch
//! translated against an existing schema.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, Translator};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

const SCHEMA: &str = "
CREATE SCHEMA s;
CREATE TYPE mood AS ENUM ('happy', 'sad');
CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b TEXT);
CREATE VIEW v AS SELECT id, a FROM t;
CREATE FUNCTION f() RETURNS INTEGER LANGUAGE sql AS $$ SELECT 1 $$;
";

/// The refusal message of translating `statement` after [`SCHEMA`].
fn refusal(statement: &str) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{SCHEMA}{statement}"))
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("the statement is refused")
        .to_string()
}

#[test]
fn every_drop_and_rename_is_refused_naming_its_construct() {
    for (statement, construct) in [
        ("DROP TABLE t CASCADE;", "DROP TABLE"),
        ("DROP TABLE IF EXISTS missing;", "DROP TABLE"),
        ("DROP VIEW v;", "DROP VIEW"),
        ("DROP FUNCTION f();", "DROP FUNCTION"),
        ("RENAME TABLE t TO u;", "RENAME TABLE"),
        ("ALTER TABLE t RENAME TO u;", "ALTER TABLE ... RENAME TO"),
        ("ALTER TABLE IF EXISTS t RENAME TO u;", "ALTER TABLE ... RENAME TO"),
        ("ALTER TABLE IF EXISTS absent RENAME TO other;", "ALTER TABLE ... RENAME TO"),
        ("ALTER TABLE t RENAME COLUMN a TO c;", "ALTER TABLE ... RENAME COLUMN"),
        ("ALTER TABLE t DROP COLUMN b;", "ALTER TABLE ... DROP COLUMN"),
        ("ALTER TABLE t DROP COLUMN b RESTRICT;", "ALTER TABLE ... DROP COLUMN"),
        ("ALTER TABLE t DROP COLUMN b CASCADE;", "ALTER TABLE ... DROP COLUMN"),
        ("ALTER TABLE t ADD COLUMN c TEXT, DROP COLUMN b;", "ALTER TABLE ... DROP COLUMN"),
        ("ALTER TYPE mood RENAME TO feeling;", "ALTER TYPE ... RENAME TO"),
        ("ALTER FUNCTION f() RENAME TO g;", "ALTER FUNCTION ... RENAME TO"),
        ("ALTER FUNCTION f() SET SCHEMA s;", "ALTER FUNCTION ... SET SCHEMA"),
        ("ALTER SCHEMA s RENAME TO r;", "ALTER SCHEMA ... RENAME TO"),
    ] {
        let message = refusal(statement);
        assert!(
            message.contains(&format!("Write the schema without the {construct},")),
            "{statement} names {construct}: {message}"
        );
    }
}

/// A drop or a rename is refused wherever it stands in the batch, a later
/// statement reading the old name included.
#[test]
fn a_drop_followed_by_a_reuse_of_the_name_is_refused() {
    let message = refusal("DROP TABLE t CASCADE; CREATE TABLE t (id INTEGER PRIMARY KEY);");
    assert!(message.contains("`DROP TABLE t CASCADE` is refused"), "{message}");
}

/// A statement translated on its own is refused as it is in a batch.
#[test]
fn a_drop_translated_alone_is_refused() {
    let statement =
        Parser::parse_sql(&PostgreSqlDialect {}, "DROP TABLE users").expect("parse").remove(0);
    let schema = ParserDB::from_statements(Vec::new(), "test".to_owned()).expect("schema");
    let message = statement
        .translate(&schema, &Pg2SqliteOptions::default())
        .expect_err("the drop is refused")
        .to_string();
    assert!(
        message.contains("`DROP TABLE users` is refused")
            && message.contains("Write the schema without the DROP TABLE,"),
        "{message}"
    );
}

/// The schema `SCHEMA` builds, and the translation of `batch` against it.
fn against_schema(batch: &str) -> Result<Vec<String>, pg2sqlite::prelude::Error> {
    let schema = Pg2Sqlite::default().sql(SCHEMA).expect("parse").build_schema().expect("schema");
    Pg2Sqlite::default()
        .sql(batch)
        .expect("parse")
        .translate_to_sql_with_schema(&schema, &Pg2SqliteOptions::default())
        .map(|script| script.into_vec())
}

#[test]
fn a_batch_against_an_existing_schema_refuses_every_schema_change() {
    for statement in [
        "CREATE TABLE u (id INTEGER PRIMARY KEY);",
        "ALTER TABLE t ADD COLUMN c TEXT;",
        "CREATE INDEX t_a ON t (a);",
        "CREATE VIEW w AS SELECT id FROM t;",
        "GRANT SELECT ON t TO PUBLIC;",
        "SELECT id INTO u FROM t;",
    ] {
        let message = against_schema(statement).expect_err(statement).to_string();
        assert!(
            message.contains(
                "A batch translated against an existing schema queries and writes rows only"
            ),
            "{statement}: {message}"
        );
    }
}

#[test]
fn a_batch_against_an_existing_schema_writes_and_reads_rows() {
    let script = against_schema(
        "INSERT INTO t (id, a) VALUES (1, 'x');
UPDATE t SET b = 'y' WHERE id = 1;
SELECT a FROM v;
DELETE FROM t WHERE id = 1;",
    )
    .expect("row statements translate");
    assert!(
        script.ends_with(&[
            "INSERT INTO t (id, a) VALUES (1, 'x')".to_owned(),
            "UPDATE t SET b = 'y' WHERE id = 1".to_owned(),
            "SELECT a FROM v".to_owned(),
            "DELETE FROM t WHERE id = 1".to_owned(),
        ]),
        "{script:?}"
    );
}
