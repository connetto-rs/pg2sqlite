//! A call to a scalar `LANGUAGE sql` function the schema declares translates
//! as the expression its body selects, and a call whose body that expression
//! cannot stand for is refused, naming the function and the reason.

use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};

use crate::helpers::{
    self,
    acting::ActingAs,
    deployment::{caller, deployment, scalar},
};

/// The accessor of connetto-schema's core and a table whose policy reads it.
const SCHEMA: &str = "
CREATE ROLE app;
CREATE ROLE authz_owner;
CREATE SCHEMA authz;
CREATE FUNCTION authz.caller_id() RETURNS UUID LANGUAGE sql STABLE SECURITY DEFINER
  SET search_path = '' AS $$ SELECT NULLIF(current_setting('app.user_id', true), '')::uuid $$;
ALTER FUNCTION authz.caller_id() OWNER TO authz_owner;
GRANT USAGE ON SCHEMA authz TO app;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO app;
CREATE TABLE notes (id UUID PRIMARY KEY, owner_id UUID NOT NULL);
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
GRANT SELECT ON notes TO app;
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_uuid_representation(UuidRepresentation::Text)
        .with_session_variable(SessionVariableMapping::new("app.user_id", "app_user_id"))
        .with_deployment(deployment(["app"], [caller("app.user_id", "uuid")]))
        .acting_as("app")
}

/// [`SCHEMA`], `extra` and a read policy keeping `predicate`.
fn script(extra: &str, predicate: &str) -> String {
    format!(
        "{SCHEMA}{extra}CREATE POLICY notes_select ON notes FOR SELECT TO app USING ({predicate});"
    )
}

fn refusal(extra: &str, predicate: &str) -> String {
    match helpers::translate_pg(&script(extra, predicate), &options()) {
        Ok(translated) => panic!("translated:\n{}", translated.join("\n")),
        Err(error) => error.to_string(),
    }
}

fn refusal_parserdb(extra: &str, predicate: &str) -> String {
    match helpers::translate_pg_parserdb(&script(extra, predicate), &options()) {
        Ok(translated) => panic!("translated:\n{}", translated.join("\n")),
        Err(error) => error.to_string(),
    }
}

/// The policy view's statement in the translation of `predicate`.
fn policy_view(extra: &str, predicate: &str) -> String {
    let translated = helpers::translate_pg(&script(extra, predicate), &options())
        .unwrap_or_else(|error| panic!("refused {predicate}: {error}"));
    translated
        .into_iter()
        .find(|statement| statement.starts_with("CREATE VIEW notes "))
        .expect("the policy view")
}

#[test]
fn an_unqualified_call_resolves_under_the_functions_search_path() {
    let view = policy_view(
        "CREATE FUNCTION authz.is_caller(owner UUID) RETURNS BOOLEAN LANGUAGE sql STABLE
           SET search_path = authz AS $$ SELECT owner = caller_id() $$;",
        "authz.is_caller(owner_id)",
    );
    assert!(view.contains("app_user_id()"), "the nested accessor expands: {view}");
}

#[test]
fn a_function_the_acting_role_may_not_execute_is_refused() {
    let error = refusal(
        "CREATE FUNCTION authz.hidden() RETURNS UUID LANGUAGE sql STABLE
           AS $$ SELECT authz.caller_id() $$;
         REVOKE EXECUTE ON FUNCTION authz.hidden() FROM PUBLIC, app;",
        "owner_id = authz.hidden()",
    );
    assert!(error.contains("authz.hidden()") && error.contains("EXECUTE"), "{error}");
}

#[test]
fn functions_calling_each_other_are_refused() {
    let error = refusal(
        "CREATE FUNCTION authz.ping() RETURNS UUID LANGUAGE sql STABLE
           AS $$ SELECT authz.caller_id() $$;
         CREATE OR REPLACE FUNCTION authz.ping() RETURNS UUID LANGUAGE sql STABLE
           AS $$ SELECT authz.ping() $$;",
        "owner_id = authz.ping()",
    );
    assert!(error.contains("authz.ping()") && error.contains("calls itself"), "{error}");
}

