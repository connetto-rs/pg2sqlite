//! An unrecognised function name is refused rather than emitted verbatim.
//!
//! The translator used to copy any name it did not recognise straight into the
//! output, so `pg_sleep(1)` reached SQLite and failed there with `no such
//! function`. Under D2 anything unrecognised is a hard error, and the names
//! that keep passing through are the ones SQLite can actually resolve: its own
//! built-ins, and whatever the caller has declared.

use diesel::RunQueryDsl;
use diesel_dynamic_schema::dynamic_value::{DynamicRow, NamedField};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::Deployment;

use crate::helpers::{catalogs::BothCatalogs, run_translated::TextCell};

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, n INT, s TEXT, payload JSONB);";

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, String> {
    BothCatalogs::default()
        .sql(pg)
        .map_err(|error| error.to_string())?
        .translate_to_sql(options)
        .map(pg2sqlite::script::Script::into_vec)
        .map_err(|error| error.to_string())
}

fn translate_parserdb(pg: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, String> {
    Pg2Sqlite::default()
        .sql(pg)
        .map_err(|error| error.to_string())?
        .translate_to_sql(options)
        .map(pg2sqlite::script::Script::into_vec)
        .map_err(|error| error.to_string())
}

/// Translates `SELECT <call> FROM t` and asserts SQLite resolves every name in
/// the emitted statement, which is what proves the passthrough was justified.
fn assert_sqlite_resolves(call: &str) {
    let options = crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default());
    let emitted = translate_parserdb(&format!("{TABLE} SELECT {call} FROM t;"), &options)
        .unwrap_or_else(|error| panic!("{call} should translate: {error}"));

    let mut connection = crate::helpers::establish_connection();
    for statement in &emitted {
        // The emitted SQL is the artifact under test.
        diesel::sql_query(statement)
            .execute(&mut connection)
            .map(|_| ())
            .or_else(|_| {
                diesel::sql_query(format!("EXPLAIN {statement}"))
                    .load::<DynamicRow<NamedField<TextCell>>>(&mut connection)
                    .map(|_| ())
            })
            .unwrap_or_else(|error| panic!("SQLite rejected {call}: {error}\n{statement}"));
    }
}

