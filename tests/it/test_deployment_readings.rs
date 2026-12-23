//! What a statement reads of the session crosses as the deployment declares
//! it, and every reading a declaration does not cover is refused naming the
//! missing or disagreeing declaration.

use pg2sqlite::prelude::{
    Error, Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation,
};
use sql_traits::structs::{
    Deployment, JsonField, RowField, SessionSetting, SetPacking, SettingValue,
};
use sqlparser::ast::DataType;

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{caller, delimited, set},
};

const ROLES: &str = "CREATE ROLE web; CREATE ROLE alice; CREATE ROLE bob;";
const TABLE: &str = "CREATE TABLE t (id UUID, owner TEXT, team INTEGER, price NUMERIC(10,2)); \
                     GRANT SELECT ON t TO PUBLIC;";

/// Requests log in as `web`, act as `alice` or `bob`, and carry these settings.
fn deployment() -> Deployment {
    Deployment::new(
        "web",
        ["alice", "bob"],
        [
            caller("app.user_id", "uuid"),
            delimited("app.tags", ","),
            delimited("app.owners", "~~"),
            set("app.teams", "integer", SetPacking::Delimited(",".into())),
            set("app.prices", "numeric(10,2)", SetPacking::Delimited(",".into())),
            set("app.ids", "uuid", SetPacking::JsonArray),
            SessionSetting::value(
                "app.links",
                SettingValue::RowSet {
                    fields: vec![
                        RowField { name: "namespace_id".into(), data_type: DataType::Uuid },
                        RowField { name: "id".into(), data_type: DataType::Uuid },
                    ],
                },
            )
            .expect("a custom setting name"),
            SessionSetting::json(
                "request.jwt.claims",
                [
                    JsonField::new(["sub"], SettingValue::Caller(DataType::Uuid))
                        .expect("a non-empty path"),
                    JsonField::new(["app", "role"], SettingValue::Scalar(DataType::Text))
                        .expect("a non-empty path"),
                    JsonField::new(["admin"], SettingValue::Scalar(DataType::Boolean))
                        .expect("a non-empty path"),
                    JsonField::new(
                        ["teams"],
                        SettingValue::Set {
                            element: DataType::Integer(None),
                            packing: SetPacking::JsonArray,
                        },
                    )
                    .expect("a non-empty path"),
                    JsonField::new(
                        ["scopes"],
                        SettingValue::Set {
                            element: DataType::Text,
                            packing: SetPacking::Delimited(",".into()),
                        },
                    )
                    .expect("a non-empty path"),
                    JsonField::new(["we\"ird"], SettingValue::Scalar(DataType::Text))
                        .expect("a non-empty path"),
                    JsonField::new(
                        ["act"],
                        SettingValue::Principal {
                            kind: "installation".into(),
                            identity: DataType::Uuid,
                        },
                    )
                    .expect("a non-empty path"),
                ],
            )
            .expect("a JSON setting"),
        ],
    )
    .expect("a valid deployment")
}

fn mapped(options: Pg2SqliteOptions) -> Pg2SqliteOptions {
    [
        "app.user_id",
        "app.tags",
        "app.owners",
        "app.teams",
        "app.prices",
        "app.ids",
        "app.links",
        "request.jwt.claims",
    ]
    .into_iter()
    .fold(options, |options, setting| {
        options
            .with_session_variable(SessionVariableMapping::new(setting, setting.replace('.', "_")))
    })
}

/// Options storing UUIDs as blobs, which the table's `id` needs.
fn base() -> Pg2SqliteOptions {
    crate::helpers::case_fold_functions::with_functions(
        crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()),
    )
    .with_uuid_representation(UuidRepresentation::Blob)
}

fn options() -> Pg2SqliteOptions {
    mapped(base().with_deployment(deployment()).with_acting_role("alice"))
}

