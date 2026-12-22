//! Tests for PL/pgSQL translation in
//! `src/impls/translator_impls/plpgsql/translator.rs`.
//!
//! Covers: IF with ELSIF, IF with ELSE, SET statement (variable binding),
//! UUID function translation, WITH RECURSIVE ... INSERT, WITH RECURSIVE ...
//! DELETE, SetOperation in query body, inject_condition_into_statement
//! (UPDATE/DELETE).

use diesel::{RunQueryDsl, connection::SimpleConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

fn execute_trigger_ddl_with_opts(sql: &str, options: &Pg2SqliteOptions) {
    helpers::execute_all(sql, options);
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
        BothCatalogs::default().sql(sql)?.translate(&Pg2SqliteOptions::default())?.into_vec();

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

#[test]
fn trigger_updates_preserve_cte_dependencies_and_column_names() {
    for &(name, body, expected) in &[
        (
            "chained dependencies",
            "WITH a AS (SELECT 7 AS v), b AS (SELECT v * 2 AS w FROM a)
             UPDATE t SET n = (SELECT w FROM b) WHERE id = NEW.id;",
            14,
        ),
        (
            "declared column names",
            "WITH src (v) AS (SELECT 99)
             UPDATE t SET n = (SELECT v FROM src) WHERE id = NEW.id;",
            99,
        ),
    ] {
        std::panic::catch_unwind(|| {
            let source = format!(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER);
                 CREATE OR REPLACE FUNCTION f() RETURNS TRIGGER AS $$
                 BEGIN
                   {body}
                   RETURN NEW;
                 END;
                 $$ LANGUAGE plpgsql;
                 CREATE TRIGGER tr AFTER UPDATE OF id ON t FOR EACH ROW EXECUTE FUNCTION f();"
            );
            let statements = helpers::translate_pg(&source, &Pg2SqliteOptions::default())
                .unwrap_or_else(|error| panic!("{name} {error}"));
            let mut connection = helpers::apply_bare_statements(&statements);
            connection.batch_execute("INSERT INTO t (id, n) VALUES (1, 0);").expect(name);
            connection.batch_execute("UPDATE t SET id = 1 WHERE id = 1;").expect(name);
            let actual: i64 =
                crate::helpers::raw_query::query_value(&mut connection, "SELECT n FROM t", [])
                    .expect(name);
            assert_eq!(actual, expected, "{name}");
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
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

    let error = BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a volatile CTE read twice has no faithful inlined form");
    let message = error.to_string();
    assert!(message.contains("more than once"), "{message}");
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

    let error = BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("declared names over a VALUES body have nowhere to go");
    assert!(error.to_string().contains("src"), "{error}");
}
