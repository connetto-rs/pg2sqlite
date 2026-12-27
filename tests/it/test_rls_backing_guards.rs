//! Backing-table guards: BEFORE INSERT (R2-1) and BEFORE UPDATE (R2-2), plus
//! monitor demotion from abort to log (R2-3).
//!
//! R2-1: With RLS enabled and zero INSERT policies,
//! `generate_insert_check_trigger_sql` returns `Ok(None)`, so no backing-table
//! BEFORE INSERT guard exists. In strict mode, `rewrite_rls_view_insert`
//! redirects INSERT...RETURNING straight at the backing table; without a guard
//! the row lands even though PostgreSQL would refuse (deny-by-default). Fix:
//! emit an unconditional RAISE guard whenever no INSERT or ALL policy exists,
//! and emit that guard regardless of strict mode.
//!
//! R2-2: The backing table has a BEFORE INSERT guard but no BEFORE UPDATE
//! guard, so an ON CONFLICT DO UPDATE redirected to the backing table writes
//! past UPDATE policies. Measured: bob's row overwritten by alice even though
//! UPDATE USING (owner = current_user) would block it. Fix: emit a BEFORE
//! UPDATE guard that raises when USING(OLD) IS NOT TRUE or WITH CHECK(NEW) IS
//! NOT TRUE.
//!
//! R2-3: The AFTER INSERT/UPDATE monitoring trigger aborts in strict mode
//! whenever the new row is not SELECT-visible, but PostgreSQL only requires
//! visibility when the statement carries RETURNING. Fix: remove the RAISE leg
//! from the monitoring triggers; both modes now log only, and enforcement stays
//! in the INSTEAD OF and backing-guard triggers.

use std::cell::Cell;

use diesel::{connection::SimpleConnection, prelude::*};
use helpers::apply_translated_ddl as apply;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs, deployment::deployment, raw_query},
};

diesel::define_sql_function! {
    /// Reports whether the current backing write is exempt from RLS checks.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

thread_local! {
    static WRITE_IS_EXEMPT: Cell<bool> = const { Cell::new(false) };
}

// ---------------------------------------------------------------------------
// Schema definitions used across all three findings
// ---------------------------------------------------------------------------

/// Zero INSERT/ALL policies -- deny-by-default on the INSERT path.
const ZERO_POLICY_SCHEMA: &str = "
    CREATE ROLE alice;
    CREATE TABLE posts (
        id INTEGER PRIMARY KEY,
        body TEXT NOT NULL DEFAULT ''
    );
    ALTER TABLE posts ENABLE ROW LEVEL SECURITY;
    GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO alice;
";

/// sel USING(true), ins WITH CHECK(true), upd FOR UPDATE USING(owner =
/// current_user). WITH CHECK(true) makes INSERT always pass; UPDATE is
/// owner-scoped.
const GUARDED_SCHEMA: &str = "
    CREATE ROLE alice;
    CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        owner TEXT NOT NULL,
        body TEXT NOT NULL DEFAULT ''
    );
    ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY items_sel ON items FOR SELECT USING (true);
    CREATE POLICY items_ins ON items FOR INSERT WITH CHECK (true);
    CREATE POLICY items_upd ON items FOR UPDATE USING (owner = current_user);
    GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO alice;
";

/// ins WITH CHECK(true), sel USING(owner = current_user) -- the R2-3 case:
/// an insert can land without being SELECT-visible to the inserting user.
const INVISIBLE_INSERT_SCHEMA: &str = "
    CREATE ROLE alice;
    CREATE TABLE events (
        id INTEGER PRIMARY KEY,
        owner TEXT NOT NULL,
        msg TEXT NOT NULL DEFAULT ''
    );
    ALTER TABLE events ENABLE ROW LEVEL SECURITY;
    CREATE POLICY events_ins ON events FOR INSERT WITH CHECK (true);
    CREATE POLICY events_sel ON events FOR SELECT USING (owner = current_user);
    GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO alice;
";

const SHARED_READ_OWNER_WRITE_SCHEMA: &str = "
    CREATE ROLE alice;
    CREATE TABLE shared_items (
        id INTEGER PRIMARY KEY,
        owner TEXT NOT NULL,
        body TEXT NOT NULL DEFAULT ''
    );
    ALTER TABLE shared_items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY shared_items_select ON shared_items FOR SELECT USING (true);
    CREATE POLICY shared_items_insert ON shared_items
        FOR INSERT WITH CHECK (owner = current_user);
    CREATE POLICY shared_items_update ON shared_items
        FOR UPDATE USING (owner = current_user) WITH CHECK (owner = current_user);
    GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO alice;