#[test]
fn a_postgres_only_function_is_refused() {
    let error = translate(
        &format!("{TABLE} SELECT pg_sleep(1) FROM t;"),
        &crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
    .expect_err("pg_sleep has no SQLite form and must not be emitted verbatim");
    assert!(error.contains("pg_sleep"), "the error should name the function: {error}");
}

/// Guards the refusal from swallowing the functions SQLite does have. Every one
/// of these reaches the same fallback and must keep translating. This passes
/// before the change too.
#[test]
fn sqlite_builtins_still_translate() {
    for call in [
        "abs(n)",
        "coalesce(n, 0)",
        "nullif(n, 0)",
        "ifnull(n, 0)",
        "iif(n > 0, 1, 0)",
        "length(s)",
        "ltrim(s)",
        "rtrim(s)",
        "trim(s)",
        "replace(s, 'a', 'b')",
        "instr(s, 'a')",
        "substr(s, 1, 2)",
        "hex(s)",
        "quote(s)",
        "typeof(n)",
        "unicode(s)",
        "printf('%d', n)",
        "round(n, 1)",
        "random()",
        "last_insert_rowid()",
        "changes()",
        "sqlite_version()",
        "date(s)",
        "time(s)",
        "datetime(s)",
        "julianday(s)",
        "unixepoch(s)",
        "strftime('%Y', s)",
        "json(payload)",
        "json_type(payload)",
        "json_valid(payload)",
        "json_quote(s)",
        "json_array(n)",
        "json_object('a', n)",
    ] {
        assert_sqlite_resolves(call);
    }
}

/// A host-registered function is the caller's to declare, which is the only
/// way the translator can know SQLite will resolve it.
#[test]
fn a_declared_user_defined_function_translates() {
    let options = crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_user_defined_functions(["my_udf", "another_udf"]);
    let emitted = translate_parserdb(&format!("{TABLE} SELECT my_udf(n) FROM t;"), &options)
        .expect("a declared function should translate");
    assert!(
        emitted.iter().any(|statement| statement.contains("my_udf")),
        "the declared name should reach the output: {emitted:?}"
    );

    let undeclared =
        translate_parserdb(&format!("{TABLE} SELECT not_declared(n) FROM t;"), &options)
            .expect_err("declaring one name must not admit every name");
    assert!(
        undeclared.contains("not_declared"),
        "the error should name the function: {undeclared}"
    );
}

/// The statements translating a trigger function that calls `call`, where
/// the destination registers `same_unit`, a C function the schema declares.
fn guarded_by(call: &str) -> Result<Vec<String>, String> {
    let deployment = Deployment::new("authenticator", ["app"], []).expect("a deployment");
    translate_parserdb(
        &format!(
            "CREATE ROLE authenticator LOGIN NOINHERIT;
             CREATE ROLE app;
             GRANT app TO authenticator;
             CREATE FUNCTION public.same_unit(a TEXT, b TEXT) RETURNS BOOLEAN LANGUAGE c STRICT
                 AS '$libdir/units', 'same_unit';
             CREATE TABLE samples (id INT PRIMARY KEY, unit TEXT NOT NULL);
             CREATE FUNCTION guard_sample() RETURNS TRIGGER LANGUAGE plpgsql AS $$
             BEGIN
                 IF NOT {call} THEN RAISE EXCEPTION 'units differ'; END IF;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER samples_guard BEFORE INSERT ON samples
                 FOR EACH ROW EXECUTE FUNCTION guard_sample();
             GRANT SELECT, INSERT ON samples TO app;"
        ),
        &Pg2SqliteOptions::default()
            .with_deployment(deployment)
            .with_acting_role("app")
            .with_user_defined_functions(["same_unit"]),
    )
}

#[test]
fn a_qualified_call_to_a_declared_user_defined_function_is_the_bare_call() {
    let bare = guarded_by("same_unit(NEW.unit, 'mg')").expect("the bare call translates");
    assert!(bare.iter().any(|statement| statement.contains("NOT same_unit(NEW.unit, 'mg')")));
    assert_eq!(guarded_by("public.same_unit(NEW.unit, 'mg')"), Ok(bare));
}

/// The declaration covers a function of any language in a query, and one
/// read in `FROM`, whatever schema holds it.
#[test]
fn a_qualified_call_in_a_query_reaches_the_declared_function() {
    let options = Pg2SqliteOptions::default().with_user_defined_functions(["f", "rows_of"]);
    let schema = "CREATE SCHEMA app;
         CREATE FUNCTION app.f(n INT) RETURNS INT LANGUAGE sql AS 'SELECT n + 1';
         CREATE FUNCTION app.rows_of() RETURNS TABLE (id INT) LANGUAGE sql AS 'SELECT 1';";
    for (query, expected) in [
        ("SELECT app.f(2)", "SELECT f(2)"),
        ("SELECT r.id FROM app.rows_of() AS r", "SELECT r.id FROM rows_of() AS r"),
    ] {
        let emitted = translate(&format!("{schema} {query};"), &options).expect("translates");
        assert_eq!(emitted.last().map(String::as_str), Some(expected));
    }
}

/// A name another schema's function holds is refused, since the bare call
/// would reach a function PostgreSQL never calls.
#[test]
fn a_qualified_call_the_schema_does_not_hold_stays_refused() {
    let options = Pg2SqliteOptions::default().with_user_defined_functions(["f"]);
    let schema = "CREATE SCHEMA app;
         CREATE FUNCTION public.f(n INT) RETURNS INT LANGUAGE sql AS 'SELECT n + 1';";
    for query in ["SELECT app.f(2)", "SELECT * FROM app.f(2)"] {
        let refused = translate_parserdb(&format!("{schema} {query};"), &options)
            .expect_err("no such function");
        assert!(refused.contains("app.f"), "{refused}");
    }
}
