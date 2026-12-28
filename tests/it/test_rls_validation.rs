//! Tests for RLS validation and monitoring.
//!
//! This module tests the RLS validation system that monitors for violations
//! between backend RLS policies and client-side views.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};
use rosetta_uuid::Uuid;

use crate::{
    helpers,
    helpers::{
        acting::ActingAs,
        catalogs::BothCatalogs,
        deployment::{caller, deployment},
    },
};

/// PostgreSQL schema with basic RLS setup for testing.
const RLS_SCHEMA: &str = r#"
CREATE ROLE authenticated;
CREATE TABLE documents (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL,
    title TEXT NOT NULL,
    content TEXT NOT NULL
);

ALTER TABLE documents ENABLE ROW LEVEL SECURITY;

CREATE POLICY documents_select_policy ON documents
    FOR SELECT
    TO authenticated
    USING (owner_id = current_setting('app.user_id')::uuid);

CREATE POLICY documents_insert_policy ON documents
    FOR INSERT
    TO authenticated
    WITH CHECK (owner_id = current_setting('app.user_id')::uuid);

CREATE POLICY documents_update_policy ON documents
    FOR UPDATE
    TO authenticated
    USING (owner_id = current_setting('app.user_id')::uuid)
    WITH CHECK (owner_id = current_setting('app.user_id')::uuid);

CREATE POLICY documents_delete_policy ON documents
    FOR DELETE
    TO authenticated
    USING (owner_id = current_setting('app.user_id')::uuid);
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
"#;

/// Options for the validation fixtures, which declare no UUID default and so
/// need no `uuidv7` function. The audit table is named only where a test
/// asserts on it.
fn rls_options(audit: Option<&str>) -> Pg2SqliteOptions {
    let mut options = Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_deployment(deployment(["authenticated"], [caller("app.user_id", "uuid")]))
        .acting_as("authenticated")
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"));
    if let Some(name) = audit {
        options = options.with_rls_audit_table_name(name.to_string());
    }
    options
}

/// Without an audit table the script is the audited one less the audit table,
/// the monitor triggers and the validation view.
#[test]
fn rls_without_an_audit_table_translates_with_no_monitor() {
    let audited = helpers::translate_pg(RLS_SCHEMA, &rls_options(Some("rls_audit")))
        .expect("the audited schema translates");
    let bare = helpers::translate_pg(RLS_SCHEMA, &rls_options(None))
        .expect("the schema translates without an audit table");

    let (monitoring, rest): (Vec<_>, Vec<_>) = audited.into_iter().partition(|statement| {
        statement.contains("rls_audit") || statement.contains("documents_rls_violations")
    });

    assert_eq!(monitoring.len(), 4, "table, two triggers and view, got {monitoring:#?}");
    assert_eq!(bare, rest);
}

/// The audit table lands as a STRICT table, so a log row cannot be stored as
/// a type its columns do not declare.
#[test]
fn the_audit_table_is_created_strict() {
    let options = Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_deployment(deployment(["authenticated"], [caller("app.user_id", "uuid")]))
        .acting_as("authenticated")
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
        .with_rls_audit_table_name("rls_audit".to_string());

    let translated = BothCatalogs::default()
        .sql(RLS_SCHEMA)
        .expect("parse")
        .translate(&options)
        .expect("translate")
        .into_vec();
    let audit = translated
        .iter()
        .map(ToString::to_string)
        .find(|stmt| stmt.contains("CREATE TABLE IF NOT EXISTS rls_audit"))
        .expect("the audit table is emitted for a deployed RLS schema");
    assert!(audit.contains("STRICT"), "the audit table must be STRICT: {audit}");
}

mod schema {
    diesel::table! {
        documents (id) {
            id -> Binary,
            owner_id -> Binary,
            title -> Text,
            content -> Text,
        }
    }
}

#[derive(Queryable, Insertable, Selectable, QueryableByName, Debug, PartialEq)]
#[diesel(table_name = schema::documents)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Document {
    id: Vec<u8>,
    owner_id: Vec<u8>,
    title: String,
    content: String,
}

