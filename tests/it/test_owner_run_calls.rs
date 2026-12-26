//! Calls in a definer trigger body, which runs as the trigger function's
//! owner, judged by that owner's privileges.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Error, Pg2SqliteOptions, postgres_error};
use sqlstate::pg;

use crate::helpers::{
    acting::ActingAs,
    catalogs::BothCatalogs,
    deployment::{UTC_REQUEST_ROLE, deployment},
};

/// The schema with `helpers` declared and an `AFTER INSERT` trigger on `t`
/// whose `SECURITY DEFINER` function, owned by `trigger_owner`, runs `body`.
fn source(helpers: &str, body: &str) -> String {
    format!(
        "{UTC_REQUEST_ROLE}
         CREATE ROLE trigger_owner NOLOGIN;
         CREATE TABLE t (id INTEGER PRIMARY KEY, val INTEGER);
         GRANT SELECT, INSERT ON t TO app;
         {helpers}
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN {body} RETURN NULL; END $$;
         ALTER FUNCTION f() OWNER TO trigger_owner;
         CREATE TRIGGER go AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
    )
}

/// The translation for `app`.
fn translated(helpers: &str, body: &str) -> Result<Vec<String>, Error> {
    let options = Pg2SqliteOptions::default().with_deployment(deployment([], [])).acting_as("app");
    Ok(BothCatalogs::default().sql(&source(helpers, body))?.translate_to_sql(&options)?.into_vec())
}

/// The SQLSTATE and message the replica refuses `app`'s insert into `t` with.
fn insert_refusal(helpers: &str, body: &str) -> (sqlstate::SqlState, String) {
    let statements = translated(helpers, body).expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    for statement in &statements {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let error = diesel::sql_query("INSERT INTO t VALUES (1, 2)")
        .execute(&mut connection)
        .expect_err("the trigger body raises")
        .to_string();
    let refusal = postgres_error(&error).unwrap_or_else(|| panic!("{error} is no replica refusal"));
    (refusal.sqlstate(), refusal.message().to_owned())
}

/// A `LANGUAGE sql` function the owner may call runs as the owner, so a call
/// in its body the owner may not make raises at the step calling it.
#[test]
fn a_call_inside_a_sql_function_the_owner_may_not_make_raises() {
    let helpers = "CREATE SCHEMA authz;
         GRANT USAGE ON SCHEMA authz TO app, trigger_owner;
         CREATE FUNCTION authz.user_id() RETURNS INTEGER LANGUAGE sql STABLE AS $$ SELECT 1 $$;
         REVOKE EXECUTE ON FUNCTION authz.user_id() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION authz.user_id() TO app;
         CREATE FUNCTION caller_id() RETURNS INTEGER LANGUAGE sql STABLE
             AS $$ SELECT authz.user_id() $$;";
    assert_eq!(
        insert_refusal(helpers, "PERFORM caller_id();"),
        (pg::INSUFFICIENT_PRIVILEGE, "permission denied for function user_id".to_owned())
    );
}

/// PostgreSQL does not look an unqualified name up in a schema the owner
/// lacks `USAGE` on, so the call is left to the translation, which refuses it,
/// rather than rewritten into PostgreSQL's refusal of `USAGE`.
#[test]
fn an_unqualified_call_into_a_schema_the_owner_may_not_use_is_not_rewritten() {
    let helpers = "REVOKE USAGE ON SCHEMA public FROM PUBLIC;
         GRANT USAGE ON SCHEMA public TO app;
         CREATE FUNCTION public.check_val(n INTEGER) RETURNS INTEGER LANGUAGE sql
             AS $$ SELECT n $$;";
    let message = translated(helpers, "PERFORM check_val(NEW.val);")
        .expect_err("the translation refuses the call")
        .to_string();
    assert!(message.contains("trigger_owner, which lacks USAGE"), "{message}");
}

/// Dynamic SQL is not read for calls, so a trigger body building its command
/// keeps the translation's refusal of `EXECUTE`.
#[test]
fn dynamic_sql_keeps_its_refusal() {
    let helpers = "CREATE SCHEMA authz;
         GRANT USAGE ON SCHEMA authz TO app, trigger_owner;
         CREATE FUNCTION authz.user_id() RETURNS INTEGER LANGUAGE sql STABLE AS $$ SELECT 1 $$;
         REVOKE EXECUTE ON FUNCTION authz.user_id() FROM PUBLIC;";
    let message = translated(helpers, "EXECUTE format('SELECT %s', authz.user_id());")
        .expect_err("a built command cannot be translated")
        .to_string();
    assert!(message.contains("EXECUTE of a built command"), "{message}");
}