";

// ---------------------------------------------------------------------------
// Diesel table! schemas for typed reads/writes
// ---------------------------------------------------------------------------

mod schema {
    diesel::table! {
        items_rls (id) {
            id -> Integer,
            owner -> Text,
            body -> Text,
        }
    }
    diesel::table! {
        events_rls (id) {
            id -> Integer,
            owner -> Text,
            msg -> Text,
        }
    }
    diesel::table! {
        shared_items_rls (id) {
            id -> Integer,
            owner -> Text,
            body -> Text,
        }
    }
    diesel::table! {
        side_effects (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        rls_audit (id) {
            id -> Integer,
            violation_type -> Text,
            row_identifier -> Text,
            detail -> Text,
        }
    }
}

// ---------------------------------------------------------------------------
// Insertable structs (typed seed path)
// ---------------------------------------------------------------------------

#[derive(Insertable)]
#[diesel(table_name = schema::items_rls)]
struct ItemRow {
    id: i32,
    owner: String,
    body: String,
}

/// The audit columns the tests assert on.
#[derive(Queryable, Selectable, Debug)]
#[diesel(table_name = schema::rls_audit)]
struct AuditLog {
    violation_type: String,
    detail: String,
}

fn audit_rows(conn: &mut SqliteConnection) -> Vec<AuditLog> {
    schema::rls_audit::table.select(AuditLog::as_select()).load(conn).expect("audit rows")
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn strict_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_strict_rls_validation()
        .with_deployment(deployment(["alice"], []))
        .acting_as("alice")
}

fn monitor_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment(["alice"], []))
        .acting_as("alice")
}

fn exemption_opts() -> Pg2SqliteOptions {
    strict_opts().with_rls_exemption_function("write_is_exempt")
}

fn set_write_exempt(exempt: bool) {
    WRITE_IS_EXEMPT.with(|value| value.set(exempt));
}

fn apply_with_exemption(pg: &str) -> SqliteConnection {
    set_write_exempt(false);
    let mut conn = apply(pg, &exemption_opts());
    write_is_exempt_utils::register_nondeterministic_impl(&mut conn, || {
        WRITE_IS_EXEMPT.with(Cell::get)
    })
    .expect("register write_is_exempt");
    conn
}

/// A `bob` row with `id` 1 in the `shared_items` backing table.
fn insert_shared_item(
    conn: &mut SqliteConnection,
    body: &str,
) -> diesel::result::QueryResult<usize> {
    diesel::insert_into(schema::shared_items_rls::table)
        .values((
            schema::shared_items_rls::id.eq(1),
            schema::shared_items_rls::owner.eq("bob"),
            schema::shared_items_rls::body.eq(body),
        ))
        .execute(conn)
}

fn rendered_translation(pg: &str, opts: &Pg2SqliteOptions) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate(opts)
        .expect("translate")
        .into_vec()
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn apply_rendered(conn: &mut SqliteConnection, statements: &[String]) {
    for statement in statements {
        conn.batch_execute(statement).expect("apply translated statement");
    }
}

/// Translates `pg_dml` in the context of `schema` and returns the tail
/// statements (those beyond the schema-only translation) as rendered strings.
fn translate_dml_tail(pg_dml: &str, schema: &str, opts: &Pg2SqliteOptions) -> Vec<String> {
    let schema_len = BothCatalogs::default()
        .sql(schema)
        .expect("parse schema")
        .translate(opts)
        .expect("translate schema")
        .into_vec()
        .len();
    let combined = format!("{schema}\n{pg_dml}");
    BothCatalogs::default()
        .sql(&combined)
        .expect("parse combined")
        .translate(opts)
        .expect("translate combined")
        .into_vec()
        .into_iter()
        .skip(schema_len)
        .map(|s| s.to_string())
        .collect()
}

/// Runs all translated DML statements; returns the last execute result.
fn run_dml(
    conn: &mut SqliteConnection,
    pg_dml: &str,
    schema: &str,
    opts: &Pg2SqliteOptions,
) -> QueryResult<usize> {
    let stmts = translate_dml_tail(pg_dml, schema, opts);
    let mut last = 0usize;
    for stmt in stmts {
        // The translator's output cannot be expressed via the typed DSL.
        last = diesel::sql_query(stmt).execute(conn)?;
    }
    Ok(last)
}