/// [`SCHEMA`], `extra`, open read and insert policies, and a `SECURITY
/// DEFINER` trigger owned by `authz_owner`, which holds `USAGE` on `authz`,
/// refusing a note where `condition` holds.
fn definer_trigger(extra: &str, condition: &str) -> String {
    format!(
        "{SCHEMA}GRANT USAGE ON SCHEMA authz TO authz_owner;
         {extra}GRANT INSERT ON notes TO app;
         CREATE POLICY notes_select ON notes FOR SELECT TO app USING (true);
         CREATE POLICY notes_insert ON notes FOR INSERT TO app WITH CHECK (true);
         CREATE FUNCTION stamp_owner() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
           SET search_path = '' AS $$
         BEGIN
           IF {condition} THEN
             RAISE EXCEPTION 'note % is refused', NEW.id;
           END IF;
           RETURN NEW;
         END
         $$;
         ALTER FUNCTION stamp_owner() OWNER TO authz_owner;
         CREATE TRIGGER notes_owner BEFORE INSERT ON notes
           FOR EACH ROW EXECUTE FUNCTION stamp_owner();"
    )
}

/// Asserts the policy keeping `predicate` over [`SCHEMA`] and `extra` is
/// refused, naming `function` and giving `reason`.
fn assert_refused(extra: &str, predicate: &str, function: &str, reason: &str) {
    let error = refusal(extra, predicate);
    assert!(error.contains(function) && error.contains(reason), "{predicate}: {error}");
}

fn assert_refused_parserdb(extra: &str, predicate: &str, function: &str, reason: &str) {
    let error = refusal_parserdb(extra, predicate);
    assert!(error.contains(function) && error.contains(reason), "{predicate}: {error}");
}

#[test]
fn a_name_the_search_path_finds_in_several_schemas_is_refused() {
    assert_refused(
        "CREATE SCHEMA one;
         CREATE SCHEMA two;
         GRANT USAGE ON SCHEMA one, two TO app;
         CREATE FUNCTION one.pick() RETURNS UUID LANGUAGE sql STABLE AS $$ SELECT NULL::uuid $$;
         CREATE FUNCTION two.pick(v UUID DEFAULT NULL) RETURNS UUID LANGUAGE sql STABLE
           AS $$ SELECT v $$;
         CREATE FUNCTION authz.picked() RETURNS UUID LANGUAGE sql STABLE
           SET search_path = one, two AS $$ SELECT pick() $$;",
        "owner_id = authz.picked()",
        "authz.picked()",
        "resolves to several schemas",
    );
}

/// A boolean helper testing its one parameter against the caller.
const OWNS: &str = "CREATE FUNCTION authz.owns(v UUID) RETURNS BOOLEAN LANGUAGE sql STABLE
  AS $$ SELECT v = authz.caller_id() $$;";

#[test]
fn a_left_out_argument_takes_its_declared_default() {
    let view = policy_view(
        "CREATE FUNCTION authz.or_caller(v UUID DEFAULT NULL) RETURNS UUID LANGUAGE sql STABLE
           AS $$ SELECT COALESCE(v, authz.caller_id()) $$;",
        "owner_id = authz.or_caller()",
    );
    assert!(view.contains("app_user_id()") && !view.contains("or_caller"), "{view}");
}

