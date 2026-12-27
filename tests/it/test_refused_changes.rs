//! Forward translation builds the replica from statements that create and
//! alter objects. A drop or a rename of a table, a view, a column, a function,
//! a type or a schema is refused, and so is any schema change in a batch
//! translated against an existing schema.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

const SCHEMA: &str = "
CREATE SCHEMA s;
CREATE TYPE mood AS ENUM ('happy', 'sad');
CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b TEXT);
CREATE VIEW v AS SELECT id, a FROM t;
CREATE FUNCTION f() RETURNS INTEGER LANGUAGE sql AS $$ SELECT 1 $$;
";

/// The refusal message of translating `statement` after [`SCHEMA`].
fn refusal(statement: &str) -> String {
    BothCatalogs::default()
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

/// A script leaves out a trigger version nothing fires, which a database
/// built by an earlier script could hold, so no batch may replace a trigger
/// of a schema already built.
#[test]
fn a_batch_against_an_existing_schema_replaces_no_trigger() {
    const FUNCTION: &str = "CREATE OR REPLACE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql \
                            AS $$ BEGIN RETURN NEW; END $$;";
    const TRIGGER: &str = "CREATE TRIGGER stamp AFTER INSERT ON docs FOR EACH ROW EXECUTE \
                           FUNCTION stamp();";
    let schema = Pg2Sqlite::default()
        .sql(&format!("CREATE TABLE docs (id INTEGER PRIMARY KEY); {FUNCTION} {TRIGGER}"))
        .unwrap()
        .build_schema()
        .unwrap();
    for batch in [FUNCTION.to_owned(), format!("DROP TRIGGER stamp ON docs; {TRIGGER}")] {
        let error = Pg2Sqlite::default()
            .sql(&batch)
            .unwrap()
            .translate_to_sql_with_schema(&schema, &Pg2SqliteOptions::default())
            .expect_err(&batch)
            .to_string();
        assert!(error.contains("A batch translated against an existing schema"), "{error}");
    }
}
