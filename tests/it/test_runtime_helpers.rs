//! Calls to helpers whose privileges or answers differ between the acting
//! roles, held by one script whose connections answer the role they act as.

use diesel::SqliteConnection;
use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, postgres_error};
use sql_traits::structs::Deployment;

use crate::{
    helpers::{
        acting::ActingAs,
        deployment::{deployment, scalar},
        raw_query::{execute, query_value},
    },
    test_runtime_role::{
        act_as, batch, count, deliver, hosting, options, refusal, replica, replica_with,
    },
};

/// A replica whose `tags` holds the ids 1 to 3, `helpers` declared ahead of
/// the policies binding it.
fn tags(helpers: &str) -> SqliteConnection {
    let mut connection = replica(&format!(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         {helpers}
         GRANT SELECT, INSERT, UPDATE, DELETE ON tags TO alice, bob;"
    ));
    act_as(Some("alice"));
    deliver(
        &mut connection,
        "INSERT INTO tags_rls (id, label) VALUES (1, 'a'), (2, 'b'), (3, NULL)",
    );
    connection
}

/// The ids `role` reads, or why its read fails.
fn seen(connection: &mut SqliteConnection, role: &str) -> Result<String, String> {
    act_as(Some(role));
    query_value(
        connection,
        "SELECT coalesce(group_concat(id, ','), '') FROM (SELECT id FROM tags ORDER BY id)",
        [],
    )
    .map_err(|error| error.to_string())
}

fn denied(answer: Result<String, String>, expected: &str) {
    let error = answer.expect_err(expected);
    assert!(error.contains(expected), "{error}");
}

/// `past(n)`, which `alice` alone may call.
const PAST: &str = "
CREATE FUNCTION past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT n > 1 $$;
REVOKE EXECUTE ON FUNCTION past(INT) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION past(INT) TO alice;";

#[test]
fn a_policy_calling_a_helper_fails_the_role_lacking_execute() {
    let mut connection = tags(&format!("{PAST} CREATE POLICY own ON tags USING (past(id));"));
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("2,3"));
    denied(seen(&mut connection, "bob"), "permission denied for function past");
}

#[test]
fn a_policy_calling_a_helper_leaves_the_roles_it_does_not_bind_alone() {
    let mut connection = tags(&format!(
        "{PAST} CREATE POLICY own ON tags TO alice USING (past(id));
         CREATE POLICY first ON tags TO bob USING (id = 1);"
    ));
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("2,3"));
    assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("1"));
}

/// `authz.past(n)`, in a schema `alice` alone may use.
const HIDDEN_PAST: &str = "
CREATE SCHEMA authz;
GRANT USAGE ON SCHEMA authz TO alice;
CREATE FUNCTION authz.past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT n > 1 $$;";

/// PostgreSQL finds the functions a policy names as it is created, and checks
/// no `USAGE` when a role reads through it.
#[test]
fn a_policy_calls_a_helper_in_a_schema_the_role_may_not_use() {
    let mut connection =
        tags(&format!("{HIDDEN_PAST} CREATE POLICY own ON tags USING (authz.past(id));"));
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("2,3"));
    assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("2,3"));
}

/// A body written as a string is read as it runs, with the caller's `USAGE`.
#[test]
fn a_string_body_calling_into_a_schema_one_role_may_not_use_fails_that_role() {
    for (body, bob) in [
        ("AS $$ SELECT authz.past(n) $$", Err("permission denied for schema authz")),
        ("BEGIN ATOMIC SELECT authz.past(n); END", Ok("2,3")),
    ] {
        let mut connection = tags(&format!(
            "{HIDDEN_PAST}
             CREATE FUNCTION outer_past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE {body};
             CREATE POLICY own ON tags USING (outer_past(id));"
        ));
        assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("2,3"), "{body}");
        match bob {
            Ok(rows) => assert_eq!(seen(&mut connection, "bob").as_deref(), Ok(rows), "{body}"),
            Err(message) => denied(seen(&mut connection, "bob"), message),
        }
    }
}