fn translate(query: &str, options: &Pg2SqliteOptions) -> Result<String, Error> {
    let translated = BothCatalogs::default()
        .sql(&format!("{ROLES}{TABLE}{query}"))
        .expect("parse")
        .translate(options)?;
    Ok(translated.into_vec().last().expect("the query is emitted").to_string())
}

fn translate_parserdb(query: &str, options: &Pg2SqliteOptions) -> Result<String, Error> {
    let translated = Pg2Sqlite::default()
        .sql(&format!("{ROLES}{TABLE}{query}"))
        .expect("parse")
        .translate(options)?;
    Ok(translated.into_vec().last().expect("the query is emitted").to_string())
}

fn refusal(query: &str, options: &Pg2SqliteOptions) -> Error {
    translate(query, options).expect_err("the reading is refused")
}

fn refusal_parserdb(query: &str, options: &Pg2SqliteOptions) -> Error {
    translate_parserdb(query, options).expect_err("the reading is refused")
}

#[test]
fn the_acting_role_without_an_acting_role_is_refused() {
    let options = mapped(base().with_deployment(deployment()));
    for keyword in ["current_user", "current_role", "user"] {
        let error = refusal(&format!("SELECT {keyword};"), &options);
        assert!(
            matches!(&error, Error::ActingRoleRequired { reading } if reading == keyword),
            "{keyword}: {error}"
        );
        assert!(error.to_string().contains("with_acting_role"), "names the option: {error}");
    }
}

#[test]
fn a_role_without_a_deployment_is_refused() {
    let error = refusal("SELECT session_user;", &base());
    assert!(
        matches!(&error, Error::DeploymentRequired { reading } if reading == "session_user"),
        "{error}"
    );
    let acting = base().with_acting_role("alice");
    let error = refusal("SELECT current_user;", &acting);
    assert!(
        matches!(&error, Error::DeploymentRequired { reading } if reading.contains("'alice'")),
        "an acting role needs the deployment declaring it: {error}"
    );
}

#[test]
fn a_setting_the_deployment_does_not_declare_is_refused() {
    let error = refusal("SELECT current_setting('app.tenant', true);", &options());
    assert!(
        matches!(&error, Error::SessionSettingNotDeclared { pattern }
            if pattern == "current_setting('app.tenant')"),
        "{error}"
    );
}

/// SQLite runs every transaction serializable, so the isolation level a
/// statement reads is that one, with or without a deployment.
#[test]
fn transaction_isolation_reads_serializable() {
    for options in [options(), base()] {
        let translated = translate(
            "SELECT current_setting('transaction_isolation'), \
             pg_catalog.current_setting('Transaction_Isolation', true), \
             current_setting('transaction_isolation')::text;",
            &options,
        )
        .expect("translates");
        assert_eq!(
            translated,
            "SELECT 'serializable', 'serializable', CAST('serializable' AS TEXT)"
        );
    }
}

#[test]
fn a_server_setting_without_a_faithful_answer_is_refused() {
    for options in [options(), base()] {
        let error = refusal("SELECT current_setting('work_mem');", &options);
        assert!(
            matches!(&error, Error::TranslationRefusal(_))
                && error.to_string().contains("current_setting('work_mem')"),
            "{error}"
        );
    }
}

/// A request acting as its login role need not run `SET ROLE`, and then
/// PostgreSQL answers `none`.
#[test]
fn the_selected_role_of_an_acting_login_role_is_refused() {
    let options = base()
        .with_deployment(Deployment::new("web", ["web"], []).expect("a valid deployment"))
        .with_acting_role("web");
    let error = refusal("SELECT current_setting('role');", &options);
    assert!(
        matches!(&error, Error::TranslationRefusal(_))
            && error.to_string().contains("current_setting('role')")
            && error.to_string().contains("login role"),
        "{error}"
    );
}

