//! Tests for CHECK constraint translation — column-level and table-level.
//!
//! Covers:
//! - Column-level CHECK constraints survive translation and are enforced at
//!   runtime
//! - Table-level CHECK with unsupported functions causes translation errors
//! - `remove_unsupported_check_constraints` option silently drops constraints
//! - Nested function calls inside CHECK are handled correctly

use diesel::RunQueryDsl;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

/// The constraint must survive translation AND still be enforced at runtime, so
/// this executes the DDL rather than only inspecting it.
#[test]
fn test_check_constraint_is_translated() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "CREATE TABLE items (id SERIAL PRIMARY KEY, quantity INT CHECK (quantity > 0));";

    let translated =
        Pg2Sqlite::default().sql(sql)?.translate(&Pg2SqliteOptions::default())?.into_vec();
    let translated_sql = translated.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("\n");

    // The translated DDL must contain the CHECK clause
    assert!(
        translated_sql.contains("CHECK"),
        "CHECK constraint must appear in translated output, got: {translated_sql}"
    );

    // The CHECK must actually be enforced by SQLite at runtime
    let mut conn = helpers::apply_default(sql).expect("apply");

    // Valid insert should succeed
    diesel::sql_query("INSERT INTO items (id, quantity) VALUES (1, 5)").execute(&mut conn)?;

    // Invalid insert must fail (quantity = -1 violates CHECK quantity > 0)
    let result =
        diesel::sql_query("INSERT INTO items (id, quantity) VALUES (2, -1)").execute(&mut conn);
    assert!(result.is_err(), "INSERT with quantity = -1 should violate CHECK constraint");

    Ok(())
}

/// A table-level CHECK whose top-level expression is an unsupported function
/// should fail translation when the option is not set.
#[test]
fn test_check_constraint_with_unsupported_function_causes_error() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, col TEXT, CHECK (starts_with(col, 'a')));";
    let options = Pg2SqliteOptions::default();

    let result = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);

    assert!(result.is_err(), "Expected translation error for unsupported function in CHECK");
    let error_msg = result.unwrap_err().to_string();
    assert!(
        error_msg.contains("starts_with"),
        "Error should mention the function name, got: {error_msg}"
    );
}

/// With `remove_unsupported_check_constraints()` the same constraint is
/// silently dropped.
#[test]
fn test_check_constraint_removed_with_option() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, col TEXT, CHECK (starts_with(col, 'a')));";
    let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();

    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");

    assert!(
        !sql_output.contains("starts_with"),
        "unsupported user CHECK should be removed, got: {sql_output}"
    );
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_rusqlite_statements(&stmts);
}

/// A simple arithmetic CHECK (no PG-specific functions) always passes through.
#[test]
fn test_valid_check_constraint_passes_through() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, price INTEGER, CHECK (price > 0));";
    let options = Pg2SqliteOptions::default();

    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");

    assert!(
        sql_output.contains("CHECK"),
        "Valid CHECK constraint should pass through, got: {sql_output}"
    );
    assert!(
        sql_output.contains("price > 0"),
        "CHECK condition should be preserved verbatim, got: {sql_output}"
    );
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_rusqlite_statements(&stmts);
}

/// A table-level CHECK with a nested function call should fail translation
/// when removal is disabled.
#[test]
fn test_nested_function_check_constraint_causes_error() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, col TEXT, CHECK (col IS NULL OR pg_column_size(col) > 0));";
    let options = Pg2SqliteOptions::default();

    let result = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);

    assert!(result.is_err(), "Expected translation error for nested function in CHECK");
    let error_msg = result.unwrap_err().to_string();
    assert!(
        error_msg.contains("pg_column_size"),
        "Error should mention the nested function name, got: {error_msg}"
    );
}