#[test]
fn an_unqualified_call_reaches_the_schema_the_role_may_use() {
    let mut connection = tags(
        "CREATE SCHEMA one;
         CREATE SCHEMA two;
         GRANT USAGE ON SCHEMA one TO alice;
         GRANT USAGE ON SCHEMA two TO bob;
         CREATE FUNCTION one.lowest() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT 3 $$;
         CREATE FUNCTION two.lowest() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT 2 $$;
         CREATE FUNCTION from_lowest(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE
             SET search_path = one, two AS $$ SELECT n >= lowest() $$;
         CREATE POLICY own ON tags USING (from_lowest(id));",
    );
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("3"));
    assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("2,3"));
}

#[test]
fn a_helper_deciding_on_the_role_answers_each_role() {
    let mut connection = tags(
        "CREATE FUNCTION reads_all() RETURNS BOOLEAN LANGUAGE sql STABLE
             AS $$ SELECT current_user = 'alice' $$;
         CREATE POLICY own ON tags USING (CASE WHEN reads_all() THEN true ELSE id = 1 END);",
    );
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("1,2,3"));
    assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("1"));
}

/// PostgreSQL checks the caller of a `security_invoker` view, not its owner.
#[test]
fn a_view_calling_a_helper_fails_the_role_lacking_execute_when_it_reads() {
    let mut connection = tags(&format!(
        "{PAST} CREATE POLICY every ON tags USING (true);
         CREATE VIEW later WITH (security_invoker = true) AS
             SELECT id, past(id) AS past FROM tags;
         GRANT SELECT ON later TO alice, bob;"
    ));
    let read = "SELECT count(*) FROM later WHERE past";
    act_as(Some("alice"));
    assert_eq!(query_value::<i64>(&mut connection, read, []).expect("alice may call it"), 2);
    act_as(Some("bob"));
    let error = execute(&mut connection, read, []).expect_err("bob may not").to_string();
    assert!(error.contains("permission denied for function past"), "{error}");
}

#[test]
fn a_helper_no_role_may_call_is_refused() {
    let error = batch(
        "CREATE TABLE tags (id INT PRIMARY KEY);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE FUNCTION past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT n > 1 $$;
         REVOKE EXECUTE ON FUNCTION past(INT) FROM PUBLIC;
         CREATE POLICY own ON tags USING (past(id));
         GRANT SELECT ON tags TO alice, bob;",
    )
    .translate(&options())
    .expect_err("nobody may call it")
    .to_string();
    assert!(error.contains("lacks EXECUTE"), "{error}");
}

#[test]
fn a_helper_reading_a_table_one_role_may_not_read_fails_that_role() {
    let mut connection = tags(
        "CREATE TABLE allowed (id INT PRIMARY KEY);
         GRANT SELECT ON allowed TO alice;
         CREATE FUNCTION is_allowed(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE
             AS $$ SELECT EXISTS (SELECT 1 FROM allowed WHERE id = n) $$;
         CREATE POLICY own ON tags USING (is_allowed(id));",
    );
    deliver(&mut connection, "INSERT INTO allowed (id) VALUES (2)");
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("2"));
    denied(seen(&mut connection, "bob"), "permission denied for table allowed");
}