#[test]
fn a_helper_setting_the_role_and_reading_the_selected_role_is_refused() {
    let error = refusal(
        "CREATE FUNCTION pinned() RETURNS TEXT LANGUAGE sql STABLE SET role = 'bob' \
           AS $$ SELECT current_setting('role') $$; \
         SELECT owner FROM t WHERE owner = pinned();",
        &options(),
    );
    assert!(error.to_string().contains("sets role"), "{error}");
}

/// A schema whose `wrapped()`, owned by `bob`, passes the selected role to a
/// helper only `bob` may call, whose body is `body`.
fn wrapped(body: &str) -> String {
    wrapped_over("current_setting('role')", body)
}

/// [`wrapped`] where the definer passes `argument` to `kind`.
fn wrapped_over(argument: &str, body: &str) -> String {
    format!(
        "CREATE FUNCTION locked() RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT TRUE $$; \
         REVOKE EXECUTE ON FUNCTION locked() FROM PUBLIC; \
         CREATE FUNCTION kind(caller_kind TEXT) RETURNS BOOLEAN LANGUAGE sql STABLE \
           AS $$ {body} $$; \
         REVOKE EXECUTE ON FUNCTION kind(TEXT) FROM PUBLIC; \
         GRANT EXECUTE ON FUNCTION kind(TEXT) TO bob; \
         CREATE FUNCTION wrapped() RETURNS BOOLEAN LANGUAGE sql STABLE SECURITY DEFINER \
           AS $$ SELECT public.kind({argument}) $$; \
         ALTER FUNCTION wrapped() OWNER TO bob; \
         SELECT owner FROM t WHERE wrapped();"
    )
}