#[test]
fn test_monitor_mode_logs_violations() -> Result<(), Box<dyn std::error::Error>> {
    // Schema with a permissive INSERT (WITH CHECK = true) but a restrictive
    // SELECT USING (owner_id = session_user). Alice can insert a bob-owned row
    // through the view (WITH CHECK passes), but the row is not visible to alice
    // through SELECT USING. The monitoring trigger must log
    // 'select_not_visible' rather than 'rls_policy_violation', matching
    // PostgreSQL semantics.
    let audit_table_name = "rls_violations";
    const MONITOR_SCHEMA: &str = r#"
CREATE ROLE authenticated;
CREATE TABLE documents (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL,
    title TEXT NOT NULL,
    content TEXT NOT NULL
);
ALTER TABLE documents ENABLE ROW LEVEL SECURITY;
CREATE POLICY documents_select_policy ON documents
    FOR SELECT
    TO authenticated
    USING (owner_id = current_setting('app.user_id')::uuid);
CREATE POLICY documents_insert_policy ON documents
    FOR INSERT
    TO authenticated
    WITH CHECK (true);
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
"#;
    let options = rls_options(Some(audit_table_name));

    let mut conn = helpers::apply_translated_ddl(MONITOR_SCHEMA, &options);

    // Set session user to alice.
    let user_alice = Uuid::new_v4();
    helpers::set_session_user_id(&user_alice);

    // Insert a bob-owned document through the VIEW as alice.
    // WITH CHECK(true) allows it; SELECT USING(owner_id = alice) hides it.
    let user_bob = Uuid::new_v4();
    let doc_id = Uuid::new_v4();
    // Translator output for DML must be applied via sql_query; typed DSL
    // cannot express the view-path insert through translated RLS triggers.
    diesel::sql_query("INSERT INTO documents (id, owner_id, title, content) VALUES (?, ?, ?, ?)")
        .bind::<diesel::sql_types::Binary, _>(doc_id.as_bytes())
        .bind::<diesel::sql_types::Binary, _>(user_bob.as_bytes())
        .bind::<diesel::sql_types::Text, _>("Bob's Secret")
        .bind::<diesel::sql_types::Text, _>("Content")
        .execute(&mut conn)?;

    // Alice cannot see bob's document through the view.
    let visible_docs: Vec<Document> = schema::documents::table.load::<Document>(&mut conn)?;
    assert_eq!(visible_docs.len(), 0, "Alice should not see Bob's document through the view");

    // The monitoring trigger must have logged the SELECT-visibility mismatch.
    #[derive(QueryableByName, Debug)]
    struct ViolationRecord {
        #[diesel(sql_type = diesel::sql_types::Text)]
        table_name: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        violation_type: String,
    }
    let violations: Vec<ViolationRecord> =
        diesel::sql_query(format!("SELECT table_name, violation_type FROM {audit_table_name}"))
            .load(&mut conn)?;
    assert_eq!(violations.len(), 1, "Should have logged exactly one audit row");
    assert_eq!(violations[0].table_name, "documents");
    // The monitor now reports 'select_not_visible', not 'rls_policy_violation',
    // because a write whose new row is not SELECT-visible is not a policy
    // violation in the PostgreSQL sense.
    assert_eq!(violations[0].violation_type, "select_not_visible");

    Ok(())
}

#[test]
fn test_validation_views_exist() -> Result<(), Box<dyn std::error::Error>> {
    // Use a schema where INSERT WITH CHECK (true) allows any insert but SELECT
    // USING restricts visibility by owner. Alice inserts alice's doc (visible)
    // and then inserts bob's doc through the view (not visible to alice).
    // The violations view must show only bob's doc.
    const VALIDATION_SCHEMA: &str = r#"
CREATE ROLE authenticated;
CREATE TABLE documents (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL,
    title TEXT NOT NULL,
    content TEXT NOT NULL
);
ALTER TABLE documents ENABLE ROW LEVEL SECURITY;
CREATE POLICY documents_select_policy ON documents
    FOR SELECT
    TO authenticated
    USING (owner_id = current_setting('app.user_id')::uuid);
CREATE POLICY documents_insert_policy ON documents
    FOR INSERT
    TO authenticated
    WITH CHECK (true);
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;
"#;
    let options = rls_options(Some("rls_audit"));

    let sql = helpers::translate_pg(VALIDATION_SCHEMA, &options)?.join("\n");

    assert!(
        sql.contains("CREATE VIEW documents_rls_violations"),
        "Expected validation view creation, got:\n{}",
        sql
    );

    let mut conn = helpers::apply_translated_ddl(VALIDATION_SCHEMA, &options);

    let user_alice = Uuid::new_v4();
    let user_bob = Uuid::new_v4();
    helpers::set_session_user_id(&user_alice);

    // Alice inserts her own doc through the view (WITH CHECK=true, visible to
    // alice).
    let alice_doc_id = Uuid::new_v4();
    // View-path insert; typed DSL cannot express the INSTEAD OF trigger path.
    diesel::sql_query("INSERT INTO documents (id, owner_id, title, content) VALUES (?, ?, ?, ?)")
        .bind::<diesel::sql_types::Binary, _>(alice_doc_id.as_bytes())
        .bind::<diesel::sql_types::Binary, _>(user_alice.as_bytes())
        .bind::<diesel::sql_types::Text, _>("Alice's Doc")
        .bind::<diesel::sql_types::Text, _>("Content")
        .execute(&mut conn)?;

    // Alice inserts a bob-owned doc through the view (WITH CHECK=true, not
    // visible to alice).
    let bob_doc_id = Uuid::new_v4();
    diesel::sql_query("INSERT INTO documents (id, owner_id, title, content) VALUES (?, ?, ?, ?)")
        .bind::<diesel::sql_types::Binary, _>(bob_doc_id.as_bytes())
        .bind::<diesel::sql_types::Binary, _>(user_bob.as_bytes())
        .bind::<diesel::sql_types::Text, _>("Bob's Doc")
        .bind::<diesel::sql_types::Text, _>("Content")
        .execute(&mut conn)?;

    // Violations view: rows in backing table not visible through SELECT USING.
    let violations: Vec<Document> =
        diesel::sql_query("SELECT * FROM documents_rls_violations").load::<Document>(&mut conn)?;

    assert_eq!(violations.len(), 1, "Should have exactly one violation in the view");
    assert_eq!(violations[0].title, "Bob's Doc");

    Ok(())
}
