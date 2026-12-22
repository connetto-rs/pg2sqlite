//! `ALTER TABLE ... ADD COLUMN` is translated, and an operation with no SQLite
//! form refuses the statement.
//!
//! SQLite has supported `ADD COLUMN` since 3.1.1, below the declared 3.47.0
//! floor. An added column definition routes through the same column translator
//! the `CREATE TABLE` path uses, so PostgreSQL type mapping and the
//! parenthesisation SQLite requires of non-literal defaults both apply.
//!
//! A multi-operation `ALTER TABLE` becomes one SQLite statement per operation,
//! since SQLite permits only one.

use diesel::{QueryableByName, prelude::*, sql_types::Text};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    self,
    catalogs::BothCatalogs,
    deployment::{utc_request, utc_script},
};

mod schema {
    diesel::table! {
        /// The table as it stands after the migration adds three columns.
        t (id) {
            id -> Integer,
            a -> Text,
            s -> Nullable<Text>,
            flag -> Nullable<Integer>,
            created -> Nullable<Text>,
        }
    }
}

use schema::t as docs;

/// One row of `PRAGMA table_info`. A vendor pragma is the only way to observe a
/// column's DECLARED type, which no typed query can express, so this is the
/// documented exception to using the DSL. Diesel maps result columns by name,
/// so the pragma's other columns are simply ignored.
#[derive(QueryableByName, Debug)]
struct ColumnInfo {
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text, column_name = "type")]
    declared_type: String,
}

fn table_info(conn: &mut SqliteConnection) -> Result<Vec<ColumnInfo>, Box<dyn std::error::Error>> {
    Ok(diesel::sql_query("PRAGMA table_info(t)").load(conn)?)
}

/// [`helpers::apply_with_options`] under the UTC deployment, which the
/// migration's `now()` default needs to read the zone from.
fn apply(pg: &str) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    helpers::apply_with_options(&utc_script(pg), &utc_request())
}

const BASE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT NOT NULL);";

/// A held view exposes added columns to writes between successive column
/// additions.
#[test]
fn held_view_rebuilt_between_column_additions() {
    let mut connection = helpers::apply_with_options(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT NOT NULL);
         INSERT INTO t (id, a) VALUES (1, 'base');
         ALTER TABLE t ADD COLUMN s TEXT;
         UPDATE t SET s = 'added' WHERE id = 1;
         ALTER TABLE t ADD COLUMN flag BOOLEAN;
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY accessible ON t FOR ALL USING (true) WITH CHECK (true);",
        &Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
    )
    .expect("column additions translate and execute");

    let row: (i32, String, Option<String>) =
        docs::table.select((docs::id, docs::a, docs::s)).first(&mut connection).unwrap();
    assert_eq!(row, (1, "base".to_owned(), Some("added".to_owned())));
}

/// The migration a real project would write: create, then add columns later.
const MIGRATION: &str = "
    CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT NOT NULL);
    ALTER TABLE t ADD COLUMN s TEXT;
    ALTER TABLE t ADD COLUMN flag BOOLEAN;
    ALTER TABLE t ADD COLUMN created TIMESTAMP DEFAULT now();
";

/// An added column's PostgreSQL type goes through the same mapping as a column
/// declared in `CREATE TABLE`: `BOOLEAN` becomes `INTEGER`, `TIMESTAMP` becomes
/// `TEXT`. A hand-built `ALTER TABLE` that skipped the column translator would
/// emit the PostgreSQL type verbatim.
#[test]
fn added_column_types_are_mapped() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = apply(MIGRATION)?;
    let info = table_info(&mut conn)?;
    let declared =
        |name: &str| info.iter().find(|c| c.name == name).map(|c| c.declared_type.to_uppercase());

    assert_eq!(declared("s").as_deref(), Some("TEXT"));
    assert_eq!(declared("flag").as_deref(), Some("INTEGER"), "BOOLEAN must map to INTEGER");
    assert_eq!(declared("created").as_deref(), Some("TEXT"), "TIMESTAMP must map to TEXT");

    Ok(())
}

/// PostgreSQL allows several operations in one `ALTER TABLE`. SQLite permits
/// one per statement, so the translation fans out. It used to be discarded
/// whole.
#[test]
fn multi_operation_alter_adds_every_column() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = apply(
        "
        CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT NOT NULL);
        ALTER TABLE t ADD COLUMN s TEXT, ADD COLUMN flag BOOLEAN, ADD COLUMN created TIMESTAMP;
    ",
    )?;

    let names: Vec<String> = table_info(&mut conn)?.into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["id", "a", "s", "flag", "created"].map(String::from).to_vec());

    Ok(())
}

/// An operation with no SQLite translation is a hard error rather than a silent
/// drop, per the reporting policy in D2. `ADD CONSTRAINT` cannot be applied to
/// an existing SQLite table without rebuilding it, and losing a CHECK
/// constraint changes which rows the database accepts.
#[test]
fn unsupported_single_operation_is_rejected() {
    let Err(error) = apply(&format!("{BASE} ALTER TABLE t ADD CONSTRAINT c CHECK (id > 0);"))
    else {
        panic!("an untranslatable ALTER TABLE operation must not be silently dropped");
    };
    let error = error.to_string();
    assert!(
        error.to_lowercase().contains("alter table"),
        "the error must name the statement, got: {error}"
    );
}

/// The guard cannot simply be dropped when the table is absent, because
/// PostgreSQL skips and SQLite would error, so the two disagree. Emitting
/// nothing would reproduce PostgreSQL exactly but would silently discard the
/// change for an input that merely forgot its `CREATE TABLE`, which the
/// translator cannot tell apart from a deliberate guard. So it is refused, and
/// the message names the table.
#[test]
fn if_exists_over_an_undeclared_table_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    let error = BothCatalogs::default()
        .sql(&format!("{BASE} ALTER TABLE IF EXISTS absent_table ADD COLUMN s TEXT;"))?
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a guard over a table the schema does not declare has no faithful translation")
        .to_string();

    assert!(error.contains("absent_table"), "the error must name the table, got: {error}");
    assert!(
        error.contains("translation batch"),
        "the error must point at the batch model, got: {error}"
    );

    Ok(())
}