/// The replica holds no row a definer helper reads past `bob`'s grants, so no
/// answer for him is right.
#[test]
fn a_definer_helper_reading_a_table_one_role_does_not_receive_is_refused() {
    let error = batch(
        "CREATE ROLE keeper;
         CREATE TABLE allowed (id INT PRIMARY KEY);
         ALTER TABLE allowed OWNER TO keeper;
         GRANT SELECT ON allowed TO alice;
         CREATE FUNCTION is_allowed(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE SECURITY DEFINER
             AS $$ SELECT EXISTS (SELECT 1 FROM allowed WHERE id = n) $$;
         ALTER FUNCTION is_allowed(INT) OWNER TO keeper;
         CREATE TABLE tags (id INT PRIMARY KEY);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON tags USING (is_allowed(id));
         GRANT SELECT ON tags TO alice, bob;",
    )
    .translate(&options())
    .expect_err("bob's replica holds no allowed row")
    .to_string();
    assert!(error.contains("'bob'") && error.contains("allowed"), "{error}");
}

/// `owned_ids()`, a set `alice` alone may read.
const OWNED_IDS: &str = "
CREATE ROLE keeper;
CREATE TABLE owned (id INT PRIMARY KEY, holder TEXT NOT NULL);
ALTER TABLE owned OWNER TO keeper;
GRANT SELECT ON owned TO alice, bob;
CREATE FUNCTION owned_ids() RETURNS SETOF INT LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog, pg_temp AS $$ SELECT id FROM public.owned $$;
ALTER FUNCTION owned_ids() OWNER TO keeper;
REVOKE EXECUTE ON FUNCTION owned_ids() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION owned_ids() TO alice;";

#[test]
fn a_policy_reading_a_set_helper_fails_the_role_lacking_execute() {
    for condition in [
        "id IN (SELECT owned_ids())",
        "id = ANY (ARRAY(SELECT owned_ids()))",
        "id = (SELECT owned_ids())",
        "EXISTS (SELECT 1 FROM owned_ids() AS held WHERE held = tags.id)",
    ] {
        let mut connection =
            tags(&format!("{OWNED_IDS} CREATE POLICY own ON tags USING ({condition});"));
        deliver(&mut connection, "INSERT INTO owned (id, holder) VALUES (2, 'x')");
        assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("2"), "{condition}");
        denied(seen(&mut connection, "bob"), "permission denied for function owned_ids");
    }
}

/// A set differing between the roles outside a policy is chosen where it is
/// read.
#[test]
fn a_view_reading_a_set_helper_fails_the_role_lacking_execute() {
    for reading in [
        "SELECT id FROM tags WHERE id IN (SELECT owned_ids())",
        "SELECT id FROM tags WHERE id = (SELECT owned_ids())",
        "SELECT held AS id FROM owned_ids() AS held",
    ] {
        let mut connection = tags(&format!(
            "{OWNED_IDS} CREATE POLICY every ON tags USING (true);
             CREATE VIEW held WITH (security_invoker = true) AS {reading};
             GRANT SELECT ON held TO alice, bob;"
        ));
        deliver(&mut connection, "INSERT INTO owned (id, holder) VALUES (2, 'x')");
        act_as(Some("alice"));
        let read = "SELECT max(id) FROM held";
        assert_eq!(query_value::<i64>(&mut connection, read, []).expect(reading), 2, "{reading}");
        act_as(Some("bob"));
        let error = execute(&mut connection, read, []).expect_err(reading).to_string();
        assert!(error.contains("permission denied for function owned_ids"), "{error}");
    }
}

/// `bob`'s replica holds no `allowed` row, and the branch reading it is one
/// PostgreSQL never runs for him.
#[test]
fn a_branch_the_role_rules_out_is_never_read_for_it() {
    for role in ["current_user", "current_setting('role')"] {
        let mut connection = tags(&format!(
            "CREATE ROLE keeper;
             CREATE SCHEMA authz;
             CREATE TABLE allowed (id INT PRIMARY KEY);
             GRANT SELECT ON allowed TO alice, keeper;
             CREATE FUNCTION authz.is_allowed(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE
                 SECURITY DEFINER AS $$ SELECT EXISTS (SELECT 1 FROM allowed WHERE id = n) $$;
             ALTER FUNCTION authz.is_allowed(INT) OWNER TO keeper;
             CREATE POLICY own ON tags USING (
                 CASE WHEN {role} = 'alice' THEN authz.is_allowed(id) ELSE id = 1 END);"
        ));
        deliver(&mut connection, "INSERT INTO allowed (id) VALUES (3)");
        assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("3"), "{role}");
        assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("1"), "{role}");
    }
}