#[test]
fn decided_conditions_preserve_errors_and_result_types() {
    enum Expected {
        Translates,
        Query(&'static str),
        Refusal(&'static str),
    }
    for (name, body, expected) in &[
        (
            "unreachable reading",
            wrapped("SELECT caller_kind = 'bob' AND current_setting('work_mem') = '4MB'"),
            Expected::Translates,
        ),
        (
            "restricted setting",
            wrapped("SELECT caller_kind = 'bob' AND current_setting('data_directory') = '/x'"),
            Expected::Refusal("data_directory"),
        ),
        (
            "nonraising operand",
            wrapped("SELECT current_setting('work_mem') = '4MB' AND caller_kind = 'bob'"),
            Expected::Query("SELECT owner FROM t WHERE false"),
        ),
        (
            "decided case",
            wrapped(
                "SELECT CASE caller_kind = 'bob' WHEN TRUE THEN (current_setting('work_mem') = '4MB') ELSE TRUE END",
            ),
            Expected::Translates,
        ),
        (
            "result type",
            wrapped(
                "SELECT CASE WHEN caller_kind = 'bob' THEN current_setting('work_mem')::numeric(10,2) ELSE 1 END / 2 > 0",
            ),
            Expected::Refusal("work_mem"),
        ),
        (
            "request setting",
            guarded("current_setting('app.user_id', true) = 'x'"),
            Expected::Refusal("work_mem"),
        ),
        (
            "raising operand",
            wrapped("SELECT current_setting('app.missing') = 'a' AND caller_kind = 'bob'"),
            Expected::Refusal("app.missing"),
        ),
        (
            "literal decision",
            wrapped_over(
                "'alice'",
                "SELECT current_setting('app.missing') = 'a' AND caller_kind = 'bob'",
            ),
            Expected::Query("SELECT owner FROM t WHERE false"),
        ),
    ] {
        let translated = translate_parserdb(body, &options());
        match expected {
            Expected::Translates => {
                translated.unwrap_or_else(|error| panic!("{name} {error}"));
            }
            Expected::Query(expected) => {
                assert_eq!(
                    translated.unwrap_or_else(|error| panic!("{name} {error}")),
                    *expected,
                    "{name}"
                );
            }
            Expected::Refusal(expected) => {
                let error = translated.expect_err(name);
                assert!(error.to_string().contains(expected), "{name} {error}");
            }
        }
    }
}

#[test]
fn eliminated_branches_preserve_function_and_relation_permissions() {
    for (name, fixture, expected) in &[
        (
            "execute",
            wrapped("SELECT CASE WHEN caller_kind = 'bob' THEN public.locked() ELSE TRUE END"),
            "lacks EXECUTE",
        ),
        (
            "relation",
            format!(
                "CREATE TABLE hidden(x TEXT); {}",
                wrapped("SELECT caller_kind = 'alice' OR EXISTS (SELECT 1 FROM public.hidden)")
            ),
            "hidden",
        ),
    ] {
        let error = translate_parserdb(fixture, &options()).expect_err(name);
        assert!(error.to_string().contains(expected), "{name} {error}");
    }
}

/// The `work_mem` reading the translation refuses, guarded by `condition`.
fn guarded(condition: &str) -> String {
    wrapped(&format!(
        "SELECT CASE WHEN {condition} THEN current_setting('work_mem') = '4MB' ELSE TRUE END"
    ))
}

/// The `work_mem` reading the translation refuses, read unless `condition`
/// is true.
fn unless(condition: &str) -> String {
    wrapped(&format!(
        "SELECT CASE WHEN {condition} THEN TRUE ELSE current_setting('work_mem') = '4MB' END"
    ))
}

#[test]
fn scalar_subquery_folding_requires_exactly_one_row() {
    for (condition, expected_success) in &[
        ("'a' = (SELECT 'a')", true),
        ("'a' = (SELECT 'a' GROUP BY GROUPING SETS ((), ()))", false),
        ("'a' = (SELECT 'a' UNION ALL SELECT 'a')", false),
        ("(SELECT unnest(ARRAY['a', 'b']) IS NULL IS NOT NULL)", false),
        ("'a' = (SELECT 'a' LIMIT 0)", false),
        ("'a' = (SELECT 'a' OFFSET 1)", false),
    ] {
        let translated = translate_parserdb(&unless(condition), &options());
        if *expected_success {
            translated.unwrap_or_else(|error| panic!("{condition} {error}"));
        } else {
            translated.expect_err(condition);
        }
    }
}

/// A `coalesce` of a condition and a boolean answers a boolean, which the
/// boolean `wrapped` returns with nothing read from text, while an untyped
/// literal beside the condition is still read as PostgreSQL reads it.
#[test]
fn a_coalesced_condition_returned_through_a_wrapper_is_not_read_from_text() {
    let translated = translate(
        &wrapped("SELECT coalesce(current_setting('app.tags', true) = 'x', FALSE)"),
        &options(),
    )
    .expect("translates");
    assert!(translated.ends_with("WHERE coalesce(app_tags() = 'x', false)"), "{translated}");
    let translated = translate(
        &wrapped("SELECT coalesce(current_setting('app.tags', true) = 'x', 'yes')"),
        &options(),
    )
    .expect("translates");
    assert!(translated.contains("'invalid input syntax for type boolean: '"), "{translated}");
}

#[test]
fn a_declared_setting_no_mapping_pairs_is_refused() {
    let options = base().with_deployment(deployment());
    let error = refusal("SELECT current_setting('app.user_id', true)::uuid;", &options);
    assert!(
        matches!(&error, Error::SessionVariableMappingNotFound { pattern }
            if pattern == "current_setting('app.user_id')"),
        "{error}"
    );
}

#[test]
fn a_set_read_as_one_value_other_than_its_joined_text_is_refused() {
    for (query, packing) in [
        (
            "SELECT id FROM t WHERE team = current_setting('app.teams', true)::integer;",
            "joined by ','",
        ),
        (
            "SELECT id FROM t WHERE id = current_setting('app.ids', true)::uuid;",
            "packed as a JSON array",
        ),
        (
            "SELECT id FROM t WHERE owner = current_setting('app.ids', true);",
            "packed as a JSON array",
        ),
    ] {
        let error = refusal(query, &options());
        assert!(
            matches!(&error, Error::SessionVariableReadAsScalar { packing: refused, .. }
                if refused == packing),
            "{query}: {error}"
        );
    }
}

#[test]
fn a_set_unpacked_another_way_than_declared_is_refused() {
    let delimiter = refusal(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('app.tags', true), ';'));",
        &options(),
    );
    assert!(
        matches!(&delimiter, Error::SessionVariablePackingDisagrees { declared, written, .. }
            if declared == "joined by ','" && written == "joined by ';'"),
        "{delimiter}"
    );
    let json = refusal(
        "SELECT id FROM t WHERE id = ANY(ARRAY(SELECT jsonb_array_elements_text(current_setting('app.tags', true)::jsonb)::uuid));",
        &options(),
    );
    assert!(
        matches!(&json, Error::SessionVariablePackingDisagrees { declared, written, .. }
            if declared == "joined by ','" && written == "packed as a JSON array"),
        "{json}"
    );
    let split = refusal(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('app.ids', true), ','));",
        &options(),
    );
    assert!(
        matches!(&split, Error::SessionVariablePackingDisagrees { declared, written, .. }
            if declared == "packed as a JSON array" && written == "joined by ','"),
        "{split}"
    );
}