/// With `remove_unsupported_check_constraints()` nested function calls in
/// CHECK constraints are removed as well.
#[test]
fn test_nested_function_check_constraint_removed_with_option() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, col TEXT, CHECK (col IS NULL OR pg_column_size(col) > 0));";
    let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();

    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");

    assert!(
        !sql_output.contains("pg_column_size"),
        "nested unsupported user CHECK should be removed, got: {sql_output}"
    );
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_rusqlite_statements(&stmts);
}

/// Column-level CHECK constraints are now translated to SQLite CHECK
/// constraints.
#[test]
fn test_column_level_check_is_translated() {
    // Inline column CHECK (no leading comma) → ColumnOption::Check → translated
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, price INTEGER CHECK (price > 0));";
    let options = Pg2SqliteOptions::default();

    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");

    assert!(
        sql_output.contains("CHECK"),
        "Column-level CHECK should be translated, got: {sql_output}"
    );
    assert!(
        sql_output.contains("price > 0"),
        "CHECK condition should be preserved, got: {sql_output}"
    );
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_rusqlite_statements(&stmts);
}

/// Column-level CHECK constraints are silently dropped when
/// `remove_unsupported_check_constraints` is set.
#[test]
fn test_column_level_check_is_dropped_with_option() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, price INTEGER CHECK (price > 0));";
    let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();

    let translated = Pg2Sqlite::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");

    // The user-declared column-level CHECK is dropped; translator-added range
    // bounds (e.g. for INTEGER) are not user-declared and are kept.
    assert!(
        !sql_output.contains("price > 0"),
        "user column-level CHECK should be dropped, got: {sql_output}"
    );
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_rusqlite_statements(&stmts);
}

/// Table-level CHECK with `char_length` is translated to `length`.
#[test]
fn table_check_translates_char_length() {
    let sql = "CREATE TABLE t (name TEXT, CHECK (char_length(name) > 0))";
    let translated = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");
    let lower = sql_output.to_lowercase();
    assert!(lower.contains("length("), "expected char_length -> length translation: {sql_output}");
    assert!(!lower.contains("char_length"), "char_length should be translated: {sql_output}");
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_rusqlite_statements(&stmts);
}

/// Semantic test: table-level CHECK with `char_length` rejects empty strings.
#[test]
fn table_check_semantic() {
    let pg_sql = "CREATE TABLE validated (name TEXT NOT NULL, CHECK (char_length(name) > 0))";
    let mut conn = helpers::apply_default(pg_sql).expect("apply");

    // Valid insert: name has length > 0
    let result =
        diesel::sql_query("INSERT INTO validated (name) VALUES ('hello')").execute(&mut conn);
    assert!(result.is_ok(), "valid insert should succeed");

    // Invalid insert: empty string, length == 0 -> CHECK constraint should fail
    let result = diesel::sql_query("INSERT INTO validated (name) VALUES ('')").execute(&mut conn);
    assert!(result.is_err(), "empty string should violate CHECK constraint");
}

#[test]
fn test_check_constraint_string_length() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "CREATE TABLE products (id SERIAL PRIMARY KEY, code TEXT CHECK (length(code) >= 3));";

    let mut conn = helpers::apply_default(sql).expect("apply");

    // Valid
    diesel::sql_query("INSERT INTO products (id, code) VALUES (1, 'ABC')").execute(&mut conn)?;

    // Too short — must fail
    let result =
        diesel::sql_query("INSERT INTO products (id, code) VALUES (2, 'AB')").execute(&mut conn);
    assert!(result.is_err(), "INSERT with code 'AB' (length 2) should violate CHECK");

    Ok(())
}

/// A table whose unsupported check reads `secret`, which the acting role
/// cannot read.
const WITHHELD_UNSUPPORTED: &str = "
CREATE ROLE app NOLOGIN;
CREATE TABLE t (id INTEGER PRIMARY KEY, owner TEXT, secret TEXT CHECK (starts_with(secret, 'a')));
GRANT SELECT (id, owner), INSERT ON t TO app;
";

fn acting_app() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .with_acting_role("app")
}