/// The refusal of [`definer_trigger`] over `extra` and `condition`.
fn trigger_refusal(extra: &str, condition: &str) -> String {
    match helpers::translate_pg(&definer_trigger(extra, condition), &options()) {
        Ok(translated) => panic!("translated:\n{}", translated.join("\n")),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_distinct_argument_list_is_refused() {
    let error = trigger_refusal(OWNS, "authz.owns(DISTINCT NEW.owner_id)");
    assert!(
        error.contains("authz.owns()") && error.contains("only positional arguments"),
        "{error}"
    );
}

#[test]
fn a_body_that_does_not_parse_is_refused() {
    assert_refused_parserdb(
        "CREATE FUNCTION authz.broken() RETURNS UUID LANGUAGE sql STABLE AS $$ SELECT ( $$;",
        "owner_id = authz.broken()",
        "authz.broken()",
        "does not parse",
    );
}

/// The rows of `count_query` once the schema-only translation of `sql` runs.
fn counted(sql: &str, count_query: &str) -> i64 {
    use diesel::RunQueryDsl;
    let script = helpers::translate_script(sql, &Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("refused: {error}"));
    let mut connection = helpers::applied_script(&script, None);
    diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>(&format!("({count_query})")))
        .get_result(&mut connection)
        .unwrap_or_else(|error| panic!("SQLite refuses {count_query}: {error}"))
}

#[test]
fn an_argument_named_as_the_helper_functions_own_column_reads_the_callers_row() {
    let rows = counted(
        "CREATE TABLE readings (id INT PRIMARY KEY, value INT);
CREATE TABLE limits (cap INT);
CREATE FUNCTION over_cap(v INT) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT count(*) > 0 FROM limits WHERE cap < v $$;
CREATE VIEW over_limit AS SELECT id FROM readings WHERE over_cap(value);
INSERT INTO limits VALUES (5);
INSERT INTO readings VALUES (1, 3), (2, 7);",
        "SELECT count(*) FROM over_limit",
    );
    assert_eq!(rows, 1);
}

const INSTALLATION: &str = "
CREATE FUNCTION authz.acting_installation(OUT namespace_id UUID, OUT id UUID) RETURNS RECORD
LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  namespace_id := NULLIF(current_setting('app.installation_namespace_id', true), '')::UUID;
  id := NULLIF(current_setting('app.installation_id', true), '')::UUID;
  IF (namespace_id IS NULL) <> (id IS NULL) THEN
    RAISE EXCEPTION 'incomplete installation identity' USING ERRCODE = '22023';
  END IF;
END
$$;
CREATE FUNCTION authz.acting_installation_id() RETURNS UUID
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT id FROM authz.acting_installation()
$$;
CREATE FUNCTION authz.acting_installation_namespace_id() RETURNS UUID
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
  SELECT CASE WHEN id IS NOT NULL THEN namespace_id END FROM authz.acting_installation()
$$;
GRANT USAGE ON SCHEMA authz TO authz_owner;
ALTER FUNCTION authz.acting_installation() OWNER TO authz_owner;
ALTER FUNCTION authz.acting_installation_id() OWNER TO authz_owner;
ALTER FUNCTION authz.acting_installation_namespace_id() OWNER TO authz_owner;
";

/// The translation of the read policy keeping `predicate` over [`SCHEMA`],
/// `extra` and [`INSTALLATION`], under a deployment declaring the two
/// installation settings, set together where `together` holds.
fn installation_translation(
    extra: &str,
    predicate: &str,
    together: bool,
) -> Result<String, pg2sqlite::errors::Error> {
    let settings = ["app.installation_namespace_id", "app.installation_id"];
    let mut declared = deployment(
        ["app"],
        [caller("app.user_id", "uuid"), scalar(settings[0], "uuid"), scalar(settings[1], "uuid")],
    );
    if together {
        declared =
            declared.with_settings_set_together(settings).expect("both settings are declared");
    }
    let options = options()
        .with_session_variable(SessionVariableMapping::new(settings[0], "app_namespace_id"))
        .with_session_variable(SessionVariableMapping::new(settings[1], "app_installation_id"))
        .with_deployment(declared);
    let script = script(&format!("{INSTALLATION}{extra}"), predicate);
    helpers::translate_pg(&script, &options).map(|translated| translated.join("\n"))
}

#[test]
fn an_accessor_selecting_a_validated_output_reads_its_setting() {
    for (predicate, mapping) in [
        ("owner_id = (SELECT authz.acting_installation_id())", "app_installation_id()"),
        ("(SELECT authz.acting_installation_id()) IS NULL", "app_installation_id()"),
        ("owner_id = authz.acting_installation_namespace_id()", "app_namespace_id()"),
    ] {
        let translated = installation_translation("", predicate, true)
            .unwrap_or_else(|error| panic!("refused {predicate}: {error}"));
        assert!(translated.contains(mapping), "{predicate} reads {mapping}: {translated}");
        assert!(
            !translated.contains("acting_installation"),
            "{predicate} keeps no call: {translated}"
        );
    }
}

#[test]
fn an_accessor_selecting_an_output_whose_validator_may_raise_is_refused() {
    let error = installation_translation("", "owner_id = authz.acting_installation_id()", false)
        .map_or_else(|error| error.to_string(), |translated| panic!("translated:\n{translated}"));
    assert!(
        error.contains("authz.acting_installation_id()") && error.contains("outputs are not read"),
        "{error}"
    );
}
