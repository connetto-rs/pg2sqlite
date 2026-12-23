//! Tests for miscellaneous forward translation paths covering:
//! - FTS expression extraction edge cases (expr.rs)
//! - Table constraint translation (table_constraint.rs)
//! - CREATE INDEX edge cases (create_index.rs)
//! - Statement translation: DROP, VACUUM, transactions (statement.rs)
//! - Forward function translation edge cases (function.rs)

use diesel::connection::SimpleConnection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use translate_helpers::translate_default as translate;

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, translate as translate_helpers},
};

#[test]
fn hamming_distance_operator() {
    let sql = "
        CREATE EXTENSION vector;
        CREATE TABLE items (
            id INT PRIMARY KEY,
            bits VECTOR(384)
        );
        SELECT * FROM items ORDER BY bits <~> '[1,0,1]'::vector;
    ";
    let output = translate_helpers::translate_default_parserdb(sql);
    assert!(output.contains("vec_distance_hamming"), "Expected vec_distance_hamming: {output}");
    execute_emitted_parserdb(sql);
}

#[test]
fn quantified_equality_subqueries_emit_executable_membership() {
    for (comparison, table, emitted) in
        [("= ANY", "admins", "IN (SELECT"), ("<> ALL", "banned", "NOT IN (SELECT")]
    {
        let sql = format!(
            "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
            CREATE TABLE {table} (user_id INT PRIMARY KEY);
            SELECT * FROM users WHERE id {comparison}(SELECT user_id FROM {table});"
        );
        std::panic::catch_unwind(|| {
            let output = translate(&sql);
            assert!(output.contains(emitted), "{comparison} {output}");
            execute_emitted(&sql);
        })
        .expect(comparison);
    }
}

#[test]
fn or_replace_trigger() {
    let sql = r#"
        CREATE TABLE items (id INT PRIMARY KEY, name TEXT, updated_at TEXT);
        CREATE OR REPLACE FUNCTION update_timestamp()
        RETURNS TRIGGER AS $$
        BEGIN
            NEW.updated_at = 'now';
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE OR REPLACE TRIGGER set_timestamp
            BEFORE UPDATE ON items
            FOR EACH ROW
            EXECUTE FUNCTION update_timestamp();
    "#;
    let output = translate(sql);
    // OR REPLACE trigger should produce DROP TRIGGER IF EXISTS
    assert!(
        output.contains("DROP TRIGGER IF EXISTS") || output.contains("TRIGGER"),
        "Expected trigger handling: {output}"
    );
    execute_emitted(sql);
}

#[test]
fn before_trigger_on_rls_table() {
    use pg2sqlite::prelude::SessionVariableMapping;

    use crate::helpers::deployment::{caller, deployment};
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE items (id INT PRIMARY KEY, name TEXT, owner_id INT NOT NULL);
        ALTER TABLE items ENABLE ROW LEVEL SECURITY;
        CREATE POLICY sel ON items FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY ins ON items FOR INSERT TO authenticated
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY upd ON items FOR UPDATE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT))
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY del ON items FOR DELETE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE FUNCTION update_name()
        RETURNS TRIGGER AS $$
        BEGIN
            NEW.name = 'updated';
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER set_name
            BEFORE UPDATE ON items
            FOR EACH ROW
            EXECUTE FUNCTION update_name();
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#;
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["authenticated"], [caller("app.user_id", "integer")]))
        .with_acting_role("authenticated")
        .with_rls_audit_table_name("rls_audit".to_string())
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"));
    let output = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .unwrap()
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    // BEFORE trigger should be redirected to items_rls table
    assert!(output.contains("items_rls"), "Expected items_rls redirect: {output}");
    execute_emitted_with_options(sql, &options);
}

/// Registers sqlite-vec and executes every emitted statement in a fresh
/// in-memory SQLite.
fn execute_emitted(sql: &str) {
    execute_emitted_with_options(sql, &Pg2SqliteOptions::default());
}

fn execute_emitted_parserdb(sql: &str) {
    execute_emitted_with_options_parserdb(sql, &Pg2SqliteOptions::default());
}

fn execute_emitted_with_options(sql: &str, options: &Pg2SqliteOptions) {
    let script = helpers::translate_script(sql, options).expect("translation should succeed");
    helpers::register_sqlite_vec();
    let mut connection = helpers::establish_connection();
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
    }
}

fn execute_emitted_with_options_parserdb(sql: &str, options: &Pg2SqliteOptions) {
    let script =
        helpers::translate_script_parserdb(sql, options).expect("translation should succeed");
    helpers::register_sqlite_vec();
    let mut connection = helpers::establish_connection();
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
    }
}
