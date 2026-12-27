//! Tests for CHECK constraint translation — column-level and table-level.
//!
//! Covers:
//! - Column-level CHECK constraints survive translation and are enforced at
//!   runtime
//! - Table-level CHECK with unsupported functions causes translation errors
//! - `remove_unsupported_check_constraints` option silently drops constraints
//! - Nested function calls inside CHECK are handled correctly

use diesel::RunQueryDsl;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
};

/// The constraint must survive translation AND still be enforced at runtime, so
/// this executes the DDL rather than only inspecting it.
#[test]
fn test_check_constraint_is_translated() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "CREATE TABLE items (id SERIAL PRIMARY KEY, quantity INT CHECK (quantity > 0));";

    let translated =
        BothCatalogs::default().sql(sql)?.translate(&Pg2SqliteOptions::default())?.into_vec();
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

/// A table-level CHECK with a nested function call should fail translation
/// when removal is disabled.
#[test]
fn test_nested_function_check_constraint_causes_error() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, col TEXT, CHECK (col IS NULL OR pg_column_size(col) > 0));";
    let options = Pg2SqliteOptions::default();

    let result = BothCatalogs::default()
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

#[test]
fn check_removal_omits_only_unsupported_user_checks() {
    for (script, expression, retained) in &[
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, col TEXT, CHECK (col IS NULL OR pg_column_size(col) > 0));",
            "pg_column_size",
            false,
        ),
        (
            "CREATE TABLE t (id INTEGER PRIMARY KEY, price INTEGER CHECK (price > 0));",
            "price > 0",
            true,
        ),
    ] {
        let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
        let translated =
            BothCatalogs::default().sql(script).unwrap().translate(&options).unwrap().into_vec();
        let statements: Vec<String> = translated.iter().map(ToString::to_string).collect();
        let output = statements.join("\n");
        assert_eq!(output.contains(*expression), *retained, "{script} {output}");
        helpers::apply_bare_statements(&statements);
    }
}

/// A supported column check is kept when unsupported checks are dropped.
#[test]
fn test_supported_column_level_check_is_kept_with_option() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, price INTEGER CHECK (price > 0));";
    let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();

    let translated =
        BothCatalogs::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    let stmts: Vec<String> = translated.iter().map(ToString::to_string).collect();
    let sql_output = stmts.join("\n");

    assert!(sql_output.contains("price > 0"), "the supported check is kept");
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    helpers::apply_bare_statements(&stmts);
}

fn acting_app() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .acting_as("app")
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