/// An unsupported check on a column the acting role cannot read is refused,
/// as it is on any other column.
#[test]
fn test_unsupported_check_on_withheld_column_causes_error() {
    let error = Pg2Sqlite::default()
        .sql(WITHHELD_UNSUPPORTED)
        .unwrap()
        .translate(&acting_app())
        .expect_err("the check does not translate");
    assert!(error.to_string().contains("starts_with"), "{error}");
}

/// With `remove_unsupported_check_constraints()` an unsupported check on a
/// column the acting role cannot read is dropped from the table and from
/// the triggers holding the role's writes to it.
#[test]
fn test_unsupported_check_on_withheld_column_removed_with_option() {
    let options = acting_app().with_remove_unsupported_check_constraints();
    let translated = Pg2Sqlite::default()
        .sql(WITHHELD_UNSUPPORTED)
        .unwrap()
        .translate(&options)
        .unwrap()
        .into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    assert!(!stmts.join("\n").contains("starts_with"), "{stmts:#?}");
    helpers::apply_statements(&stmts);
}

/// A check naming its column through the table, which the replica creates
/// under another name when the table has row security.
#[test]
fn a_check_qualifying_its_column_holds_on_a_table_with_row_security() {
    let mut connection = helpers::apply_with_options(
        "CREATE ROLE app;
         CREATE TABLE t (id INT PRIMARY KEY, a INT, CONSTRAINT positive CHECK (t.a > 0));
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON t TO app USING (true) WITH CHECK (true);
         GRANT SELECT, INSERT ON t TO app;",
        &acting_app().with_rls_audit_table_name("rls_audit"),
    )
    .expect("apply the replica");
    diesel::sql_query("INSERT INTO t (id, a) VALUES (1, 1)")
        .execute(&mut connection)
        .expect("a positive value passes");
    let error = diesel::sql_query("INSERT INTO t (id, a) VALUES (2, 0)")
        .execute(&mut connection)
        .expect_err("zero breaks the check");
    assert!(error.to_string().contains("positive"), "{error}");
}

/// A column added to a table with row security lands on the backing table,
/// where the table's own name names nothing.
#[test]
fn a_column_added_with_a_check_qualifying_it_holds_on_a_table_with_row_security() {
    let mut connection = helpers::apply_with_options(
        "CREATE ROLE app;
         CREATE TABLE t (id INT PRIMARY KEY);
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON t TO app USING (true) WITH CHECK (true);
         GRANT SELECT, INSERT ON t TO app;
         ALTER TABLE t ADD COLUMN b INT CONSTRAINT positive CHECK (t.b > 0);",
        &acting_app().with_rls_audit_table_name("rls_audit"),
    )
    .expect("apply the replica");
    diesel::sql_query("INSERT INTO t (id, b) VALUES (1, 1)")
        .execute(&mut connection)
        .expect("a positive value passes");
    let error = diesel::sql_query("INSERT INTO t (id, b) VALUES (2, 0)")
        .execute(&mut connection)
        .expect_err("zero breaks the check");
    assert!(error.to_string().contains("positive"), "{error}");
}

/// PostgreSQL binds a check's qualified column to the column, so the check
/// follows its table through a rename and the rebuild a later drop needs.
#[test]
fn a_check_qualifying_its_column_follows_its_table_through_a_rename() {
    let mut connection = helpers::apply_default(
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, x INT, CONSTRAINT positive CHECK (t.a > 0));
         ALTER TABLE t RENAME TO u;
         ALTER TABLE u DROP COLUMN x;",
    )
    .expect("apply the replica");
    diesel::sql_query("INSERT INTO u (id, a) VALUES (1, 1)")
        .execute(&mut connection)
        .expect("a positive value passes");
    let error = diesel::sql_query("INSERT INTO u (id, a) VALUES (2, 0)")
        .execute(&mut connection)
        .expect_err("zero breaks the check");
    assert!(error.to_string().contains("positive"), "{error}");
}
