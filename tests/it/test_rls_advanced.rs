//! Advanced RLS translation tests targeting uncovered paths in
//! `src/impls/translator_impls/rls.rs`.
//!
//! Covers: EXISTS in policy USING, Subquery in policy, UPDATE with CHECK,
//! CompoundIdentifier rename in trigger, find_current_setting_call in BinaryOp,
//! contains_current_user in nested expr, validate_session_variables error,
//! the read-only path of generate_view_statements, monitoring triggers,
//! validation views, generate_rls_audit_table, In/Between/IsNull in
//! transform_expr, In/Between in transform_outer_table_refs.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping};

use crate::{
    helpers,
    helpers::{
        catalogs::BothCatalogs,
        deployment::{caller, deployment, scalar},
    },
};

fn make_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment(["authenticated"], [caller("app.user_id", "integer")]))
        .with_acting_role("authenticated".to_string())
        .with_rls_audit_table_name("rls_audit".to_string())
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
}

fn translate(sql: &str) -> String {
    let options = make_options();
    BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .unwrap()
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn translate_with_options(sql: &str, options: &Pg2SqliteOptions) -> String {
    BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(options)
        .unwrap()
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `INSTEAD OF UPDATE` trigger out of a translated script.
///
/// An UPDATE names a row that already exists and SQLite fills `NEW` from it, so
/// nothing in that trigger may fall back to another value. The INSERT trigger
/// is the opposite case, where a column the caller omitted has to pick up its
/// declared default, so the assertion has to name the trigger it means.
fn update_trigger(output: &str) -> &str {
    output
        .lines()
        .find(|line| line.contains("INSTEAD OF UPDATE"))
        .unwrap_or_else(|| panic!("no INSTEAD OF UPDATE trigger in:\n{output}"))
}

/// Executes every translated statement in an in-memory SQLite connection.
/// Uses the standard RLS options from make_options().
fn execute_rls_ddl(pg_sql: &str) {
    helpers::execute_all(pg_sql, &make_options());
}

/// Like execute_rls_ddl but uses caller-supplied options.
fn execute_rls_ddl_with_opts(pg_sql: &str, options: &Pg2SqliteOptions) {
    helpers::execute_all(pg_sql, options);
}

#[test]
fn current_setting_in_binary_op() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE tenants (
            id INT PRIMARY KEY,
            tenant_id INT NOT NULL
        );
        ALTER TABLE tenants ENABLE ROW LEVEL SECURITY;
        CREATE POLICY tenant_select ON tenants
            FOR SELECT TO authenticated
            USING (current_setting('app.user_id')::int = tenant_id);
        CREATE POLICY tenant_insert ON tenants
            FOR INSERT TO authenticated
            WITH CHECK (current_setting('app.user_id')::int = tenant_id);
        CREATE POLICY tenant_update ON tenants
            FOR UPDATE TO authenticated
            USING (current_setting('app.user_id')::int = tenant_id)
            WITH CHECK (current_setting('app.user_id')::int = tenant_id);
        CREATE POLICY tenant_delete ON tenants
            FOR DELETE TO authenticated
            USING (current_setting('app.user_id')::int = tenant_id);
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#;
    let output = translate(sql);
    assert!(
        output.contains("current_app_user()"),
        "Expected current_app_user() function: {output}"
    );
    execute_rls_ddl(sql);
}

#[test]
fn missing_one_of_multiple_current_setting_mappings_errors() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE scoped_secrets (
            id INT PRIMARY KEY,
            user_id TEXT NOT NULL,
            org_id TEXT NOT NULL
        );
        ALTER TABLE scoped_secrets ENABLE ROW LEVEL SECURITY;
        GRANT SELECT ON scoped_secrets TO authenticated;
        CREATE POLICY scoped_secrets_select ON scoped_secrets
            FOR SELECT TO authenticated
            USING (
                user_id = current_setting('app.user_id')::text
                OR org_id = current_setting('app.org_id')::text
            );
    "#;
    // Only app.user_id is mapped; app.org_id is missing and should error.
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(
            ["authenticated"],
            [caller("app.user_id", "text"), scalar("app.org_id", "text")],
        ))
        .with_acting_role("authenticated".to_string())
        .with_rls_audit_table_name("rls_audit".to_string())
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"));

    let result = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);
    assert!(
        result.is_err(),
        "Expected missing mapping error when one of multiple current_setting calls is unmapped"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("app.org_id"),
        "Expected error to reference missing app.org_id mapping: {err}"
    );
}

#[test]
fn readonly_rls_table_no_write_triggers() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE readonly_docs (
            id INT PRIMARY KEY,
            owner_id INT NOT NULL,
            title TEXT NOT NULL
        );
        ALTER TABLE readonly_docs ENABLE ROW LEVEL SECURITY;
        GRANT SELECT ON readonly_docs TO authenticated;
        CREATE POLICY readonly_docs_select ON readonly_docs
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
    "#;
    let output = translate(sql);
    // Should have a view but NOT insert/update/delete triggers
    assert!(
        output.contains("CREATE VIEW readonly_docs"),
        "Expected view for readonly table: {output}"
    );
    assert!(
        !output.contains("insert_trigger"),
        "Should NOT have insert trigger for readonly: {output}"
    );
    assert!(
        !output.contains("update_trigger"),
        "Should NOT have update trigger for readonly: {output}"
    );
    assert!(
        !output.contains("delete_trigger"),
        "Should NOT have delete trigger for readonly: {output}"
    );
    execute_rls_ddl(sql);
}

