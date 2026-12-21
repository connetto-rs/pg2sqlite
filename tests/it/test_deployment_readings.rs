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

use crate::helpers::deployment::{caller, delimited, set};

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
    let translated = Pg2Sqlite::default()
        .sql(&format!("{ROLES}{TABLE}{query}"))
        .expect("parse")
        .translate(options)?;
    Ok(translated.into_vec().last().expect("the query is emitted").to_string())
}

fn refusal(query: &str, options: &Pg2SqliteOptions) -> Error {
    translate(query, options).expect_err("the reading is refused")
}

#[test]
fn role_keywords_answer_the_names_postgresql_answers() {
    let translated = translate(
        "SELECT owner FROM t WHERE owner IN (current_user, current_role, user, session_user);",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.ends_with("WHERE owner IN ('alice', 'alice', 'alice', 'web')"),
        "the acting role three times and the login role once: {translated}"
    );
}

#[test]
fn a_quoted_current_role_is_a_column() {
    let translated = translate(
        "CREATE TABLE r (\"current_role\" TEXT); GRANT SELECT ON r TO alice; \
         SELECT \"current_role\" FROM r;",
        &options(),
    )
    .expect("translates");
    assert!(translated.contains("\"current_role\""), "names the column: {translated}");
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
fn an_acting_role_the_deployment_does_not_declare_is_refused() {
    let options = mapped(base().with_deployment(deployment())).with_acting_role("carol");
    let error = refusal("SELECT current_user;", &options);
    assert!(
        matches!(&error, Error::ActingRoleNotDeclared { role, declared }
            if role == "carol" && declared == "alice, bob"),
        "{error}"
    );
}

#[test]
fn a_deployment_role_the_schema_does_not_declare_is_refused() {
    let options = base()
        .with_deployment(Deployment::new("web", ["alice"], []).expect("a valid deployment"))
        .with_acting_role("alice");
    let error = Pg2Sqlite::default()
        .sql(&format!("CREATE ROLE alice; {TABLE} SELECT current_user;"))
        .expect("parse")
        .translate(&options)
        .expect_err("the login role is undeclared");
    assert!(
        matches!(&error, Error::DeploymentRoleNotDeclared { role } if role == "web"),
        "{error}"
    );
}

#[test]
fn a_setting_without_a_deployment_is_refused() {
    let error = refusal("SELECT current_setting('app.user_id', true);", &base());
    assert!(
        matches!(&error, Error::DeploymentRequired { reading }
            if reading == "current_setting('app.user_id')"),
        "{error}"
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

#[test]
fn the_selected_role_answers_the_acting_role() {
    let translated = translate(
        "SELECT current_setting('role'), pg_catalog.current_setting('ROLE', true), \
         current_setting('role', false)::text;",
        &options(),
    )
    .expect("translates");
    assert_eq!(translated, "SELECT 'alice', 'alice', CAST('alice' AS TEXT)");
}

/// A `SECURITY DEFINER` body runs as its owner, which `current_user` names,
/// while the role the request selected stays the acting role.
#[test]
fn the_selected_role_inside_a_definer_helper_is_the_acting_role() {
    let translated = translate(
        "CREATE FUNCTION caller_kind() RETURNS TEXT LANGUAGE sql STABLE SECURITY DEFINER \
           SET search_path = pg_catalog, pg_temp AS $$ SELECT current_setting('role') $$; \
         ALTER FUNCTION caller_kind() OWNER TO bob; \
         SELECT owner FROM t WHERE owner = (SELECT caller_kind());",
        &options(),
    )
    .expect("translates");
    assert!(translated.contains("'alice'") && !translated.contains("'bob'"), "{translated}");
}

#[test]
fn the_selected_role_without_an_acting_role_is_refused() {
    let options = mapped(base().with_deployment(deployment()));
    let error = refusal("SELECT current_setting('role');", &options);
    assert!(
        matches!(&error, Error::ActingRoleRequired { reading }
            if reading == "current_setting('role')"),
        "{error}"
    );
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

const ROLE_SET_WRAPPER: &str = "GRANT INSERT ON t TO PUBLIC; \
     CREATE FUNCTION kind_owners(kind TEXT) RETURNS TABLE (owner TEXT) \
       LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp \
       AS $$ SELECT entry.owner FROM public.t entry WHERE entry.owner = kind $$; \
     REVOKE EXECUTE ON FUNCTION kind_owners(TEXT) FROM PUBLIC; \
     CREATE FUNCTION caller_owners() RETURNS TABLE (owner TEXT) \
       LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp \
       AS $$ SELECT * FROM public.kind_owners(current_setting('role')) $$; \
     ALTER FUNCTION kind_owners(TEXT) OWNER TO bob; \
     ALTER FUNCTION caller_owners() OWNER TO bob; \
     SELECT owner FROM t WHERE owner IN (SELECT * FROM caller_owners());";

diesel::table! {
    t (owner) {
        owner -> Text,
    }
}

#[derive(diesel::QueryableByName)]
struct Owner {
    #[diesel(sql_type = diesel::sql_types::Text)]
    owner: String,
}

#[test]
fn the_selected_role_passed_through_a_set_wrapper_is_the_acting_role() {
    use diesel::{
        Connection, ExpressionMethods, RunQueryDsl, SqliteConnection, connection::SimpleConnection,
    };

    let script = Pg2Sqlite::default()
        .sql(&format!("{ROLES}{TABLE}{ROLE_SET_WRAPPER}"))
        .expect("parse")
        .translate(&options())
        .expect("translates");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    let mut statements: Vec<String> = script.into_vec().iter().map(ToString::to_string).collect();
    let read = statements.pop().expect("the query is emitted");
    // Translated DDL is runtime text no typed DSL carries.
    connection.batch_execute(&statements.join(";\n")).expect("install the schema");
    diesel::insert_into(t::table)
        .values([t::owner.eq("alice"), t::owner.eq("bob")])
        .execute(&mut connection)
        .expect("seed t");
    // The translated read is runtime text too.
    let owners: Vec<String> = diesel::sql_query(read)
        .load::<Owner>(&mut connection)
        .expect("read t")
        .into_iter()
        .map(|row| row.owner)
        .collect();
    assert_eq!(owners, ["alice"]);
}

#[test]
fn the_selected_role_passed_through_a_set_wrapper_as_the_login_role_is_refused() {
    let options = base()
        .with_deployment(Deployment::new("web", ["web"], []).expect("a valid deployment"))
        .with_acting_role("web");
    let error = refusal(ROLE_SET_WRAPPER, &options);
    assert!(
        error.to_string().contains("current_setting('role')")
            && error.to_string().contains("login role"),
        "{error}"
    );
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
fn a_branch_the_selected_role_rules_out_is_never_translated() {
    translate(
        &wrapped("SELECT caller_kind = 'bob' AND current_setting('work_mem') = '4MB'"),
        &options(),
    )
    .expect("alice never reads work_mem");
}

/// `data_directory` raises for a role without `pg_read_all_settings`, and
/// PostgreSQL may run either operand of `AND` first, so the branch stays.
#[test]
fn a_branch_reading_a_setting_the_role_may_not_read_stays() {
    let error = refusal(
        &wrapped("SELECT caller_kind = 'bob' AND current_setting('data_directory') = '/x'"),
        &options(),
    );
    assert!(error.to_string().contains("data_directory"), "{error}");
}

/// `work_mem` reads for every role without raising, so the `AND` is false
/// whichever operand PostgreSQL runs first.
#[test]
fn an_operand_before_the_deciding_one_that_never_raises_is_dropped() {
    let translated = translate(
        &wrapped("SELECT current_setting('work_mem') = '4MB' AND caller_kind = 'bob'"),
        &options(),
    )
    .expect("translates");
    assert_eq!(translated, "SELECT owner FROM t WHERE false");
}

/// PostgreSQL checks `EXECUTE` on every function a statement calls before
/// running any branch of it, and plans a helper's statement for any argument
/// once it has run a few times.
#[test]
fn a_branch_the_selected_role_rules_out_keeps_its_execute_check() {
    let error = refusal(
        &wrapped("SELECT CASE WHEN caller_kind = 'bob' THEN public.locked() ELSE TRUE END"),
        &options(),
    );
    assert!(error.to_string().contains("lacks EXECUTE"), "{error}");
}

/// The `work_mem` reading the translation refuses, guarded by `condition`.
fn guarded(condition: &str) -> String {
    wrapped(&format!(
        "SELECT CASE WHEN {condition} THEN current_setting('work_mem') = '4MB' ELSE TRUE END"
    ))
}

#[test]
fn a_case_over_a_decided_boolean_drops_the_arms_it_rules_out() {
    translate(
        &wrapped(
            "SELECT CASE caller_kind = 'bob' \
               WHEN TRUE THEN (current_setting('work_mem') = '4MB') ELSE TRUE END",
        ),
        &options(),
    )
    .expect("alice never reads work_mem");
}

/// PostgreSQL reads an untyped literal beside a boolean as a boolean, so
/// `'true'` selects the branch it guards.
#[test]
fn an_untyped_literal_read_as_a_boolean_keeps_its_branch() {
    for body in [
        guarded("(caller_kind = 'alice') = 'true'"),
        guarded("caller_kind = 'alice' AND 'true'"),
        wrapped(
            "SELECT CASE caller_kind = 'alice' \
               WHEN 'true' THEN current_setting('work_mem') = '4MB' ELSE TRUE END",
        ),
    ] {
        let error = refusal(&body, &options());
        assert!(error.to_string().contains("work_mem"), "{error}");
    }
}

/// PostgreSQL checks `SELECT` on every relation a statement names before
/// running any branch of it.
#[test]
fn a_decided_condition_naming_a_relation_keeps_its_check() {
    let error = refusal(
        &format!(
            "CREATE TABLE hidden (x TEXT); \
             {}",
            wrapped("SELECT caller_kind = 'alice' OR EXISTS (SELECT 1 FROM public.hidden)")
        ),
        &options(),
    );
    assert!(error.to_string().contains("hidden"), "{error}");
}

/// Dropping the `numeric` arm would leave an `integer`, which divides and
/// compares as an integer.
#[test]
fn a_case_whose_type_the_dropped_arm_decides_is_kept() {
    let error = refusal(
        &wrapped(
            "SELECT CASE WHEN caller_kind = 'bob' \
               THEN current_setting('work_mem')::numeric(10,2) ELSE 1 END / 2 > 0",
        ),
        &options(),
    );
    assert!(error.to_string().contains("work_mem"), "{error}");
}

/// A setting the replica reads on each request decides nothing on its own.
#[test]
fn a_condition_on_a_request_setting_keeps_its_branch() {
    let error = refusal(&guarded("current_setting('app.user_id', true) = 'x'"), &options());
    assert!(error.to_string().contains("work_mem"), "{error}");
}

/// The `work_mem` reading the translation refuses, read unless `condition`
/// is true.
fn unless(condition: &str) -> String {
    wrapped(&format!(
        "SELECT CASE WHEN {condition} THEN TRUE ELSE current_setting('work_mem') = '4MB' END"
    ))
}

/// A subquery selecting from nothing decides the condition it stands in.
#[test]
fn a_subquery_answering_one_row_decides_its_condition() {
    translate(&unless("'a' = (SELECT 'a')"), &options()).expect("alice never reads work_mem");
}

/// PostgreSQL raises on a scalar subquery answering more than one row and
/// reads one answering no row as `NULL`, so neither selects its branch.
#[test]
fn a_subquery_answering_other_than_one_row_decides_nothing() {
    for condition in [
        "'a' = (SELECT 'a' GROUP BY GROUPING SETS ((), ()))",
        "'a' = (SELECT 'a' UNION ALL SELECT 'a')",
        "(SELECT unnest(ARRAY['a', 'b']) IS NULL IS NOT NULL)",
        "'a' = (SELECT 'a' LIMIT 0)",
        "'a' = (SELECT 'a' OFFSET 1)",
    ] {
        translate(&unless(condition), &options()).expect_err(condition);
    }
}

/// The selected role reaches `kind` as a call PostgreSQL runs with the
/// statement, so the setting read before it still raises.
#[test]
fn an_operand_before_one_deciding_from_the_session_still_raises() {
    let error = refusal(
        &wrapped("SELECT current_setting('app.missing') = 'a' AND caller_kind = 'bob'"),
        &options(),
    );
    assert!(error.to_string().contains("app.missing"), "{error}");
}

/// A literal argument is a constant PostgreSQL folds the inlined body over,
/// so the setting read before the deciding operand never runs.
#[test]
fn an_operand_before_one_deciding_from_a_literal_never_runs() {
    let translated = translate(
        &wrapped_over(
            "'alice'",
            "SELECT current_setting('app.missing') = 'a' AND caller_kind = 'bob'",
        ),
        &options(),
    )
    .expect("translates");
    assert_eq!(translated, "SELECT owner FROM t WHERE false");
}

/// A decided operand that leaves its `AND` or `OR` the value of the other
/// operand is dropped, on either side.
#[test]
fn a_decided_operand_neutral_to_its_connective_is_dropped() {
    for request in [
        "current_setting('app.user_id', true) = 'x'",
        "coalesce(current_setting('app.user_id', true) = 'x', FALSE)",
    ] {
        let alone =
            translate(&wrapped(&format!("SELECT {request}")), &options()).expect("translates");
        for body in [
            format!("SELECT caller_kind = 'bob' OR {request}"),
            format!("SELECT {request} OR caller_kind = 'bob'"),
            format!("SELECT caller_kind = 'alice' AND {request}"),
            format!("SELECT {request} AND caller_kind = 'alice'"),
            format!("SELECT (caller_kind NOT IN ('alice', 'bob')) OR {request}"),
            format!("SELECT {request} OR (caller_kind = 'bob' AND {request})"),
        ] {
            let translated = translate(&wrapped(&body), &options()).expect("translates");
            assert_eq!(translated, alone, "{body}");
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

/// Of `a OR false OR b`, the decided middle operand leaves `a OR b`.
#[test]
fn a_neutral_operand_inside_a_chain_is_dropped() {
    let first = "current_setting('app.user_id', true) = 'x'";
    let second = "coalesce(current_setting('app.user_id', true) = 'y', FALSE)";
    let alone = translate(&wrapped(&format!("SELECT {first} OR {second}")), &options())
        .expect("translates");
    let translated = translate(
        &wrapped(&format!("SELECT {first} OR caller_kind = 'bob' OR {second}")),
        &options(),
    )
    .expect("translates");
    assert_eq!(translated, alone);
}

/// The decided body of `kind` answers a boolean, so the boolean `wrapped`
/// returns is that value, with nothing read from text.
#[test]
fn a_decided_boolean_returned_through_a_wrapper_is_not_read_from_text() {
    let translated =
        translate(&wrapped("SELECT caller_kind = 'alice'"), &options()).expect("translates");
    assert!(translated.ends_with("WHERE true"), "{translated}");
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
fn a_mapping_of_a_setting_the_deployment_lacks_is_refused() {
    let options =
        options().with_session_variable(SessionVariableMapping::new("app.tenant", "app_tenant"));
    let error = refusal("SELECT 1;", &options);
    assert!(
        matches!(&error, Error::MappedSettingNotDeclared { setting, sqlite_function }
            if setting == "app.tenant" && sqlite_function == "app_tenant"),
        "{error}"
    );
}

#[test]
fn a_cast_to_another_type_than_declared_is_refused() {
    let error = refusal("SELECT current_setting('app.user_id', true)::text;", &options());
    assert!(
        matches!(&error, Error::SessionVariableTypeDisagrees { pattern, declared, written }
            if pattern == "current_setting('app.user_id')" && declared == "UUID" && written == "TEXT"),
        "{error}"
    );
}

/// A set joined by a delimiter is one text on the server, which the paired
/// function answers, so the set read as one value is that text, whatever its
/// elements are.
#[test]
fn a_delimited_set_read_as_one_value_is_its_joined_text() {
    for (read, call) in [
        ("current_setting('app.tags', true)", "app_tags()"),
        ("current_setting('app.tags', true)::text", "app_tags()"),
        ("current_setting('app.teams', true)", "app_teams()"),
    ] {
        let translated =
            translate(&format!("SELECT owner FROM t WHERE owner = {read};"), &options())
                .expect("translates");
        assert!(translated.ends_with(&format!("WHERE owner = {call}")), "{read}: {translated}");
    }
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
fn one_value_read_as_a_set_is_refused() {
    let error = refusal(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('app.user_id', true), ','));",
        &options(),
    );
    assert!(
        matches!(&error, Error::SessionVariableReadAsSet { written, .. } if written == "joined by ','"),
        "{error}"
    );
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
fn a_set_of_rows_read_other_than_declared_is_refused() {
    let rows = |setting: &str, columns: &str| {
        format!(
            "SELECT id FROM t WHERE (id, id) IN (SELECT * FROM jsonb_to_recordset(current_setting('{setting}', true)::jsonb) AS r({columns}));"
        )
    };
    let typed = refusal(&rows("app.links", "namespace_id text, id uuid"), &options());
    assert!(
        matches!(&typed, Error::SessionVariableTypeDisagrees { pattern, declared, written }
            if pattern.contains("the field namespace_id") && declared == "UUID" && written == "TEXT"),
        "{typed}"
    );
    let undeclared = refusal(&rows("app.links", "namespace_id uuid, kind uuid"), &options());
    assert!(
        matches!(&undeclared, Error::SessionJsonFieldNotDeclared { path, declared, .. }
            if path == "kind" && declared == "namespace_id, id"),
        "{undeclared}"
    );
    let one_value = refusal(
        "SELECT id FROM t WHERE id = current_setting('app.links', true)::uuid;",
        &options(),
    );
    assert!(
        matches!(&one_value, Error::SessionVariableReadAsScalar { packing, .. }
            if packing == "of rows packed as a JSON array of objects"),
        "{one_value}"
    );
    let elements = refusal(
        "SELECT id FROM t WHERE id IN (SELECT jsonb_array_elements_text(current_setting('app.links', true)::jsonb)::uuid);",
        &options(),
    );
    assert!(
        matches!(&elements, Error::SessionVariablePackingDisagrees { declared, written, .. }
            if declared == "of rows packed as a JSON array of objects"
                && written == "packed as a JSON array"),
        "{elements}"
    );
    let set = refusal(&rows("app.ids", "namespace_id uuid, id uuid"), &options());
    assert!(
        matches!(&set, Error::SessionVariablePackingDisagrees { declared, written, .. }
            if declared == "packed as a JSON array"
                && written == "of rows packed as a JSON array of objects"),
        "{set}"
    );
    let scalar = refusal(&rows("app.user_id", "namespace_id uuid, id uuid"), &options());
    assert!(
        matches!(&scalar, Error::SessionVariableReadAsSet { written, .. }
            if written == "of rows packed as a JSON array of objects"),
        "{scalar}"
    );
}

#[test]
fn a_longer_delimiter_splits_into_rows() {
    let translated = translate(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('app.owners', true), '~~'));",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.contains("WITH RECURSIVE") && translated.contains("'~~'"),
        "splits on the declared delimiter: {translated}"
    );
}

#[test]
fn a_set_unpacked_where_a_table_goes_reads_its_declared_rows() {
    let records = "jsonb_to_recordset(current_setting('app.links', true)::jsonb)";
    let rows = translate(
        &format!("SELECT r.id FROM {records} AS r (namespace_id uuid, id uuid);"),
        &options(),
    )
    .expect("translates");
    assert!(rows.contains("json_each(") && rows.contains("app_links()"), "{rows}");
    for alias in ["AS r", "AS r (namespace_id, id)"] {
        let untyped = refusal(&format!("SELECT * FROM {records} {alias};"), &options());
        assert!(untyped.to_string().contains("column definition list"), "{alias}: {untyped}");
    }
    let split = "string_to_array(current_setting('app.teams', true), ',')";
    let elements =
        translate(&format!("SELECT e FROM unnest({split}::integer[]) AS e;"), &options())
            .expect("translates");
    assert!(elements.contains("WITH RECURSIVE") && elements.contains("app_teams()"), "{elements}");
    let mistyped = refusal(&format!("SELECT e FROM unnest({split}::text[]) AS e;"), &options());
    assert!(
        matches!(&mistyped, Error::SessionVariableTypeDisagrees { declared, written, .. }
            if declared == "INTEGER" && written == "TEXT"),
        "{mistyped}"
    );
    let computed = refusal(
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
    let error = refusal(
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
    let translated = translate(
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
    let error = refusal("SELECT id FROM t WHERE owner = current_setting('app.amount');", &options);
    assert!(
        matches!(&error, Error::SessionVariableTypeUnreadable { declared, .. } if declared == "NUMERIC(10,2)"),
        "{error}"
    );
}

#[test]
fn a_field_read_as_another_type_than_declared_is_refused() {
    let other = refusal(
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
    let whole = refusal(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims');",
        &options(),
    );
    assert!(whole.to_string().contains("reads the whole document"), "{whole}");
    let path = refusal(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb #>> '{app,role}';",
        &options(),
    );
    assert!(path.to_string().contains("#>>"), "names the operator: {path}");
    let jsonb = refusal(
        "SELECT id FROM t WHERE owner = (current_setting('request.jwt.claims')::jsonb -> 'app' -> 'role')::text;",
        &options(),
    );
    assert!(jsonb.to_string().contains("->>"), "asks for the text read: {jsonb}");
}

#[test]
fn declared_fields_cross_in_their_stored_form() {
    let translated = translate(
        "SELECT id FROM t WHERE id = (current_setting('request.jwt.claims')::jsonb ->> 'sub')::uuid \
         AND owner = (current_setting('request.jwt.claims')::jsonb)['app'] ->> 'role';",
        &options().with_uuid_text_to_blob_function_name("uuid_blob"),
    )
    .expect("translates");
    assert!(
        translated.ends_with(
            "WHERE id = uuid_blob(pg_jsonb_text(request_jwt_claims() -> '$.\"sub\"')) \
             AND owner = pg_jsonb_text(request_jwt_claims() -> '$.\"app\".\"role\"')"
        ),
        "{translated}"
    );
}

/// A field holding a principal's identity crosses as the caller's does.
#[test]
fn a_principal_field_crosses_as_its_declared_identity() {
    let translated = translate(
        "SELECT id FROM t WHERE id = (current_setting('request.jwt.claims')::jsonb ->> 'act')::uuid;",
        &options().with_uuid_text_to_blob_function_name("uuid_blob"),
    )
    .expect("translates");
    assert!(
        translated
            .ends_with("WHERE id = uuid_blob(pg_jsonb_text(request_jwt_claims() -> '$.\"act\"'))"),
        "{translated}"
    );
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
    let error = refusal(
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
    let options = options();
    let translator = Pg2Sqlite::default().sql(&format!("{ROLES}{TABLE}")).expect("parse");
    let schema = translator.build_schema().expect("schema");
    let reversed = translator
        .reverse_sql("SELECT app_user_id(), request_jwt_claims();", &schema, &options)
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
fn a_cast_over_a_whole_json_setting_is_refused() {
    let error = refusal("SELECT current_setting('request.jwt.claims', true)::jsonb;", &options());
    assert!(error.to_string().contains("reads the whole document"), "{error}");
}

#[test]
fn a_json_read_over_anything_but_a_setting_keeps_its_translation() {
    let translated =
        translate("SELECT upper('{\"a\":\"x\"}')::jsonb ->> 'a';", &options()).expect("translates");
    assert!(
        translated.ends_with(
            "pg_jsonb_text((pg_jsonb(upper('{\"a\":\"x\"}')) COLLATE pg_jsonb_order) -> '$.\"a\"')"
        ),
        "{translated}"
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
        let error = refusal(&format!("SELECT id FROM t WHERE owner = {step};"), &options());
        assert!(error.to_string().contains(named), "{step}: {error}");
    }
}

#[test]
fn a_field_of_a_setting_holding_one_value_is_refused() {
    let error = refusal(
        "SELECT id FROM t WHERE owner = current_setting('app.user_id')::jsonb ->> 'sub';",
        &options(),
    );
    assert!(error.to_string().contains("rather than a JSON document"), "{error}");
}

#[test]
fn a_key_with_no_sqlite_path_spelling_is_refused() {
    let error = refusal(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb ->> 'we\"ird';",
        &options(),
    );
    assert!(error.to_string().contains("double quote"), "{error}");
}

#[test]
fn a_set_field_read_as_one_value_is_refused() {
    for (query, packing) in [
        (
            "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb ->> 'teams';",
            "packed as a JSON array",
        ),
        (
            "SELECT id FROM t WHERE team = (current_setting('request.jwt.claims')::jsonb ->> 'scopes')::integer;",
            "joined by ','",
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
fn a_delimited_set_field_read_as_one_value_is_its_joined_text() {
    let translated = translate(
        "SELECT id FROM t WHERE owner = current_setting('request.jwt.claims')::jsonb ->> 'scopes';",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.ends_with("WHERE owner = pg_jsonb_text(request_jwt_claims() -> '$.\"scopes\"')"),
        "{translated}"
    );
}

#[test]
fn text_and_boolean_fields_cross_through_their_rules() {
    let translated = translate(
        "SELECT id FROM t WHERE owner = (current_setting('request.jwt.claims')::jsonb -> 'app' ->> 'role')::text \
         AND (current_setting('request.jwt.claims')::jsonb ->> 'admin')::boolean;",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.contains("owner = pg_jsonb_text(request_jwt_claims() -> '$.\"app\".\"role\"')")
            && translated.contains(
                "trim(pg_jsonb_text(request_jwt_claims() -> '$.\"admin\"'), char(32, 9, 10, 11, 12, 13))"
            ),
        "{translated}"
    );
}

#[test]
fn an_expanded_set_read_another_way_than_declared_is_refused() {
    let text = refusal(
        "SELECT id FROM t WHERE team IN (SELECT jsonb_array_elements_text(current_setting('request.jwt.claims')::jsonb ->> 'teams')::int);",
        &options(),
    );
    assert!(text.to_string().contains("answers text"), "{text}");
    let whole = refusal(
        "SELECT id FROM t WHERE id IN (SELECT jsonb_array_elements_text(current_setting('request.jwt.claims')::jsonb)::uuid);",
        &options(),
    );
    assert!(whole.to_string().contains("reads the whole document"), "{whole}");
    let scalar = refusal(
        "SELECT id FROM t WHERE id IN (SELECT jsonb_array_elements_text(current_setting('app.user_id', true)::jsonb)::uuid);",
        &options(),
    );
    assert!(
        matches!(&scalar, Error::SessionVariableReadAsSet { written, .. }
            if written == "packed as a JSON array"),
        "{scalar}"
    );
    let each =
        refusal("SELECT key FROM jsonb_each(current_setting('app.ids', true)::jsonb);", &options());
    assert!(each.to_string().contains("jsonb_each()"), "{each}");
}

/// The expansion forms a membership test does not read as a set still
/// translate through the expansion they spell.
#[test]
fn other_expansions_of_a_set_translate_as_rows() {
    let ids = "jsonb_array_elements_text(current_setting('app.ids', true)::jsonb)";
    for subquery in [
        format!("SELECT * FROM {ids}"),
        format!("SELECT 1 FROM {ids} AS e"),
        format!("SELECT upper(e) FROM {ids} AS e"),
    ] {
        let translated =
            translate(&format!("SELECT id FROM t WHERE owner IN ({subquery});"), &options())
                .expect("translates");
        assert!(translated.contains("json_each(app_ids())"), "{subquery}: {translated}");
    }
    let arity = refusal(
        "SELECT id FROM t WHERE owner IN (SELECT jsonb_array_elements_text(current_setting('app.ids', true)::jsonb, 1));",
        &options(),
    );
    assert!(arity.to_string().contains("jsonb_array_elements_text"), "{arity}");
}

#[test]
fn a_membership_test_reads_every_spelling_of_the_element() {
    let ids = "jsonb_array_elements_text(current_setting('app.ids', true)::jsonb)";
    for subquery in [
        format!("SELECT e.value::uuid FROM {ids} AS e"),
        format!("SELECT e::uuid FROM LATERAL {ids} AS e"),
    ] {
        let translated =
            translate(&format!("SELECT id FROM t WHERE id IN ({subquery});"), &options())
                .expect("translates");
        assert!(translated.ends_with("FROM json_each(app_ids()))"), "{subquery}: {translated}");
    }
}

#[test]
fn a_delimited_reading_of_a_json_setting_is_refused() {
    let error = refusal(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('request.jwt.claims', true), ','));",
        &options(),
    );
    assert!(error.to_string().contains("reads the whole document"), "{error}");
}

/// The reverse direction restores an `instr()` search only over a declared
/// set of text, which is the only one the forward direction emits it for.
#[test]
fn the_reverse_search_reads_a_set_of_text_only() {
    let options = options();
    let translator = Pg2Sqlite::default().sql(&format!("{ROLES}{TABLE}")).expect("parse");
    let schema = translator.build_schema().expect("schema");
    let search = |function: &str| {
        format!(
            "SELECT id FROM t WHERE CASE WHEN {function}() IS NOT NULL THEN {function}() <> '' \
             AND instr(owner, ',') = 0 AND instr(',' || {function}() || ',', ',' || owner || ',') \
             > 0 END"
        )
    };
    let typed = translator
        .reverse_sql(&search("app_teams"), &schema, &options)
        .expect_err("a set of integers has no search");
    assert!(
        matches!(&typed, Error::SessionVariableCastMissing { declared, .. } if declared == "INTEGER"),
        "{typed}"
    );
    let json = translator
        .reverse_sql(&search("request_jwt_claims"), &schema, &options)
        .expect_err("a document has no search");
    assert!(json.to_string().contains("reads the whole document"), "{json}");
}

#[test]
fn a_delimiter_written_as_no_literal_is_refused() {
    let error = refusal(
        "SELECT id FROM t WHERE owner = ANY(string_to_array(current_setting('app.tags', true), owner));",
        &options(),
    );
    assert!(error.to_string().contains("string literal"), "{error}");
}

#[test]
fn role_readings_replay_as_constants() {
    let translated = translate(
        "SELECT session_user = ANY(string_to_array('web,x', ',')), \
         'alice' = ANY(string_to_array(current_user, ','));",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.contains("instr(',' || 'web,x' || ',', ',' || 'web' || ',')")
            && translated.contains("instr(',' || 'alice' || ',', ',' || 'alice' || ',')"),
        "{translated}"
    );
}

/// The isolation level is a literal once translated, so a lowering may name it
/// twice.
#[test]
fn the_isolation_level_replays_as_a_constant() {
    let translated = translate(
        "SELECT 'serializable' = ANY(string_to_array(current_setting('transaction_isolation'), ','));",
        &options(),
    )
    .expect("translates");
    assert!(
        translated.contains("instr(',' || 'serializable' || ',', ',' || 'serializable' || ',')"),
        "{translated}"
    );
}

const POLICY: &str = "CREATE TABLE p (owner TEXT); ALTER TABLE p ENABLE ROW LEVEL SECURITY;";

#[test]
fn a_policy_reading_a_role_without_its_declaration_is_refused() {
    let error = refusal(
        &format!("{POLICY} CREATE POLICY mine ON p USING (owner = session_user);"),
        &base(),
    );
    assert!(
        matches!(&error, Error::DeploymentRequired { reading }
            if reading == "session_user in table 'p', policy 'mine'"),
        "{error}"
    );
    let options = mapped(base().with_deployment(deployment())).with_acting_role("carol");
    let error = refusal(
        &format!("{POLICY} CREATE POLICY mine ON p USING (owner = current_user);"),
        &options,
    );
    assert!(
        matches!(&error, Error::ActingRoleNotDeclared { role, .. } if role == "carol"),
        "{error}"
    );
}

#[test]
fn a_policy_reads_server_settings_without_a_deployment() {
    let options = base().with_rls_audit_table_name("rls_audit");
    translate(
        &format!(
            "{POLICY} CREATE POLICY mine ON p \
             USING (current_setting('transaction_isolation') = 'serializable');"
        ),
        &options,
    )
    .expect("the isolation level needs no deployment");
    let error = refusal(
        &format!("{POLICY} CREATE POLICY mine ON p USING (current_setting('work_mem') = '4MB');"),
        &options,
    );
    assert!(
        error.to_string().contains("current_setting('work_mem') in table 'p', policy 'mine'"),
        "{error}"
    );
}