// ---------------------------------------------------------------------------
// R2-2: ON CONFLICT DO UPDATE bypasses UPDATE policies on the backing table
// ---------------------------------------------------------------------------

/// Before the fix: no BEFORE UPDATE guard exists on the backing table, so
/// ON CONFLICT DO UPDATE redirected there can overwrite a row whose owner
/// fails UPDATE USING. Measured: alice overwrites bob's row.
///
/// After the fix: a BEFORE UPDATE guard raises when USING(OLD) IS NOT TRUE.
#[test]
fn on_conflict_do_update_on_foreign_row_is_refused() {
    let mut conn = apply(GUARDED_SCHEMA, &strict_opts());
    // Seed bob's row directly into the backing table (bypasses INSERT trigger
    // during fixture setup; WITH CHECK(true) would also pass through the view).
    diesel::insert_into(schema::items_rls::table)
        .values(ItemRow { id: 1, owner: "bob".to_owned(), body: "original".to_owned() })
        .execute(&mut conn)
        .expect("seed bob row");

    // alice tries to upsert onto bob's id. UPDATE USING (owner = current_user)
    // evaluates against OLD.owner='bob' != 'alice' -> should raise.
    let result = run_dml(
        &mut conn,
        "INSERT INTO items (id, owner, body) VALUES (1, 'alice', 'hijack') \
         ON CONFLICT (id) DO UPDATE SET body = excluded.body",
        GUARDED_SCHEMA,
        &strict_opts(),
    );
    assert!(result.is_err(), "UPDATE USING must block alice updating bob's row; got success");
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("row-level security") || msg.contains("abort"),
        "expected policy refusal, got: {msg}"
    );

    // bob's row must be unchanged.
    let body: String = schema::items_rls::table
        .filter(schema::items_rls::id.eq(1))
        .select(schema::items_rls::body)
        .first(&mut conn)
        .expect("bob row must still exist");
    assert_eq!(body, "original", "bob's row must not be overwritten");
}

// ---------------------------------------------------------------------------
// R2-3: strict monitor aborts a PostgreSQL-valid invisible insert
// ---------------------------------------------------------------------------

/// Before the fix: strict mode's AFTER INSERT monitor aborts whenever the new
/// row is not SELECT-visible, even when PostgreSQL would accept the write.
/// PostgreSQL ground truth: INSERT with no RETURNING is allowed even if the
/// new row fails the SELECT policy. Today this aborts.
///
/// After the fix: the monitor only logs; enforcement stays in the INSTEAD OF
/// and backing-guard triggers.
#[test]
fn strict_monitor_allows_invisible_view_path_insert() {
    let mut conn = apply(INVISIBLE_INSERT_SCHEMA, &strict_opts());

    // INSERT bob-owned row through the view as alice, no RETURNING.
    // WITH CHECK(true) -> passes the INSERT trigger.
    // SELECT USING(owner = current_user = 'alice') -> bob's row not visible.
    // Strict monitor (old behavior): aborts because not visible.
    // After fix: logs only, insert succeeds.
    run_dml(
        &mut conn,
        "INSERT INTO events (id, owner, msg) VALUES (1, 'bob', 'hello')",
        INVISIBLE_INSERT_SCHEMA,
        &strict_opts(),
    )
    .expect("INSERT of invisible row through view must succeed without RETURNING");

    // Row is in the backing table.
    let count: i64 = schema::events_rls::table.count().get_result(&mut conn).expect("count");
    assert_eq!(count, 1, "bob's row must be in the backing table");

    // Row is not visible through alice's SELECT view.
    let visible: i64 = diesel::sql_query("SELECT COUNT(*) as count FROM events")
        .get_result::<helpers::Count>(&mut conn)
        .expect("view count")
        .count;
    assert_eq!(visible, 0, "bob's row must not be visible through alice's view");

    // Audit table has a log row with honest wording (no policy-violation
    // claim).
    let audit = audit_rows(&mut conn);
    assert_eq!(audit.len(), 1, "monitor must log exactly one row");
    let row = &audit[0];
    assert_ne!(
        row.violation_type, "rls_policy_violation",
        "log must not claim a policy violation for a PostgreSQL-valid write"
    );
    let detail = &row.detail;
    assert!(
        detail.contains("RETURNING") || detail.contains("readable") || detail.contains("visible"),
        "detail must explain the SELECT-only mismatch, got: {detail}"
    );
}