/// `caller_kind()`, the role a connection acts as.
const CALLER_KIND: &str = "
CREATE FUNCTION caller_kind() RETURNS TEXT LANGUAGE sql STABLE
    AS $$ SELECT current_setting('role') $$;";

#[test]
fn a_helper_deciding_on_what_another_answers_decides_for_each_role() {
    let mut connection = tags(&format!(
        "{CALLER_KIND}
         CREATE FUNCTION allows(kind TEXT, n INT) RETURNS BOOLEAN LANGUAGE sql STABLE
             AS $$ SELECT CASE WHEN kind = 'alice' THEN true ELSE n = 1 END $$;
         CREATE POLICY own ON tags USING (allows(caller_kind(), id));"
    ));
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("1,2,3"));
    assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("1"));
}

/// Each parameter reads its own argument, a literal beside a call.
#[test]
fn a_helper_never_reads_one_argument_as_another() {
    let mut connection = tags(&format!(
        "{CALLER_KIND}
         CREATE FUNCTION is_trusted(trusted TEXT, kind TEXT) RETURNS BOOLEAN LANGUAGE sql STABLE
             AS $$ SELECT trusted = 'alice' AND kind = 'alice' $$;
         CREATE POLICY own ON tags USING (
             CASE WHEN is_trusted('alice', caller_kind()) THEN true ELSE id = 1 END);"
    ));
    assert_eq!(seen(&mut connection, "alice").as_deref(), Ok("1,2,3"));
    assert_eq!(seen(&mut connection, "bob").as_deref(), Ok("1"));
}

/// The branch stays in the script for `bob`, so what it cannot translate is
/// refused at translation, ahead of `bob` meeting it.
#[test]
fn an_untranslatable_branch_one_role_reaches_is_refused() {
    let error = batch(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON tags USING (
             CASE WHEN current_user = 'bob' THEN label ~ '(ab)+' ELSE id = 1 END);
         GRANT SELECT ON tags TO alice, bob;",
    )
    .translate(&options())
    .expect_err("bob reaches the regex")
    .to_string();
    assert!(error.contains("POSIX regex"), "{error}");
}

/// The rows `function` answers `role`, or why it fails.
fn called(connection: &mut SqliteConnection, role: &str, read: &str) -> Result<i64, String> {
    act_as(Some(role));
    query_value(connection, read, []).map_err(|error| error.to_string())
}

#[test]
fn a_client_function_one_role_may_call_fails_the_other() {
    let script = batch(
        "CREATE FUNCTION answer() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT 42 $$;
         REVOKE EXECUTE ON FUNCTION answer() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION answer() TO alice;",
    )
    .translate(&options())
    .expect("one role may call it");
    let mut connection = hosting(&script);
    let read = "SELECT answer FROM answer()";
    assert_eq!(called(&mut connection, "alice", read), Ok(42));
    let error = called(&mut connection, "bob", read).expect_err("bob may not call it");
    assert!(error.contains("permission denied for function answer"), "{error}");
}

/// Why translating `alice` calling `one.answer` and `bob` calling the
/// function `second` declares by one bare name fails, or its replica.
fn answers(second: &str) -> Result<SqliteConnection, String> {
    let deployment = Deployment::new("gateway", ["alice", "bob"], [])
        .and_then(|deployment| deployment.with_search_path("one, two"))
        .expect("a valid deployment");
    batch(&format!(
        "CREATE SCHEMA one;
         CREATE SCHEMA two;
         GRANT USAGE ON SCHEMA one TO alice;
         GRANT USAGE ON SCHEMA two TO bob;
         CREATE FUNCTION one.answer() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT 1 $$;
         {second}"
    ))
    .translate(&options().with_deployment(deployment))
    .map(|script| hosting(&script))
    .map_err(|error| error.to_string())
}

#[test]
fn two_functions_of_one_bare_name_answer_the_role_calling_each() {
    let second = "CREATE FUNCTION two.answer() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT 2 $$;";
    let mut connection = answers(second).expect("both answer alike");
    let read = "SELECT answer FROM answer()";
    assert_eq!(called(&mut connection, "alice", read), Ok(1));
    assert_eq!(called(&mut connection, "bob", read), Ok(2));
}