#[test]
fn a_set_unpacked_where_a_table_goes_reads_its_declared_rows() {
    let records = "jsonb_to_recordset(current_setting('app.links', true)::jsonb)";
    let rows = translate_parserdb(
        &format!("SELECT r.id FROM {records} AS r(namespace_id uuid, id uuid);"),
        &options(),
    )
    .expect("translates");
    assert!(rows.contains("json_each(") && rows.contains("app_links()"), "{rows}");
    for alias in ["AS r", "AS r(namespace_id, id)"] {
        let untyped = refusal_parserdb(&format!("SELECT * FROM {records} {alias};"), &options());
        assert!(untyped.to_string().contains("column definition list"), "{alias}: {untyped}");
    }
    let split = "string_to_array(current_setting('app.teams', true), ',')";
    let elements =
        translate_parserdb(&format!("SELECT e FROM unnest({split}::integer[]) AS e;"), &options())
            .expect("translates");
    assert!(elements.contains("WITH RECURSIVE") && elements.contains("app_teams()"), "{elements}");
    let mistyped =
        refusal_parserdb(&format!("SELECT e FROM unnest({split}::text[]) AS e;"), &options());
    assert!(
        matches!(&mistyped, Error::SessionVariableTypeDisagrees { declared, written, .. }
            if declared == "INTEGER" && written == "TEXT"),
        "{mistyped}"
    );
    let computed = refusal_parserdb(
        "SELECT e FROM unnest(string_to_array(current_setting('app.teams', true), ',' || '')::integer[]) AS e;",
        &options(),
    );
    assert!(computed.to_string().contains("string literal"), "{computed}");
}

#[test]
fn a_set_element_read_as_another_type_than_declared_is_refused() {
    let uncast = translate(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('app.teams', true), ','));",
        &options(),
    )
    .expect("an uncast element reads as its text");
    assert!(
        uncast.contains("owner IN (WITH RECURSIVE pg2sqlite_split")
            && uncast.contains("SELECT pg2sqlite_element FROM pg2sqlite_split")
            && !uncast.contains("CAST("),
        "{uncast}"
    );
    let other = refusal(
        "SELECT id FROM t WHERE team = ANY(string_to_array(current_setting('app.teams', true), ',')::bigint[]);",
        &options(),
    );
    assert!(
        matches!(&other, Error::SessionVariableTypeDisagrees { declared, written, .. }
            if declared == "INTEGER" && written == "BIGINT"),
        "{other}"
    );
}