/// A key whose quoted form runs past the audit table's bound is logged cut to
/// that bound, and the write the monitor watches goes through.
#[test]
fn monitor_cuts_a_long_row_identifier() {
    const LONG_KEY_SCHEMA: &str = "
        CREATE ROLE alice;
        CREATE TABLE notes (
            key TEXT PRIMARY KEY,
            owner TEXT NOT NULL
        );
        ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY notes_ins ON notes FOR INSERT WITH CHECK (true);
        CREATE POLICY notes_sel ON notes FOR SELECT USING (owner = current_user);
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO alice;
    ";
    let mut conn = apply(LONG_KEY_SCHEMA, &monitor_opts());
    let key = "k".repeat(5000);

    run_dml(
        &mut conn,
        &format!("INSERT INTO notes (key, owner) VALUES ('{key}', 'bob')"),
        LONG_KEY_SCHEMA,
        &monitor_opts(),
    )
    .expect("a long key must not fail the monitored INSERT");

    let identifiers: Vec<String> = schema::rls_audit::table
        .select(schema::rls_audit::row_identifier)
        .load(&mut conn)
        .expect("audit rows");
    assert_eq!(identifiers.len(), 1, "monitor must log one row");
    assert_eq!(identifiers[0], format!("key='{}", "k".repeat(4096 - "key='".len())));
}

#[test]
fn configured_but_unregistered_exemption_fails_closed() {
    let mut conn = apply(SHARED_READ_OWNER_WRITE_SCHEMA, &exemption_opts());

    let error = insert_shared_item(&mut conn, "server")
        .expect_err("an unavailable exemption function must not allow the write");
    assert!(
        error.to_string().contains("write_is_exempt"),
        "the missing function must be named: {error}"
    );
}

#[test]
fn null_and_error_exemption_results_abort_writes() {
    use helpers::raising::{Raised, Raising};

    let translated = rendered_translation(ZERO_POLICY_SCHEMA, &exemption_opts());
    let mut null_connection = SqliteConnection::establish(":memory:").expect("open");
    null_connection
        .register_noarg_sql_function::<diesel::sql_types::Nullable<diesel::sql_types::Bool>, _, _>(
            "write_is_exempt",
            diesel::sqlite::SqliteFunctionBehavior::empty(),
            || None::<bool>,
        )
        .expect("register nullable exemption");
    apply_rendered(&mut null_connection, &translated);
    assert!(
        raw_query::execute(
            &mut null_connection,
            "INSERT INTO posts_rls (body) VALUES ('blocked')",
            []
        )
        .is_err()
    );

    let mut error_connection = SqliteConnection::establish(":memory:").expect("open");
    error_connection
        .register_noarg_sql_function::<diesel::sql_types::Bool, _, _>(
            "write_is_exempt",
            diesel::sqlite::SqliteFunctionBehavior::empty(),
            || Raising::<bool>(Err(Raised("exemption failed".to_owned()))),
        )
        .expect("register failing exemption");
    apply_rendered(&mut error_connection, &translated);
    let error = raw_query::execute(
        &mut error_connection,
        "INSERT INTO posts_rls (body) VALUES ('blocked')",
        [],
    )
    .expect_err("a raising exemption aborts the write");
    assert!(error.to_string().contains("exemption failed"), "{error}");
}

#[test]
fn exempt_write_keeps_constraints_and_unrelated_triggers_active() {
    let mut conn = apply_with_exemption(SHARED_READ_OWNER_WRITE_SCHEMA);
    diesel::connection::SimpleConnection::batch_execute(
        &mut conn,
        "CREATE TABLE side_effects (id INTEGER PRIMARY KEY);
         CREATE TRIGGER record_shared_item AFTER INSERT ON shared_items_rls
         BEGIN INSERT INTO side_effects (id) VALUES (NEW.id); END;",
    )
    .expect("install unrelated trigger");
    set_write_exempt(true);

    insert_shared_item(&mut conn, "server").expect("the exempt write must land");
    assert_eq!(
        schema::side_effects::table
            .select(schema::side_effects::id)
            .load::<i32>(&mut conn)
            .expect("read trigger side effect"),
        vec![1],
        "the unrelated trigger must still run"
    );
    assert!(
        diesel::insert_into(schema::shared_items_rls::table)
            .values((
                schema::shared_items_rls::id.eq(1),
                schema::shared_items_rls::owner.eq("bob"),
                schema::shared_items_rls::body.eq("duplicate"),
            ))
            .execute(&mut conn)
            .is_err(),
        "the exemption must not bypass physical uniqueness"
    );
}