/// PostgreSQL looks past a schema `bob` may not use, and finds no function.
#[test]
fn a_client_function_in_a_schema_one_role_may_not_use_is_undefined_for_it() {
    let mut connection = answers("").expect("alice alone finds it");
    let read = "SELECT answer FROM answer()";
    assert_eq!(called(&mut connection, "alice", read), Ok(1));
    let error = called(&mut connection, "bob", read).expect_err("bob finds none");
    let refusal = postgres_error(&error).unwrap_or_else(|| panic!("not read: {error}"));
    assert_eq!(refusal.sqlstate(), sqlstate::pg::UNDEFINED_FUNCTION);
}

#[test]
fn two_functions_of_one_bare_name_and_other_parameters_are_refused() {
    let second =
        "CREATE FUNCTION two.answer(n TEXT) RETURNS TEXT LANGUAGE sql STABLE AS $$ SELECT n $$;";
    let error = answers(second).err().expect("the parameters differ");
    for named in ["one.answer()", "two.answer(text)", "'alice'", "'bob'"] {
        assert!(error.contains(named), "{error}");
    }
}

/// Under one acting role, a policy checks no `USAGE` either.
#[test]
fn one_acting_role_calls_a_policy_helper_in_a_schema_it_may_not_use() {
    batch(&format!(
        "{HIDDEN_PAST}
         CREATE TABLE tags (id INT PRIMARY KEY);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON tags USING (authz.past(id));
         GRANT SELECT ON tags TO bob;"
    ))
    .translate(
        &Pg2SqliteOptions::default()
            .with_deployment(
                Deployment::new("gateway", ["alice", "bob"], []).expect("a valid deployment"),
            )
            .with_rls_audit_table_name("rls_audit")
            .acting_as("bob"),
    )
    .expect("PostgreSQL answers bob");
}

/// `writer` holds no `USAGE` on `hidden`, which the set it excludes reads as
/// `keeper`, the owner of `authz.blocking()`.
#[test]
fn a_definer_helper_excludes_a_set_read_as_its_own_owner() {
    for body in [
        "SELECT t.id FROM public.templates t
         WHERE t.organization NOT IN (SELECT * FROM authz.blocking())",
        "WITH RECURSIVE reached (id) AS (
             SELECT t.id FROM public.templates t
             WHERE t.organization NOT IN (SELECT * FROM authz.blocking())
             UNION
             SELECT t.id FROM public.templates t JOIN reached ON reached.id = t.parent
             WHERE t.organization NOT IN (SELECT * FROM authz.blocking())
         ) SELECT reached.id FROM reached",
    ] {
        let mut connection = replica_with(
            &format!(
                "CREATE ROLE writer BYPASSRLS; CREATE ROLE keeper BYPASSRLS;
                 CREATE SCHEMA authz; CREATE SCHEMA hidden;
                 GRANT USAGE ON SCHEMA authz TO writer, bob;
                 GRANT USAGE ON SCHEMA hidden TO keeper;
                 CREATE TABLE blocks (id INT PRIMARY KEY, organization INT NOT NULL);
                 CREATE TABLE templates (id INT PRIMARY KEY, organization INT NOT NULL,
                     parent INT REFERENCES templates (id));
                 GRANT SELECT ON blocks, templates TO keeper, writer, bob;
                 CREATE FUNCTION hidden.blocking(kind TEXT) RETURNS TABLE (id INT)
                     LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
                     AS $$ SELECT b.organization FROM public.blocks b WHERE kind = 'user' $$;
                 ALTER FUNCTION hidden.blocking(TEXT) OWNER TO keeper;
                 CREATE FUNCTION authz.blocking() RETURNS TABLE (id INT)
                     LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
                     AS $$ SELECT * FROM hidden.blocking('user') $$;
                 ALTER FUNCTION authz.blocking() OWNER TO keeper;
                 CREATE FUNCTION readable() RETURNS SETOF INT
                     LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
                     AS $$ {body} $$;
                 ALTER FUNCTION readable() OWNER TO writer;
                 ALTER TABLE templates ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY own ON templates FOR SELECT USING (id IN (SELECT readable()));"
            ),
            &Pg2SqliteOptions::default()
                .with_deployment(
                    Deployment::new("gateway", ["bob"], []).expect("a valid deployment"),
                )
                .with_rls_audit_table_name("rls_audit")
                .with_rls_exemption_function("write_is_exempt")
                .acting_as("bob"),
        );
        deliver(&mut connection, "INSERT INTO blocks (id, organization) VALUES (1, 20)");
        deliver(
            &mut connection,
            "INSERT INTO templates_rls (id, organization, parent) VALUES (1, 10, NULL), (2, 20, 1)",
        );
        assert_eq!(count(&mut connection, "SELECT sum(id) FROM templates"), 1, "{body}");
    }
}

