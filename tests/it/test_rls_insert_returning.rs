//! Red tests: `INSERT INTO <view> ... RETURNING ...` against an
//! RLS-translated table must surface the row the INSTEAD OF INSERT
//! trigger writes into the backing table. Today RETURNING through
//! the view yields NULL columns because the trigger forwards the
//! INSERT to the backing table while RETURNING reads from the view.
//!
//! These tests pin the expected behaviour: every column listed in
//! RETURNING (including auto-assigned integer primary keys) must
//! come back as the value actually stored.

use diesel::{Connection, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{caller, deployment},
};

const RLS_SCHEMA: &str = "\
CREATE TABLE documents (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL,
    title TEXT NOT NULL,
    content TEXT
);
ALTER TABLE documents ENABLE ROW LEVEL SECURITY;
CREATE POLICY documents_select_policy ON documents
    FOR SELECT USING (owner_id = current_setting('app.user_id')::integer);
CREATE POLICY documents_insert_policy ON documents
    FOR INSERT WITH CHECK (owner_id = current_setting('app.user_id')::integer);
INSERT INTO documents (id, owner_id, title) VALUES (1, 42, 'First');
";

fn opts() -> Pg2SqliteOptions {
    // Strict RLS validation is the gate that unlocks the INSERT-RETURNING
    // rewrite + the backing-table BEFORE INSERT guard trigger. Default
    // monitor mode keeps the existing INSTEAD OF INSERT path (which
    // surfaces NULL for RETURNING) so monitor-mode audit scenarios are
    // not broken by this change.
    Pg2SqliteOptions::default()
        .with_sqlitegis_enabled()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_rls_audit_table_name("rls_violations")
        .with_strict_rls_validation()
        .with_deployment(deployment([], [caller("app.user_id", "integer")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
}

fn translate(schema: &str, opts: &Pg2SqliteOptions) -> String {
    BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate(opts)
        .expect("translate")
        .into_vec()
        .iter()
        .map(|s| format!("{s};"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn translate_parserdb(schema: &str, opts: &Pg2SqliteOptions) -> String {
    crate::helpers::translate_pg_parserdb(
        &format!("{}{schema}", crate::helpers::catalogs::CLUSTER_ROLES),
        opts,
    )
    .expect("translate")
    .iter()
    .map(|statement| format!("{statement};"))
    .collect::<Vec<_>>()
    .join("\n")
}

fn translate_query_tail(pg_query: &str, schema: &str, opts: &Pg2SqliteOptions) -> String {
    // Same shape as `translator::translate_query` in the playground:
    // translate `schema + query` together and keep only the tail.
    let schema_stmts = BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate(opts)
        .expect("translate")
        .into_vec();
    let combined = format!("{schema};\n{pg_query}");
    let combined_stmts = BothCatalogs::default()
        .sql(&combined)
        .expect("parse")
        .translate(opts)
        .expect("translate")
        .into_vec();
    combined_stmts
        .into_iter()
        .skip(schema_stmts.len())
        .map(|s| format!("{s};"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[diesel::declare_sql_function]
extern "SQL" {
    fn current_app_user() -> diesel::sql_types::BigInt;
}

fn open_with_session_user() -> diesel::sqlite::SqliteConnection {
    let mut connection = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    current_app_user_utils::register_impl(&mut connection, || 42i64).unwrap();
    connection
}

#[test]
fn insert_returning_star_yields_full_row_from_backing_table() {
    let opts = opts();
    let schema = RLS_SCHEMA
        .replace("id INTEGER PRIMARY KEY", "id SERIAL PRIMARY KEY")
        .replace("VALUES (1, 42, 'First')", "VALUES (0, 42, 'First')");
    let mut conn = open_with_session_user();
    conn.batch_execute(&translate(&schema, &opts)).expect("apply schema");

    let sql = translate_query_tail(
        "INSERT INTO documents (owner_id, title) VALUES (42, 'star') RETURNING *",
        &schema,
        &opts,
    );
    let row = crate::helpers::raw_query::query_row(
        &mut conn,
        sql.trim_end_matches(";\n").trim_end_matches(';'),
        [],
    )
    .expect("RETURNING * must produce a row");
    let (id, owner_id, title): (Option<i64>, Option<i64>, Option<String>) =
        (row.get(0), row.get(1), row.get(2));

    assert!(id.is_some(), "RETURNING * must surface the assigned PK, got NULL");
    assert_eq!(owner_id, Some(42), "owner_id must come back as written");
    assert_eq!(title.as_deref(), Some("star"), "title must come back as written");
}

/// The default validation mode emits no backing-table guard, so a
/// RETURNING-bearing insert has to stay on the view, whose row carries only
/// what the caller wrote. A column the database fills in would come back NULL,
/// so translation refuses instead of answering wrongly.
fn monitor_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_rls_audit_table_name("rls_violations")
        .with_deployment(deployment([], [caller("app.user_id", "integer")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
}

fn translate_error(pg_query: &str, opts: &Pg2SqliteOptions) -> String {
    Pg2Sqlite::default()
        .sql(&format!("{RLS_SCHEMA};\n{pg_query}"))
        .expect("parse")
        .translate(opts)
        .expect_err("the returned column cannot be answered from the view")
        .to_string()
}

#[test]
fn monitor_mode_refuses_returning_the_assigned_key() {
    let error = translate_error(
        "INSERT INTO documents (owner_id, title) VALUES (42, 'x') RETURNING id;",
        &monitor_opts(),
    );
    assert!(error.contains("RETURNING reads id"), "the refusal must name the column: {error}");
    assert!(
        error.contains("with_strict_rls_validation"),
        "the refusal must name the option that makes it work: {error}"
    );
}

const TAG_SCHEMA: &str = "\
CREATE TABLE tags (
    id INT PRIMARY KEY,
    label TEXT DEFAULT 'none',
    twice INT GENERATED ALWAYS AS (id * 2) STORED
);
ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
CREATE POLICY every ON tags USING (true);
";

/// A view row holds each value the insert writes, so `RETURNING` answers the
/// key and a defaulted column from it, as PostgreSQL does.
#[test]
fn monitor_mode_returns_the_columns_the_insert_writes() {
    let opts = monitor_opts();
    for (insert, expected) in [
        ("INSERT INTO tags (id, label) VALUES (1, 'a') RETURNING id, label", vec![(1, "a")]),
        ("INSERT INTO tags (label, id) VALUES ('a', 1) RETURNING id, label", vec![(1, "a")]),
        (
            "INSERT INTO tags (id, label) VALUES (1, 'a'), (2, 'b') RETURNING id, label",
            vec![(1, "a"), (2, "b")],
        ),
        ("INSERT INTO tags VALUES (1, 'a') RETURNING id, label", vec![(1, "a")]),
        ("INSERT INTO tags VALUES (1, 'a', DEFAULT) RETURNING id, label", vec![(1, "a")]),
        ("INSERT INTO tags (id, label) SELECT 1, 'a' RETURNING id, label", vec![(1, "a")]),
        ("INSERT INTO tags SELECT 1, 'a' RETURNING id, label", vec![(1, "a")]),
        ("INSERT INTO tags (id, label) VALUES (1, DEFAULT) RETURNING id, 'x'", vec![(1, "x")]),
    ] {
        let mut connection = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
        connection.batch_execute(&translate(TAG_SCHEMA, &opts)).expect("apply schema");
        let sql = translate_query_tail(insert, TAG_SCHEMA, &opts);
        let returned: Vec<(i64, String)> =
            crate::helpers::raw_query::query(&mut connection, sql.trim_end_matches(';'), [])
                .unwrap_or_else(|error| panic!("{insert}: {error}"))
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
        let expected: Vec<(i64, String)> =
            expected.into_iter().map(|(id, label)| (id, label.to_owned())).collect();
        assert_eq!(returned, expected, "{insert}");
        let stored: Vec<i64> = crate::helpers::raw_query::query(
            &mut connection,
            "SELECT id FROM tags ORDER BY id",
            [],
        )
        .expect("read the stored rows")
        .iter()
        .map(|row| row.get(0))
        .collect();
        let ids: Vec<i64> = expected.iter().map(|(id, _)| *id).collect();
        assert_eq!(stored, ids, "{insert}");
    }
}

/// The view fills in no column the insert leaves to the database in some row,
/// and a `NULL` reaching it takes the column's default.
#[test]
fn monitor_mode_refuses_returning_a_column_the_database_fills() {
    for (insert, column) in [
        ("INSERT INTO tags (label) VALUES ('a') RETURNING id", "id"),
        ("INSERT INTO tags (label) SELECT 'a' RETURNING id", "id"),
        ("INSERT INTO tags (id, label) VALUES (NULL, 'a') RETURNING id", "id"),
        ("INSERT INTO tags (id) VALUES (1) RETURNING id, label", "label"),
        ("INSERT INTO tags VALUES (1) RETURNING label", "label"),
        ("INSERT INTO tags (id, label) VALUES (1, DEFAULT) RETURNING label", "label"),
        ("INSERT INTO tags (id, label) VALUES (1, 'a'), (2, DEFAULT) RETURNING label", "label"),
        ("INSERT INTO tags (id, label) VALUES (1, NULL) RETURNING label", "label"),
        ("INSERT INTO tags (id, label) VALUES (1, 'a') RETURNING *", "twice"),
        ("INSERT INTO tags VALUES (1, 'a', DEFAULT) RETURNING twice", "twice"),
        ("INSERT INTO tags DEFAULT VALUES RETURNING label", "label"),
    ] {
        let error = Pg2Sqlite::default()
            .sql(&format!("{TAG_SCHEMA}{insert}"))
            .expect("parse")
            .translate(&monitor_opts())
            .expect_err(insert)
            .to_string();
        assert!(error.contains(&format!("RETURNING reads {column} back")), "{insert}: {error}");
    }
}

// --- M1: strict-mode backing-table INSERT guard mis-combines policies --------

mod m1_tests {
    use diesel::{prelude::*, sqlite::SqliteConnection};
    use pg2sqlite::prelude::Pg2SqliteOptions;

    use crate::helpers::catalogs::BothCatalogs;

    fn strict_opts() -> Pg2SqliteOptions {
        Pg2SqliteOptions::default()
            .with_rls_audit_table_name("rls_violations")
            .with_strict_rls_validation()
    }

    fn apply(schema: &str) -> SqliteConnection {
        let stmts = BothCatalogs::default()
            .sql(schema)
            .expect("parse")
            .translate(&strict_opts())
            .expect("translate")
            .into_vec();
        let mut conn = SqliteConnection::establish(":memory:").expect("open db");
        for s in &stmts {
            // CREATE TABLE / CREATE VIEW / CREATE TRIGGER: DDL the typed DSL
            // cannot express.
            diesel::sql_query(s.to_string()).execute(&mut conn).expect("apply DDL");
        }
        conn
    }

    // Schema: same USING-only FOR ALL policy, plus a wide-open SELECT policy.
    // Read visibility and the write check now diverge, so the strict
    // monitor's visibility check no longer masks the missing USING fallback
    // in generate_insert_check_trigger_sql.
    const M1C: &str = "\
CREATE TABLE m1c (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL
);
ALTER TABLE m1c ENABLE ROW LEVEL SECURITY;
CREATE POLICY m1c_sel ON m1c FOR SELECT USING (true);
CREATE POLICY m1c_all ON m1c FOR ALL USING (owner = 'alice');
";

    diesel::table! {
        m1c_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }

    #[derive(Insertable)]
    #[diesel(table_name = m1c_rls)]
    struct M1cRow {
        id: i32,
        owner: String,
    }

    /// PostgreSQL refuses this insert: the FOR ALL policy's USING clause is
    /// the write check regardless of what other SELECT policies make
    /// readable. Measured today this passes, but only through a second bug:
    /// the emitted view drops the FOR SELECT policy when a FOR ALL policy is
    /// present (pinned in test_rls_multiple_policies.rs), so the strict
    /// monitor's visibility check happens to refuse the row. Once the view
    /// ORs the policies as PostgreSQL does, only a real USING fallback guard
    /// in generate_insert_check_trigger_sql keeps this refusal alive.
    #[test]
    fn strict_mode_using_fallback_not_masked_by_read_visibility() {
        let mut conn = apply(M1C);
        let result = diesel::insert_into(m1c_rls::table)
            .values(M1cRow { id: 1, owner: "bob".to_owned() })
            .execute(&mut conn);
        assert!(
            result.is_err(),
            "a row violating the FOR ALL USING write check must be refused even when readable"
        );
    }
}

/// The acting role reads `id`, `owner` and `title` of `items` and inserts and
/// updates `note`, which it cannot read, so the table is a view over its
/// backing table. It reads all of `notes` and inserts into part of it, which
/// puts a view there too.
const GRANT_SCHEMA: &str = "\
CREATE ROLE app_user;
CREATE TABLE items (id INTEGER PRIMARY KEY, owner TEXT, title TEXT, note TEXT);
GRANT SELECT (id, owner, title), INSERT (id, owner, note), UPDATE (owner, note) ON items TO app_user;
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, flag TEXT);
GRANT SELECT, INSERT (id, body) ON notes TO app_user;
CREATE TABLE logs (id INTEGER PRIMARY KEY, line TEXT);
GRANT SELECT (id) ON logs TO app_user;
";

fn grant_opts() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_strict_rls_validation()
        .with_deployment(deployment(["app_user"], []))
        .with_acting_role("app_user")
}

fn translate_grant_query(pg_query: &str) -> Result<String, pg2sqlite::errors::Error> {
    let opts = grant_opts();
    let schema = format!("{}{GRANT_SCHEMA}", crate::helpers::catalogs::CLUSTER_ROLES);
    let schema_len = Pg2Sqlite::default().sql(&schema)?.translate(&opts)?.into_vec().len();
    let statements =
        Pg2Sqlite::default().sql(&format!("{schema}\n{pg_query}"))?.translate(&opts)?.into_vec();
    Ok(statements.into_iter().skip(schema_len).map(|s| s.to_string()).collect())
}

/// A RETURNING insert skips the view's triggers, so the redirect answers for
/// the acting role's grants itself, the way the view would.
#[test]
fn insert_returning_through_a_grant_view_keeps_to_the_grants() {
    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    conn.batch_execute(&translate_parserdb(GRANT_SCHEMA, &grant_opts())).expect("apply schema");

    let star = translate_grant_query("INSERT INTO items (id, owner) VALUES (1, 'a') RETURNING *")
        .expect("an insert of insertable columns translates");
    let row = crate::helpers::raw_query::query_row(&mut conn, &star, [])
        .expect("the redirected insert runs");
    let names: Vec<String> = row.column_names().map(str::to_owned).collect();
    assert_eq!(names, ["id", "owner", "title"], "RETURNING * names the readable columns");
    let row: (i64, String) = (row.get(0), row.get(1));
    assert_eq!(row, (1, "a".to_owned()));

    let mut returned = |query: &str| -> Vec<String> {
        let sql = translate_grant_query(query).expect(query);
        let row = crate::helpers::raw_query::query_row(&mut conn, &sql, []).expect(query);
        row.column_names().map(str::to_owned).collect()
    };
    assert_eq!(
        returned("INSERT INTO items VALUES (2, 'b') RETURNING items.*"),
        ["id", "owner", "title"]
    );
    assert_eq!(
        returned("INSERT INTO notes (id, body) VALUES (1, 'b') RETURNING *"),
        ["id", "body", "flag"],
        "RETURNING * on a table read in full names every column"
    );

    let refusal = |query: &str| translate_grant_query(query).expect_err(query).to_string();
    assert!(
        refusal("INSERT INTO items (id, title) VALUES (2, 't') RETURNING id")
            .contains("permission denied for table items")
    );
    assert!(
        refusal("INSERT INTO items (id, note) VALUES (2, 'n') RETURNING id")
            .contains("may insert into column note of items but not read it")
    );
    assert!(
        refusal("INSERT INTO items (id) VALUES (2) RETURNING note")
            .contains("permission denied for table items")
    );
    assert!(
        refusal("INSERT INTO items (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET title = 'x'")
            .contains("permission denied for table items")
    );
    assert!(
        refusal("INSERT INTO items VALUES (3, 'c', 't') RETURNING id")
            .contains("permission denied for table items"),
        "a bare insert fills the readable columns in order"
    );
    assert!(
        refusal(
            "INSERT INTO items (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET (owner, title) = \
             ('x', 'y')"
        )
        .contains("permission denied for table items")
    );
    assert!(
        refusal(
            "INSERT INTO items (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET note = 'x' \
                 RETURNING id"
        )
        .contains("may update column note of items but not read it")
    );
    assert!(
        refusal("INSERT INTO notes (id, flag) VALUES (2, 'f') RETURNING id")
            .contains("permission denied for table notes")
    );
    assert!(
        refusal("INSERT INTO logs DEFAULT VALUES RETURNING id")
            .contains("permission denied for table logs"),
        "a role inserting into no column has no insert"
    );
    assert!(
        refusal("INSERT INTO items SELECT 3, 'c', 't' RETURNING id")
            .contains("permission denied for table items"),
        "an insert from a query fills as many readable columns as it selects"
    );
    assert_eq!(returned("INSERT INTO items SELECT 4, 'd' RETURNING id"), ["id"]);
    assert_eq!(returned("INSERT INTO notes DEFAULT VALUES RETURNING id"), ["id"]);
    assert_eq!(
        returned("INSERT INTO items SELECT 5, 'e' UNION ALL SELECT 6, 'f' RETURNING id"),
        ["id"]
    );
    assert_eq!(returned("INSERT INTO items (SELECT 7, 'g') RETURNING id"), ["id"]);
    assert!(
        refusal("INSERT INTO items SELECT * FROM notes RETURNING id")
            .contains("permission denied for table items"),
        "a wildcard query fills every readable column"
    );
}