#[test]
fn a_declared_type_without_a_text_rule_is_refused() {
    let error = refusal(
        "SELECT id FROM t WHERE price = ANY(string_to_array(current_setting('app.prices', true), ',')::numeric(10,2)[]);",
        &options(),
    );
    assert!(
        matches!(&error, Error::SessionVariableTypeUnreadable { declared, .. } if declared == "NUMERIC(10,2)"),
        "{error}"
    );
}

#[test]
fn a_field_the_deployment_does_not_declare_is_refused() {
    let error = refusal_parserdb(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb ->> 'email';",
        &options(),
    );
    assert!(
        matches!(&error, Error::SessionJsonFieldNotDeclared { path, declared, .. }
            if path == "'email'" && declared == "'sub', 'app' -> 'role', 'admin', 'teams', 'scopes', 'we\"ird', 'act'"),
        "{error}"
    );
}

#[test]
fn an_uncast_field_read_answers_the_field_text() {
    let translated = translate_parserdb(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb ->> 'sub';",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.ends_with(r#"WHERE owner = pg_jsonb_text(request_jwt_claims() -> '$."sub"')"#),
        "{translated}"
    );
}

#[test]
fn an_uncast_read_of_a_type_without_a_text_rule_is_refused() {
    let deployment =
        Deployment::new("web", ["alice", "bob"], [caller("app.amount", "numeric(10,2)")])
            .expect("a valid deployment");
    let options = base()
        .with_deployment(deployment)
        .with_acting_role("alice")
        .with_session_variable(SessionVariableMapping::new("app.amount", "app_amount"));
    let error =
        refusal_parserdb("SELECT id FROM t WHERE owner = current_setting('app.amount');", &options);
    assert!(
        matches!(&error, Error::SessionVariableTypeUnreadable { declared, .. } if declared == "NUMERIC(10,2)"),
        "{error}"
    );
}

#[test]
fn a_field_read_as_another_type_than_declared_is_refused() {
    let other = refusal_parserdb(
        "SELECT id FROM t WHERE team = (current_setting('request.jwt.claims')::jsonb ->> 'sub')::int;",
        &options(),
    );
    assert!(
        matches!(&other, Error::SessionVariableTypeDisagrees { declared, written, .. }
            if declared == "UUID" && written == "INT"),
        "{other}"
    );
}

#[test]
fn a_json_setting_is_read_field_by_field() {
    let whole = refusal_parserdb(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims');",
        &options(),
    );
    assert!(whole.to_string().contains("reads the whole document"), "{whole}");
    let path = refusal_parserdb(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb #>> '{app,role}';",
        &options(),
    );
    assert!(path.to_string().contains("#>>"), "names the operator: {path}");
    let jsonb = refusal_parserdb(
        "SELECT id FROM t WHERE owner = (current_setting('request.jwt.claims')::jsonb -> 'app' -> 'role')::text;",
        &options(),
    );
    assert!(jsonb.to_string().contains("->>"), "asks for the text read: {jsonb}");
}

/// A field crosses through the registered `jsonb` text function, so a
/// translation that names none is refused with the instructions.
#[test]
fn a_field_read_without_jsonb_functions_is_refused() {
    let options = mapped(
        Pg2SqliteOptions::default()
            .with_uuid_representation(UuidRepresentation::Blob)
            .with_deployment(deployment()),
    )
    .with_acting_role("alice");
    let error = refusal_parserdb(
        "SELECT id FROM t WHERE owner = (current_setting('request.jwt.claims')::jsonb -> 'app' ->> 'role');",
        &options,
    );
    assert!(error.to_string().contains("with_jsonb_functions"), "{error}");
    assert!(error.to_string().contains("JsonbFunctions::register"), "{error}");
}

/// Coming back, the deployment says whether a request may leave the setting
/// unset and what it holds.
#[test]
fn the_reverse_reads_presence_and_type_from_the_deployment() {
    let reversed = BothCatalogs::default()
        .sql(&format!("{ROLES}{TABLE}"))
        .expect("parse")
        .reverse_sql("SELECT app_user_id(), request_jwt_claims();", &options())
        .expect("reverses")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        reversed,
        "SELECT current_setting('app.user_id', true)::UUID, \
         current_setting('request.jwt.claims')::JSONB"
    );
}

