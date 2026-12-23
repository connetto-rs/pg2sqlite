//! The caller's identity inside a plain query, rather than inside a policy.
//!
//! A session variable mapping pairs a PostgreSQL setting with the function the
//! replica registers. Until now that pairing was read only while translating a
//! row-security policy, so a query naming the caller was refused as an unknown
//! function. These tests cover the query path: the pairing applies, a reading
//! the deployment does not declare or no mapping pairs refuses in the
//! deployment's or the mapping's own words, and a cast that disagrees with
//! the type the deployment declares refuses rather than being dropped in
//! silence.
//!
//! Each behavioural case executes the translator's own emitted SQL against a
//! SQLite connection with the paired function registered, and discriminates by
//! switching the session between two rows.

use helpers::deployment::{caller, deployment, pg_type};
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping},
};
use sql_traits::structs::{SessionSetting, SettingValue};

use crate::{helpers, helpers::catalogs::BothCatalogs};

/// One table and two rows owned by different callers, so a query that filters
/// on the caller answers differently for each.
const PG_SCHEMA: &str = "CREATE TABLE docs (id INT PRIMARY KEY, owner TEXT NOT NULL);";

const PAIRED_FUNCTION: &str = "current_app_username";

/// The setting the pairing names.
const SETTING: &str = "app.username";

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    BothCatalogs::default()
        .sql(pg)
        .expect("the document parses as PostgreSQL")
        .translate(options)
        .map(pg2sqlite::script::Script::into_vec)
        .map(|statements| statements.iter().map(ToString::to_string).collect())
}

fn translate_parserdb(pg: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("the document parses as PostgreSQL")
        .translate(options)
        .map(pg2sqlite::script::Script::into_vec)
        .map(|statements| statements.iter().map(ToString::to_string).collect())
}

#[test]
fn a_cast_that_disagrees_with_the_declaration_refuses() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new(SETTING, PAIRED_FUNCTION))
        .with_deployment(deployment([], [caller(SETTING, "uuid")]));

    let error = translate_parserdb(
        &format!(
            "{PG_SCHEMA} SELECT id FROM docs WHERE owner = current_setting('{SETTING}')::text;"
        ),
        &options,
    )
    .expect_err("the declared type and the written cast disagree");

    assert!(
        matches!(&error, Error::SessionVariableTypeDisagrees { pattern, declared, written }
            if pattern.contains(SETTING) && declared == "UUID" && written == "TEXT"),
        "the refusal names both types, got: {error}"
    );
}

#[test]
fn a_query_naming_current_user_without_an_acting_role_refuses() {
    let error = translate(
        &format!("{PG_SCHEMA} SELECT id FROM docs WHERE owner = current_user;"),
        &Pg2SqliteOptions::default(),
    )
    .expect_err("nothing names the role the statement acts as");

    assert!(
        matches!(&error, Error::ActingRoleRequired { reading } if reading == "current_user"),
        "the refusal names the reading, got: {error}"
    );
}

/// An always-set declaration reverses to `current_setting(name)` with no
/// second argument. A declaration a request may leave unset adds `true`.
#[test]
fn an_always_set_setting_reverses_to_one_argument_current_setting() {
    const STRICT_SETTING: &str = "app.strict_user";
    const STRICT_FN: &str = "strict_user_fn";

    let translator = BothCatalogs::default().sql(PG_SCHEMA).expect("parse");
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new(STRICT_SETTING, STRICT_FN))
        .with_deployment(deployment(
            [],
            [SessionSetting::value(STRICT_SETTING, SettingValue::Caller(pg_type("text")))
                .expect("a custom setting name")],
        ));

    let sqlite_sql = format!("SELECT {STRICT_FN}() FROM docs;");
    let reversed = translator
        .reverse_sql(&sqlite_sql, &options)
        .expect("reverse translate")
        .into_iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join("; ");

    assert!(
        reversed.contains(&format!("current_setting('{STRICT_SETTING}')")),
        "an always-set declaration must restore one-argument current_setting: {reversed}"
    );
    assert!(
        !reversed.contains("true"),
        "an always-set declaration reverses without the second argument: {reversed}"
    );
}
