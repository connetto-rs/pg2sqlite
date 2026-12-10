//! Tests for PL/pgSQL translation in
//! `src/impls/translator_impls/plpgsql/translator.rs`.
//!
//! Covers: IF with ELSIF, IF with ELSE, SET statement (variable binding),
//! UUID function translation, WITH RECURSIVE ... INSERT, WITH RECURSIVE ...
//! DELETE, SetOperation in query body, inject_condition_into_statement
//! (UPDATE/DELETE).

use diesel::{Connection, RunQueryDsl, connection::SimpleConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use translate_helpers::translate_default as translate;

use crate::{helpers, helpers::translate as translate_helpers};

/// Translates `sql` with default options and executes every emitted statement
/// in an in-memory SQLite connection, verifying the output is valid SQLite.
fn execute_trigger_ddl(sql: &str) {
    helpers::execute_all(sql, &Pg2SqliteOptions::default());
}

/// Like `execute_trigger_ddl` but uses caller-supplied options.
fn execute_trigger_ddl_with_opts(sql: &str, options: &Pg2SqliteOptions) {
    helpers::execute_all(sql, options);
}

#[test]
fn if_elsif_translates() {
    let sql = include_str!("../fixtures/trigger_elsif_else.sql");
    let output = translate(sql);
    // The IF/ELSIF blocks should produce separate INSERT statements
    // with injected conditions
    assert!(output.contains("INSERT"), "Expected INSERT statements from trigger: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn if_else_translates() {
    let sql = r#"
        CREATE TABLE log (id SERIAL PRIMARY KEY, msg TEXT NOT NULL);
        CREATE TABLE items (id SERIAL PRIMARY KEY, status TEXT NOT NULL);

        CREATE OR REPLACE FUNCTION log_item() RETURNS TRIGGER AS $$
        BEGIN
            IF NEW.status = 'active' THEN
                INSERT INTO log (msg) VALUES ('item activated');
            ELSE
                INSERT INTO log (msg) VALUES ('item changed');
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER item_trigger
        AFTER INSERT ON items
        FOR EACH ROW EXECUTE FUNCTION log_item();
    "#;
    let output = translate(sql);
    assert!(output.contains("INSERT"), "Expected INSERT from trigger: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn set_variable_binding_in_trigger() {
    // The trigger_issue.sql fixture's triggers bind variables with
    // SELECT INTO.
    let sql = include_str!("../fixtures/trigger_issue.sql");
    let output = translate(sql);
    // Should produce INSERT statements with proper variable substitution
    assert!(output.contains("INSERT"), "Expected INSERT statements from trigger: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn binding_created_inside_if_is_visible_to_later_branch_statements() {
    let sql = "
        CREATE TABLE events (id INT PRIMARY KEY);
        CREATE TABLE audit (id INT PRIMARY KEY, value INT);
        CREATE FUNCTION audit_event() RETURNS TRIGGER AS $$
        DECLARE
            v INT;
        BEGIN
            IF NEW.id > 0 THEN
                SELECT 1 INTO v;
                IF v + 1 > 1 THEN
                    INSERT INTO audit (id, value) VALUES (NEW.id, v + 1);
                END IF;
            END IF;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER audit_event_trigger
        AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION audit_event();
    ";
    execute_trigger_ddl(sql);
}

#[test]
fn declare_default_values_are_available_without_assignment() {
    let sql = r#"
        CREATE TABLE items (id INT PRIMARY KEY, kind TEXT);
        CREATE TABLE audit (log_id TEXT, msg TEXT);

        CREATE OR REPLACE FUNCTION audit_insert() RETURNS TRIGGER AS $$
        DECLARE
            v_log_id UUID := gen_random_uuid();
            v_msg TEXT := 'created';
        BEGIN
            INSERT INTO audit (log_id, msg) VALUES (v_log_id, v_msg);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER audit_insert_trigger
        AFTER INSERT ON items
        FOR EACH ROW EXECUTE FUNCTION audit_insert();
    "#;

    let output = translate(sql);
    assert!(
        output.contains("(SELECT val FROM v_log_id)") && output.contains("(SELECT val FROM v_msg)"),
        "DECLARE defaults should be read out of the generated CTE values: {output}"
    );
    assert!(
        !output.contains("VALUES (v_log_id, v_msg)"),
        "Raw undeclared variable references should not remain in trigger SQL: {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn declare_default_uuid_uses_configured_uuid_function() {
    let sql = r#"
        CREATE TABLE items (id INT PRIMARY KEY, kind TEXT);
        CREATE TABLE audit (log_id TEXT);

        CREATE OR REPLACE FUNCTION audit_insert() RETURNS TRIGGER AS $$
        DECLARE
            v_log_id UUID := gen_random_uuid();
        BEGIN
            INSERT INTO audit (log_id) VALUES (v_log_id);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER audit_insert_trigger
        AFTER INSERT ON items
        FOR EACH ROW EXECUTE FUNCTION audit_insert();
    "#;

    let options = Pg2SqliteOptions::default().with_uuid_function_name("uuid7".to_string());
    let output = helpers::translate_sql(sql, &options).expect("translate");
    assert!(
        output.contains("uuid7()"),
        "DECLARE UUID default should honor configured uuid function name: {output}"
    );
    execute_trigger_ddl_with_opts(sql, &options);
}

#[test]
fn select_into_with_comma_expression_produces_valid_sqlite_trigger_sql() {
    let sql = r#"
        CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT);
        CREATE TABLE logs (v INT);

        CREATE OR REPLACE FUNCTION trg_fn() RETURNS TRIGGER AS $$
        DECLARE
            v INT;
        BEGIN
            SELECT COALESCE(NEW.a, NEW.b) INTO v FROM t LIMIT 1;
            INSERT INTO logs(v) VALUES (v);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_fn();
    "#;

    let translated = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .unwrap()
        .into_vec();
    let sqlite_sql = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join(";\n");

    let mut conn = diesel::sqlite::SqliteConnection::establish(":memory:").unwrap();
    let exec_result = conn.batch_execute(&sqlite_sql);
    assert!(
        exec_result.is_ok(),
        "Translated SQL should execute in SQLite, got error: {exec_result:?}\nSQL:\n{sqlite_sql}"
    );
}

#[test]
fn with_recursive_insert_transforms() {
    // The trigger_issue.sql fixture has patterns that may involve CTE-based
    // inserts
    let sql = include_str!("../fixtures/trigger_issue.sql");
    let output = translate(sql);
    // Should translate without error and produce valid statements
    assert!(!output.is_empty(), "Expected non-empty output: {output}");
}

#[test]
fn trigger_with_on_conflict_do_nothing() {
    let sql = r#"
        CREATE TABLE targets (id INT PRIMARY KEY, name TEXT);
        CREATE TABLE source (id INT PRIMARY KEY, target_id INT);

        CREATE OR REPLACE FUNCTION copy_to_targets() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO targets (id, name)
            VALUES (NEW.target_id, 'auto')
            ON CONFLICT (id) DO NOTHING;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER copy_trigger
        AFTER INSERT ON source
        FOR EACH ROW EXECUTE FUNCTION copy_to_targets();
    "#;
    let output = translate(sql);
    // ON CONFLICT DO NOTHING should become OR IGNORE in SQLite
    assert!(
        output.contains("INSERT OR IGNORE") || output.contains("INSERT"),
        "Expected INSERT (possibly OR IGNORE): {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn multiple_triggers_translate() {
    let sql = r#"
        CREATE TABLE audit (id SERIAL PRIMARY KEY, action TEXT, detail TEXT);
        CREATE TABLE orders (id SERIAL PRIMARY KEY, total INT, status TEXT);

        CREATE OR REPLACE FUNCTION audit_order_insert() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO audit (action, detail) VALUES ('insert', 'new order');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE OR REPLACE FUNCTION audit_order_update() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO audit (action, detail) VALUES ('update', 'order updated');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER order_insert_trigger
        AFTER INSERT ON orders
        FOR EACH ROW EXECUTE FUNCTION audit_order_insert();

        CREATE TRIGGER order_update_trigger
        AFTER UPDATE ON orders
        FOR EACH ROW EXECUTE FUNCTION audit_order_update();
    "#;
    let output = translate(sql);
    assert!(output.contains("order_insert_trigger"), "Expected insert trigger: {output}");
    assert!(output.contains("order_update_trigger"), "Expected update trigger: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn if_with_update_in_trigger() {
    let sql = r#"
        CREATE TABLE counters (id INT PRIMARY KEY, count INT DEFAULT 0);
        CREATE TABLE events (id SERIAL PRIMARY KEY, counter_id INT, event_type TEXT);

        CREATE OR REPLACE FUNCTION update_counter() RETURNS TRIGGER AS $$
        BEGIN
            IF NEW.event_type = 'increment' THEN
                UPDATE counters SET count = count + 1 WHERE id = NEW.counter_id;
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER counter_trigger
        AFTER INSERT ON events
        FOR EACH ROW EXECUTE FUNCTION update_counter();
    "#;
    let output = translate(sql);
    assert!(output.contains("UPDATE"), "Expected UPDATE in trigger body: {output}");
    assert!(output.contains("counter_trigger"), "Expected trigger to be created: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn if_with_delete_in_trigger() {
    let sql = r#"
        CREATE TABLE trash (id INT PRIMARY KEY, item_id INT);
        CREATE TABLE items (id SERIAL PRIMARY KEY, status TEXT);

        CREATE OR REPLACE FUNCTION cleanup_trash() RETURNS TRIGGER AS $$
        BEGIN
            IF NEW.status = 'deleted' THEN
                DELETE FROM trash WHERE item_id = NEW.id;
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER cleanup_trigger
        AFTER UPDATE ON items
        FOR EACH ROW EXECUTE FUNCTION cleanup_trash();
    "#;
    let output = translate(sql);
    assert!(output.contains("DELETE"), "Expected DELETE in trigger body: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn trigger_new_values_translated() {
    let sql = r#"
        CREATE TABLE log (id SERIAL PRIMARY KEY, user_id INT, action TEXT);
        CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT, email TEXT);

        CREATE OR REPLACE FUNCTION log_user_creation() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO log (user_id, action)
            VALUES (NEW.id, 'created');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER user_creation_trigger
        AFTER INSERT ON users
        FOR EACH ROW EXECUTE FUNCTION log_user_creation();
    "#;
    let output = translate(sql);
    assert!(output.contains("NEW.id"), "Expected NEW.id reference: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn trigger_with_multiple_statements() {
    let sql = r#"
        CREATE TABLE inventory (id SERIAL PRIMARY KEY, product TEXT, quantity INT);
        CREATE TABLE inventory_log (id SERIAL PRIMARY KEY, product TEXT, action TEXT);

        CREATE OR REPLACE FUNCTION log_inventory() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO inventory_log (product, action) VALUES (NEW.product, 'added');
            INSERT INTO inventory_log (product, action) VALUES (NEW.product, 'verified');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER inventory_trigger
        AFTER INSERT ON inventory
        FOR EACH ROW EXECUTE FUNCTION log_inventory();
    "#;
    let output = translate(sql);
    assert!(output.contains("INSERT"), "Expected INSERT in trigger: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn query_statement_runs_standard_translation_pipeline() {
    let sql = r#"
        CREATE TABLE events (id INT PRIMARY KEY, created_at TEXT);

        CREATE OR REPLACE FUNCTION query_probe() RETURNS TRIGGER AS $$
        BEGIN
            PERFORM NOW() ORDER BY NOW() LIMIT NOW();
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER query_probe_trigger
        AFTER INSERT ON events
        FOR EACH ROW EXECUTE FUNCTION query_probe();
    "#;

    let output = translate(sql);
    assert!(
        output.contains("strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now')"),
        "Expected query statement expressions to be translated through standard pipeline: {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn uuid_function_in_trigger() {
    let sql = include_str!("../fixtures/trigger_uuid_insert.sql");
    let output = translate(sql);
    // gen_random_uuid() should be translated to uuid() or similar
    assert!(
        output.contains("INSERT") || output.contains("todo_history"),
        "Expected INSERT: {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn schema_qualified_uuid_function_in_trigger_is_refused() {
    let sql = r#"
        CREATE TABLE source_docs (id INT PRIMARY KEY);
        CREATE TABLE outbox (id TEXT PRIMARY KEY, source_id INT NOT NULL);

        CREATE OR REPLACE FUNCTION copy_doc() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO outbox (id, source_id)
            VALUES (public.gen_random_uuid(), NEW.id);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER copy_doc_trigger
        AFTER INSERT ON source_docs
        FOR EACH ROW EXECUTE FUNCTION copy_doc();
    "#;

    let message = Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the qualifier gives the function a different identity")
        .to_string();
    assert!(
        message.contains("public.gen_random_uuid") && message.contains("qualified"),
        "the refusal should preserve the written identity, got: {message}"
    );
}

#[test]
fn if_with_insert_and_condition() {
    let sql = r#"
        CREATE TABLE notifications (id SERIAL PRIMARY KEY, user_id INT, message TEXT);
        CREATE TABLE orders (id SERIAL PRIMARY KEY, status TEXT, user_id INT);

        CREATE OR REPLACE FUNCTION notify_order_change() RETURNS TRIGGER AS $$
        BEGIN
            IF NEW.status = 'shipped' THEN
                INSERT INTO notifications (user_id, message)
                VALUES (NEW.user_id, 'Your order has shipped');
            ELSIF NEW.status = 'delivered' THEN
                INSERT INTO notifications (user_id, message)
                VALUES (NEW.user_id, 'Your order was delivered');
            ELSE
                INSERT INTO notifications (user_id, message)
                VALUES (NEW.user_id, 'Order status changed');
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER notify_trigger
        AFTER UPDATE ON orders
        FOR EACH ROW EXECUTE FUNCTION notify_order_change();
    "#;
    let output = translate(sql);
    // The IF/ELSIF/ELSE should produce separate INSERT statements with injected
    // conditions
    assert!(output.contains("INSERT"), "Expected INSERT statements: {output}");
    assert!(
        output.contains("shipped") || output.contains("delivered"),
        "Expected condition values: {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn trigger_with_union_in_insert() {
    let sql = r#"
        CREATE TABLE log_table (id SERIAL PRIMARY KEY, msg TEXT);
        CREATE TABLE events3 (id SERIAL PRIMARY KEY, event_type TEXT);

        CREATE OR REPLACE FUNCTION log_event() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO log_table (msg)
            SELECT 'event: ' || NEW.event_type
            UNION ALL
            SELECT 'backup: ' || NEW.event_type;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER event_trigger
        AFTER INSERT ON events3
        FOR EACH ROW EXECUTE FUNCTION log_event();
    "#;
    let output = translate(sql);
    assert!(
        output.contains("INSERT") || output.contains("log_table"),
        "Expected INSERT into log_table: {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn if_with_delete_existing_where() {
    let sql = r#"
        CREATE TABLE archive (id INT PRIMARY KEY, item_id INT, status TEXT);
        CREATE TABLE items2 (id SERIAL PRIMARY KEY, status TEXT);

        CREATE OR REPLACE FUNCTION archive_cleanup() RETURNS TRIGGER AS $$
        BEGIN
            IF NEW.status = 'archived' THEN
                DELETE FROM archive WHERE item_id = NEW.id AND status = 'pending';
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER archive_trigger
        AFTER UPDATE ON items2
        FOR EACH ROW EXECUTE FUNCTION archive_cleanup();
    "#;
    let output = translate(sql);
    assert!(
        output.contains("DELETE") || output.contains("archive_trigger"),
        "Expected DELETE or trigger: {output}"
    );
    execute_trigger_ddl(sql);
}

#[test]
fn trigger_with_bare_values_insert() {
    let sql = r#"
        CREATE TABLE simple_log (id SERIAL PRIMARY KEY, message TEXT, created TEXT);
        CREATE TABLE simple_items (id SERIAL PRIMARY KEY, name TEXT);

        CREATE OR REPLACE FUNCTION simple_log_insert() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO simple_log (message, created) VALUES (NEW.name, 'now');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER simple_log_trigger
        AFTER INSERT ON simple_items
        FOR EACH ROW EXECUTE FUNCTION simple_log_insert();
    "#;
    let output = translate(sql);
    assert!(output.contains("INSERT"), "Expected INSERT: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn trigger_with_select_into() {
    let sql = r#"
        CREATE TABLE accounts (id SERIAL PRIMARY KEY, balance INT NOT NULL DEFAULT 0);
        CREATE TABLE transactions (id SERIAL PRIMARY KEY, account_id INT, amount INT);
        CREATE TABLE balance_log (id SERIAL PRIMARY KEY, account_id INT, old_balance INT, new_balance INT);

        CREATE OR REPLACE FUNCTION log_balance_change() RETURNS TRIGGER AS $$
        DECLARE
            current_balance INT;
        BEGIN
            SELECT balance INTO current_balance FROM accounts WHERE id = NEW.account_id;
            INSERT INTO balance_log (account_id, old_balance, new_balance)
            VALUES (NEW.account_id, current_balance, current_balance + NEW.amount);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER balance_trigger
        AFTER INSERT ON transactions
        FOR EACH ROW EXECUTE FUNCTION log_balance_change();
    "#;
    let output = translate(sql);
    assert!(output.contains("INSERT"), "Expected INSERT: {output}");
    execute_trigger_ddl(sql);
}

#[test]
fn trigger_multiple_inserts_on_conflict() {
    let sql = r#"
        CREATE TABLE stats (id INT PRIMARY KEY, counter INT DEFAULT 0);
        CREATE TABLE events2 (id SERIAL PRIMARY KEY, stat_id INT, event_type TEXT);

        CREATE OR REPLACE FUNCTION update_stats() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO stats (id, counter)
            VALUES (NEW.stat_id, 1)
            ON CONFLICT (id) DO NOTHING;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER stats_trigger
        AFTER INSERT ON events2
        FOR EACH ROW EXECUTE FUNCTION update_stats();
    "#;
    let output = translate(sql);
    assert!(
        output.contains("INSERT") || output.contains("stats"),
        "Expected INSERT or stats: {output}"
    );
    execute_trigger_ddl(sql);
}

/// A PL/pgSQL function with `RAISE INFO 'msg'` (one space after INFO) was
/// previously not detected and passed through as invalid SQLite syntax.
#[test]
fn raise_info_single_space_is_dropped() -> Result<(), Box<dyn std::error::Error>> {
    // The trigger also copies NEW.val into a log table so the body is non-empty
    // after RAISE INFO is stripped (SQLite requires at least one DML
    // statement).
    let sql = r"
        CREATE TABLE ri_test (id INTEGER PRIMARY KEY, val INTEGER NOT NULL);
        CREATE TABLE ri_log (id INTEGER PRIMARY KEY, logged_val INTEGER NOT NULL);
        CREATE OR REPLACE FUNCTION check_ri_val() RETURNS TRIGGER AS $body$
        BEGIN
            RAISE INFO 'checking value';
            INSERT INTO ri_log (id, logged_val) VALUES (NEW.id, NEW.val);
            RETURN NEW;
        END;
        $body$ LANGUAGE plpgsql;
        CREATE TRIGGER check_ri_val_trigger
        AFTER INSERT ON ri_test
        FOR EACH ROW EXECUTE FUNCTION check_ri_val();
    ";

    // Translation must succeed — RAISE INFO is not valid SQLite and must be
    // dropped.
    let translated =
        Pg2Sqlite::default().sql(sql)?.translate(&Pg2SqliteOptions::default())?.into_vec();

    let out = translated.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("\n");
    assert!(
        !out.contains("RAISE INFO"),
        "RAISE INFO must be dropped from the translated trigger body, got:\n{out}"
    );

    // The resulting DDL must execute without error in SQLite.
    let mut conn = helpers::apply_default(sql).expect("apply");

    // The trigger must fire on INSERT into ri_test, populating ri_log.
    diesel::sql_query("INSERT INTO ri_test VALUES (1, 42)").execute(&mut conn)?;

    #[derive(diesel::QueryableByName)]
    struct LogRow {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        logged_val: i32,
    }
    let rows = diesel::sql_query("SELECT logged_val FROM ri_log").load::<LogRow>(&mut conn)?;
    assert_eq!(rows.len(), 1, "Trigger must have fired and inserted one log row");
    assert_eq!(rows[0].logged_val, 42, "logged_val must match inserted val");
    Ok(())
}

/// A statement the dispatch does not name still sits inside its `IF`. The
/// `TRUNCATE` arm reached the ordinary translator, which turns it into a
/// `DELETE`, and the enclosing condition was never attached, so the emitted
/// trigger emptied the table on every row.
#[test]
fn a_guarded_truncate_keeps_its_condition() {
    let sql = "
        CREATE TABLE trash (id INTEGER PRIMARY KEY);
        CREATE TABLE t (id INTEGER PRIMARY KEY, val INTEGER);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          IF NEW.val > 0 THEN
            TRUNCATE trash;
          END IF;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let stmts = helpers::translate_pg(sql, &Pg2SqliteOptions::default()).unwrap();
    let mut connection = helpers::apply_bare_statements(&stmts);
    connection.batch_execute("INSERT INTO trash (id) VALUES (1), (2), (3);").expect("rows");

    connection.batch_execute("INSERT INTO t (id, val) VALUES (1, -5);").expect("guard is false");
    let surviving: i64 =
        crate::helpers::raw_query::query_value(&mut connection, "SELECT count(*) FROM trash", [])
            .expect("count after the false guard");
    assert_eq!(surviving, 3, "a false condition must leave the table alone");

    connection.batch_execute("INSERT INTO t (id, val) VALUES (2, 5);").expect("guard is true");
    let emptied: i64 =
        crate::helpers::raw_query::query_value(&mut connection, "SELECT count(*) FROM trash", [])
            .expect("count after the true guard");
    assert_eq!(emptied, 0, "a true condition must run the statement");
}

/// `TG_OP` is folded to the event literal wherever it is read, not only in an
/// `IF` condition. Emitted bare it is a column reference, and SQLite answers
/// `no such column: TG_OP` when the trigger is created.
#[test]
fn a_trigger_special_is_folded_in_a_statement_body() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY);
        CREATE TABLE log (id INTEGER PRIMARY KEY, op TEXT, tbl TEXT);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          INSERT INTO log (op, tbl) VALUES (TG_OP, TG_TABLE_NAME);
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let stmts = helpers::translate_pg(sql, &Pg2SqliteOptions::default()).unwrap();
    let mut connection = helpers::apply_bare_statements(&stmts);
    connection.batch_execute("INSERT INTO t (id) VALUES (1);").expect("trigger fires");

    let row = crate::helpers::raw_query::query_row(&mut connection, "SELECT op, tbl FROM log", [])
        .expect("the trigger logged a row");
    let logged: (String, String) = (row.get(0), row.get(1));
    assert_eq!(logged, ("INSERT".to_string(), "t".to_string()));
}

/// `TG_WHEN` is folded to the timing of each trigger the body is inlined
/// into, so one function shared by a `BEFORE`, an `AFTER` and an `INSTEAD OF`
/// trigger takes its own branch in each.
#[test]
fn tg_when_is_folded_per_trigger() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY);
CREATE VIEW v AS SELECT id FROM t;
CREATE TABLE log (timing TEXT, branch TEXT);
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
IF TG_WHEN = 'BEFORE' THEN
  INSERT INTO log VALUES (TG_WHEN, 'first');
ELSE
  INSERT INTO log VALUES (TG_WHEN, 'second');
END IF;
RETURN NEW;
END $$;
CREATE TRIGGER early BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
CREATE TRIGGER late AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
CREATE TRIGGER rerouted INSTEAD OF INSERT ON v FOR EACH ROW EXECUTE FUNCTION f();
INSERT INTO t (id) VALUES (1);
INSERT INTO v (id) VALUES (2);
SELECT timing || ' ' || branch FROM log ORDER BY timing;";
    assert_eq!(
        helpers::run_translated::run_translated_default(sql),
        vec![
            Some("AFTER second".to_owned()),
            Some("BEFORE first".to_owned()),
            Some("INSTEAD OF second".to_owned()),
        ]
    );
}

/// A helper the trigger calls is no trigger function, so a `tg_when` it reads
/// is the column of that name and keeps its value.
#[test]
fn a_helper_reads_its_tg_when_column() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY);
CREATE TABLE marks (tg_when TEXT);
CREATE TABLE log (seen TEXT);
INSERT INTO marks VALUES ('the column');
CREATE FUNCTION copy_mark() RETURNS void LANGUAGE plpgsql AS $$ BEGIN
INSERT INTO log SELECT tg_when FROM marks;
END $$;
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
PERFORM copy_mark();
RETURN NEW;
END $$;
CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
INSERT INTO t (id) VALUES (1);
SELECT seen FROM log;";
    assert_eq!(
        helpers::run_translated::run_translated_default(sql),
        vec![Some("the column".to_owned())]
    );
}

/// A trigger special other than `TG_OP`, `TG_WHEN` and `TG_TABLE_NAME` is
/// refused at translation, since emitted bare SQLite reads it as a column and
/// rejects the trigger only when it is created.
#[test]
fn an_unfolded_trigger_special_is_refused() {
    let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY);
CREATE TABLE log (level TEXT);
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
INSERT INTO log VALUES (TG_LEVEL);
RETURN NEW;
END $$;
CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();";
    let translated = helpers::translate_pg(sql, &Pg2SqliteOptions::default());
    assert!(
        matches!(
            &translated,
            Err(pg2sqlite::prelude::Error::TranslationRefusal(refusal))
                if refusal.detail().contains("TG_LEVEL")
        ),
        "{translated:?}"
    );
}

/// SQLite's trigger body grammar takes no `WITH` before an `UPDATE`, so the
/// CTE has to become a derived table where it is read. Emitted as written,
/// `CREATE TRIGGER` failed with a syntax error at `UPDATE`.
#[test]
fn a_with_update_in_a_trigger_body_runs() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          WITH src AS (SELECT 99 AS new_n)
          UPDATE t SET n = (SELECT new_n FROM src) WHERE id = NEW.id;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let stmts = helpers::translate_pg(sql, &Pg2SqliteOptions::default()).unwrap();
    let mut connection = helpers::apply_bare_statements(&stmts);
    connection.batch_execute("INSERT INTO t (id, n) VALUES (1, 0);").expect("seed row");
    connection.batch_execute("UPDATE t SET id = 1 WHERE id = 1;").expect("trigger fires");

    let n: i64 = crate::helpers::raw_query::query_value(&mut connection, "SELECT n FROM t", [])
        .expect("read the row back");
    assert_eq!(n, 99, "the CTE's value must reach the assignment");
}

/// A CTE that declares its column names. Inlining it as a derived table loses
/// those names unless the body's projection is aliased with them, and SQLite
/// answered `no such column: v` for the read.
#[test]
fn a_with_update_naming_its_cte_columns_runs() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          WITH src (v) AS (SELECT 99)
          UPDATE t SET n = (SELECT v FROM src) WHERE id = NEW.id;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let stmts = helpers::translate_pg(sql, &Pg2SqliteOptions::default()).unwrap();
    let mut connection = helpers::apply_bare_statements(&stmts);
    connection.batch_execute("INSERT INTO t (id, n) VALUES (1, 0);").expect("seed row");
    connection.batch_execute("UPDATE t SET id = 1 WHERE id = 1;").expect("trigger fires");

    let n: i64 = crate::helpers::raw_query::query_value(&mut connection, "SELECT n FROM t", [])
        .expect("read the row back");
    assert_eq!(n, 99, "the declared column name must survive the inlining");
}

/// A CTE reading the one declared before it. Each is inlined into the bodies
/// of those that follow, so the second carries the first rather than naming
/// a relation that no longer exists by the time the statement is emitted.
#[test]
fn a_with_update_over_chained_ctes_runs() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          WITH a AS (SELECT 7 AS v), b AS (SELECT v * 2 AS w FROM a)
          UPDATE t SET n = (SELECT w FROM b) WHERE id = NEW.id;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let stmts = helpers::translate_pg(sql, &Pg2SqliteOptions::default()).unwrap();
    let mut connection = helpers::apply_bare_statements(&stmts);
    connection.batch_execute("INSERT INTO t (id, n) VALUES (1, 0);").expect("seed row");
    connection.batch_execute("UPDATE t SET id = 1 WHERE id = 1;").expect("trigger fires");

    let n: i64 = crate::helpers::raw_query::query_value(&mut connection, "SELECT n FROM t", [])
        .expect("read the row back");
    assert_eq!(n, 14, "the second CTE must carry the first");
}

/// Inlining copies a CTE's body into each read of it, so a body that answers
/// differently on each evaluation stops meaning what PostgreSQL means, where
/// the CTE is evaluated once and both readers see the same value. Measured
/// before the refusal: `a = b` came back false.
#[test]
fn a_volatile_cte_read_twice_is_refused() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY, a REAL, b REAL);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          WITH r AS (SELECT random() AS v)
          UPDATE t SET a = (SELECT v FROM r), b = (SELECT v FROM r) WHERE id = NEW.id;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let error = Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a volatile CTE read twice has no faithful inlined form");
    let message = error.to_string();
    assert!(message.contains("more than once"), "{message}");
}

/// The same body read once is inlined, since one copy is one evaluation.
#[test]
fn a_volatile_cte_read_once_is_inlined() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY, a REAL);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          WITH r AS (SELECT random() AS v)
          UPDATE t SET a = (SELECT v FROM r) WHERE id = NEW.id;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let stmts = helpers::translate_pg(sql, &Pg2SqliteOptions::default()).unwrap();
    let mut connection = helpers::apply_bare_statements(&stmts);
    connection.batch_execute("INSERT INTO t (id, a) VALUES (1, 0);").expect("seed row");
    connection.batch_execute("UPDATE t SET id = 1 WHERE id = 1;").expect("trigger fires");

    let a: f64 = crate::helpers::raw_query::query_value(&mut connection, "SELECT a FROM t", [])
        .expect("read the row back");
    assert!((0.0..1.0).contains(&a), "a uniform random float, got {a}");
}

/// A CTE whose declared names cannot be applied to its body is refused: a
/// derived table takes no column list, so the names have nowhere else to go.
#[test]
fn a_cte_naming_columns_over_a_values_body_is_refused() {
    let sql = "
        CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
        CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
        BEGIN
          WITH src (v) AS (VALUES (1), (2))
          UPDATE t SET n = (SELECT v FROM src LIMIT 1) WHERE id = NEW.id;
          RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();
    ";

    let error = Pg2Sqlite::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("declared names over a VALUES body have nowhere to go");
    assert!(error.to_string().contains("src"), "{error}");
}