#[test]
fn a_field_read_by_anything_but_keys_is_refused() {
    for (step, named) in [
        ("(current_setting('request.jwt.claims')::jsonb ->> 'app') -> 'role'", "after ->>"),
        ("current_setting('request.jwt.claims')::jsonb ->> owner", "no key"),
        ("(current_setting('request.jwt.claims')::jsonb)[1] ->> 'role'", "[1]"),
        ("(current_setting('request.jwt.claims')::jsonb)[1:2] ->> 'role'", "[1:2]"),
    ] {
        let error =
            refusal_parserdb(&format!("SELECT id FROM t WHERE owner = {step};"), &options());
        assert!(error.to_string().contains(named), "{step}: {error}");
    }
}

#[test]
fn a_key_with_no_sqlite_path_spelling_is_refused() {
    let error = refusal_parserdb(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb ->> 'we\"ird';",
        &options(),
    );
    assert!(error.to_string().contains("double quote"), "{error}");
}

/// The reverse direction restores an `instr()` search only over a declared
/// set of text, which is the only one the forward direction emits it for.
#[test]
fn the_reverse_search_reads_a_set_of_text_only() {
    let options = options();
    let batch = BothCatalogs::default().sql(&format!("{ROLES}{TABLE}")).expect("parse");
    let search = |function: &str| {
        format!(
            "SELECT id FROM t WHERE CASE WHEN {function}() IS NOT NULL THEN {function}() <> '' \
             AND instr(owner, ',') = 0 AND instr(',' || {function}() || ',', ',' || owner || ',') \
             > 0 END"
        )
    };
    let typed = batch
        .reverse_sql(&search("app_teams"), &options)
        .expect_err("a set of integers has no search");
    assert!(
        matches!(&typed, Error::SessionVariableCastMissing { declared, .. } if declared == "INTEGER"),
        "{typed}"
    );
    let json = batch
        .reverse_sql(&search("request_jwt_claims"), &options)
        .expect_err("a document has no search");
    assert!(json.to_string().contains("reads the whole document"), "{json}");
}

/// A split, a JSON read and a set of rows over text that is no declared
/// setting's read are refused. That covers a literal split, a setting
/// compared by `NULLIF` with another string than `''`, the whole JSON
/// document, and a literal document unpacked into rows.
#[test]
fn reads_of_no_declared_setting_are_refused() {
    let json = options().with_array_representation(pg2sqlite::prelude::ArrayRepresentation::Json);
    for split in ["'1,2'", "NULLIF(current_setting('app.teams', true), 'none')"] {
        let query = format!("SELECT e FROM unnest(string_to_array({split}, ',')::integer[]) AS e;");
        let error = refusal(&query, &json).to_string();
        assert!(error.contains("string_to_array() is not available"), "{split}: {error}");
    }
    let document =
        refusal("SELECT current_setting('request.jwt.claims', true)::jsonb IS NULL;", &options())
            .to_string();
    assert!(document.contains("reads the whole document"), "{document}");
    let rows = refusal(
        "SELECT id FROM t WHERE (id, id) IN (SELECT r.namespace_id, r.id \
         FROM jsonb_to_recordset('[]'::jsonb) AS r(namespace_id uuid, id uuid));",
        &options(),
    )
    .to_string();
    assert!(rows.contains("no table-valued function"), "{rows}");
    // PostgreSQL 18 refuses a named argument to `string_to_array`, whose
    // parameters have no names.
    let named = refusal_parserdb(
        "SELECT e FROM unnest(string_to_array(string => current_setting('app.teams', true), \
         delimiter => ',')::integer[]) AS e;",
        &json,
    )
    .to_string();
    assert!(named.contains("UNNEST"), "{named}");
}