#[test]
fn monitoring_mode_controls_severity_and_abort_sql() {
    for (name, sql, strict, expected) in [
        (
            "monitor",
            r#"
        CREATE ROLE authenticated;
        CREATE TABLE monitored (
            id INT PRIMARY KEY,
            owner_id INT NOT NULL
        );
        ALTER TABLE monitored ENABLE ROW LEVEL SECURITY;
        CREATE POLICY mon_select ON monitored
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY mon_insert ON monitored
            FOR INSERT TO authenticated
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY mon_update ON monitored
            FOR UPDATE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT))
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY mon_delete ON monitored
            FOR DELETE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#,
            false,
            &["rls_monitor_insert", "rls_monitor_update", "warning"][..],
        ),
        (
            "strict",
            r#"
        CREATE ROLE authenticated;
        CREATE TABLE strict_table (
            id INT PRIMARY KEY,
            owner_id INT NOT NULL
        );
        ALTER TABLE strict_table ENABLE ROW LEVEL SECURITY;
        CREATE POLICY strict_select ON strict_table
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY strict_insert ON strict_table
            FOR INSERT TO authenticated
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY strict_update ON strict_table
            FOR UPDATE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT))
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY strict_delete ON strict_table
            FOR DELETE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#,
            true,
            &["RAISE(ABORT", "error"][..],
        ),
    ] {
        let options =
            if strict { make_options().with_strict_rls_validation() } else { make_options() };
        let output = translate_with_options(sql, &options);
        for fragment in expected {
            assert!(output.contains(fragment), "{name} missing {fragment} in {output}");
        }
        execute_rls_ddl_with_opts(sql, &options);
    }
}

#[test]
fn validation_view_generated() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE validated (
            id INT PRIMARY KEY,
            owner_id INT NOT NULL
        );
        ALTER TABLE validated ENABLE ROW LEVEL SECURITY;
        CREATE POLICY val_select ON validated
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY val_insert ON validated
            FOR INSERT TO authenticated
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY val_update ON validated
            FOR UPDATE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT))
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY val_delete ON validated
            FOR DELETE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#;
    let output = translate(sql);
    assert!(output.contains("_violations"), "Expected validation view with _violations: {output}");
    execute_rls_ddl(sql);
}

#[test]
fn audit_table_generated() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE audited (
            id INT PRIMARY KEY,
            owner_id INT NOT NULL
        );
        ALTER TABLE audited ENABLE ROW LEVEL SECURITY;
        CREATE POLICY aud_select ON audited
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY aud_insert ON audited
            FOR INSERT TO authenticated
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY aud_update ON audited
            FOR UPDATE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT))
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY aud_delete ON audited
            FOR DELETE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#;
    let output = translate(sql);
    assert!(
        output.contains("CREATE TABLE IF NOT EXISTS rls_audit"),
        "Expected audit table creation: {output}"
    );
    execute_rls_ddl(sql);
}

#[test]
fn missing_audit_table_name_error() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE no_audit (
            id INT PRIMARY KEY,
            owner_id INT NOT NULL
        );
        ALTER TABLE no_audit ENABLE ROW LEVEL SECURITY;
        GRANT SELECT ON no_audit TO authenticated;
        CREATE POLICY no_aud_select ON no_audit
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
    "#;
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["authenticated"], [caller("app.user_id", "integer")]))
        .with_acting_role("authenticated".to_string())
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"));
    // No audit table name configured
    let result = BothCatalogs::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_err(), "Expected error for missing audit table name");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("audit table name"), "Expected audit table name error: {err}");
}

#[test]
#[ignore = "the server catalog stores output aliases ParserDB lacks until sqlparser-expr-eval's EE-STOREDALIASES lands, which waits on apache/datafusion-sqlparser-rs#2854"]
fn update_check_with_subquery() {
    let sql = r#"
        CREATE ROLE authenticated;
        CREATE TABLE check_subq (
            id INT PRIMARY KEY,
            max_allowed INT NOT NULL,
            owner_id INT NOT NULL
        );
        CREATE TABLE limits (
            id INT PRIMARY KEY,
            max_val INT NOT NULL
        );
        ALTER TABLE check_subq ENABLE ROW LEVEL SECURITY;
        CREATE POLICY cs_select ON check_subq
            FOR SELECT TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY cs_insert ON check_subq
            FOR INSERT TO authenticated
            WITH CHECK (owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY cs_update ON check_subq
            FOR UPDATE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT))
            WITH CHECK (max_allowed <= (SELECT MAX(max_val) FROM limits) AND owner_id = CAST(current_setting('app.user_id') AS INT));
        CREATE POLICY cs_delete ON check_subq
            FOR DELETE TO authenticated
            USING (owner_id = CAST(current_setting('app.user_id') AS INT));
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
    "#;
    let output = translate(sql);
    assert!(output.contains("NEW.max_allowed"), "WITH CHECK must reference NEW: {output}");
    assert!(output.contains("NEW.owner_id"), "WITH CHECK must reference NEW: {output}");
    assert!(output.contains("SELECT MAX(max_val) FROM limits"), "subquery preserved: {output}");
    assert!(
        !update_trigger(&output).contains("COALESCE"),
        "the SET clause must assign NEW.col directly: {output}"
    );
    execute_rls_ddl(sql);
}

#[test]
fn current_user_without_acting_role_error() {
    let sql = r#"
        CREATE TABLE user_docs(
            id INT PRIMARY KEY,
            owner TEXT NOT NULL
        );
        ALTER TABLE user_docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY ud_select ON user_docs
            FOR SELECT TO authenticated
            USING (owner = current_user);
    "#;
    // Options that name the deployment but no acting role
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["authenticated"], []))
        .with_rls_audit_table_name("rls_audit".to_string());

    let result = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&options)
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_err(), "Expected error for missing acting role");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("acting role"), "Expected acting role error: {err}");
}