/// A trigger body runs as its caller, and no form of it calls the helper for
/// `alice` while failing `bob`.
#[test]
fn a_trigger_body_performing_a_helper_one_role_lacks_is_refused() {
    let error = refusal(
        "CREATE TABLE marks (id INT PRIMARY KEY);
         CREATE TABLE seen (id INT PRIMARY KEY);
         GRANT SELECT, INSERT ON marks, seen TO alice, bob;
         CREATE FUNCTION mark(wanted INT) RETURNS void LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO seen (id) VALUES (wanted); END $$;
         REVOKE EXECUTE ON FUNCTION mark(INT) FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION mark(INT) TO alice;
         CREATE FUNCTION marked() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM mark(NEW.id); RETURN NEW; END $$;
         CREATE TRIGGER marks_marked AFTER INSERT ON marks
         FOR EACH ROW EXECUTE FUNCTION marked();",
        &options(),
    );
    assert!(error.contains("'bob' gets: permission denied for function mark"), "{error}");
}

/// PostgreSQL finds the function a view names when the view is created, and
/// the one a statement names when the statement runs.
#[test]
fn a_statement_needs_usage_for_a_call_a_view_makes_without_it() {
    let schema = "CREATE SCHEMA authz;
         CREATE FUNCTION authz.lowest() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT 2 $$;
         CREATE VIEW lowest AS SELECT authz.lowest() AS id;
         GRANT SELECT ON lowest TO alice, bob;";
    batch(schema).translate(&options()).expect("the view translates");
    let error = refusal(&format!("{schema} SELECT authz.lowest();"), &options());
    assert!(error.contains("called by alice, which lacks USAGE on its schema"), "{error}");
}

/// PostgreSQL may keep the value of the `IMMUTABLE` call while the setting
/// changes, however deep the read, and answers the same calls outside it.
#[test]
fn a_session_read_two_calls_below_an_immutable_function_is_refused() {
    let helpers = "
        CREATE FUNCTION floor_text() RETURNS TEXT LANGUAGE sql STABLE
            AS $$ SELECT current_setting('app.floor', true) $$;
        CREATE FUNCTION open() RETURNS BOOLEAN LANGUAGE sql STABLE
            AS $$ SELECT floor_text() IS NULL $$;
        CREATE TABLE notes (id INT PRIMARY KEY);
        ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
        GRANT SELECT ON notes TO alice, bob;
        CREATE POLICY own ON notes USING (open());";
    let options = options()
        .with_deployment(deployment(["alice", "bob"], [scalar("app.floor", "text")]))
        .with_session_variable(SessionVariableMapping::new("app.floor", "app_floor"));
    batch(helpers).translate(&options).expect("the stable calls translate");
    let error = refusal(
        &format!(
            "{helpers}
             CREATE FUNCTION stays_open() RETURNS BOOLEAN LANGUAGE sql IMMUTABLE
                 AS $$ SELECT open() $$;
             CREATE POLICY pinned ON notes USING (stays_open());"
        ),
        &options,
    );
    assert!(error.contains("stays_open") && error.contains("IMMUTABLE"), "{error}");
}
