//! The replica's caller function, reverse translated back into the setting it
//! stands for.
//!
//! A mapping states that a PostgreSQL setting and a SQLite function are the
//! same thing. Going out, the setting becomes the function and the cast over it
//! is dropped, because SQLite is dynamically typed. Coming back, the function
//! has to become the setting again, and the cast has to be written from the
//! type the deployment declares: PostgreSQL's `current_setting` answers text,
//! and `uuid = text` is an error there rather than a comparison.
//!
//! Every emitted statement is re-parsed with the PostgreSQL dialect, which is
//! the least this direction owes. The real server checks the same shapes in
//! `tests/it/gauntlet/reverse.rs`.

use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation},
};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{caller, delimited, deployment, rows, scalar},
};

const DDL: &str = "CREATE TABLE projects(id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE project_members(project_id INTEGER REFERENCES projects(id), user_id TEXT, PRIMARY KEY(project_id, user_id));
CREATE TABLE docs(id INTEGER PRIMARY KEY, project_id INTEGER, title TEXT);";

/// Kept out of [`DDL`], whose round trips choose no uuid representation.
const MEMBERS: &str = "CREATE TABLE members(namespace_id UUID NOT NULL, id UUID NOT NULL);";

/// The function the replica registers, which is what the client's own queries
/// name.
const PAIRED_FUNCTION: &str = "app_user_id";

/// The setting the server binds per connection.
const SETTING: &str = "app.user_id";

fn schema() -> ParserDB {
    Pg2Sqlite::default()
        .sql(&format!("{DDL}{MEMBERS}"))
        .expect("the fixture parses")
        .build_schema()
        .expect("the fixture builds a schema")
}

fn reverse(sqlite: &str, options: &Pg2SqliteOptions) -> Result<String, Error> {
    let statements = Pg2Sqlite::default().reverse_sql(sqlite, &schema(), options)?;
    let postgres = statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    Parser::parse_sql(&PostgreSqlDialect {}, &postgres)
        .unwrap_or_else(|error| panic!("emitted `{postgres}` is not PostgreSQL: {error}"));
    Ok(postgres)
}

fn setting_paired() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new(SETTING, PAIRED_FUNCTION))
        .with_deployment(deployment([], [caller(SETTING, "text")]))
}

#[test]
fn the_paired_function_called_with_arguments_refuses() {
    let error = reverse("SELECT * FROM docs WHERE title = app_user_id(title)", &setting_paired())
        .expect_err("the paired function takes no arguments");

    let message = error.to_string();
    assert!(
        message.contains(PAIRED_FUNCTION) && message.contains(SETTING),
        "the refusal names the function and the setting it pairs with, got: {message}"
    );
}

/// The setting that holds the keys a caller holds, joined by a comma.
const SET_SETTING: &str = "app.subjects";

/// The function the replica answers the joined keys with.
const SET_FUNCTION: &str = "current_app_subjects";

fn set_paired() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new(SET_SETTING, SET_FUNCTION))
        .with_deployment(deployment([], [delimited(SET_SETTING, ",")]))
}

/// The predicate the forward direction emits for `user_id =
/// ANY(string_to_array(current_setting('app.subjects', true), ','))`, which is
/// the one spelling of a membership test the reverse direction reads.
const MEMBERSHIP: &str = "CASE WHEN current_app_subjects() IS NOT NULL THEN \
    current_app_subjects() <> '' AND instr(user_id, ',') = 0 AND \
    instr(',' || current_app_subjects() || ',', ',' || user_id || ',') > 0 END";

const SET_MEMBERSHIP: &str =
    "user_id = ANY(string_to_array(current_setting('app.subjects', true), ','))";

#[test]
fn the_negated_membership_shape_becomes_all_over_the_split() {
    let postgres =
        reverse(&format!("SELECT * FROM project_members WHERE NOT ({MEMBERSHIP})"), &set_paired())
            .expect("the negation is the forward spelling of <> ALL");

    assert_eq!(
        postgres,
        "SELECT * FROM project_members WHERE \
         user_id <> ALL(string_to_array(current_setting('app.subjects', true), ','))"
    );
}

#[test]
fn a_scalar_setting_read_as_a_set_refuses() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new(SET_SETTING, SET_FUNCTION))
        .with_deployment(deployment([], [scalar(SET_SETTING, "text")]));

    let error = reverse(&format!("SELECT * FROM project_members WHERE {MEMBERSHIP}"), &options)
        .expect_err("the deployment declares one value, which holds no set");

    assert!(
        matches!(&error, Error::SessionVariableReadAsSet { pattern, written }
            if pattern == "current_setting('app.subjects')" && *written == "joined by ','"),
        "the refusal names the setting and the delimiter the statement split on, got: {error}"
    );
}

#[test]
fn a_delimiter_other_than_the_declared_one_refuses() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new(SET_SETTING, SET_FUNCTION))
        .with_deployment(deployment([], [delimited(SET_SETTING, ";")]));

    let error = reverse(&format!("SELECT * FROM project_members WHERE {MEMBERSHIP}"), &options)
        .expect_err("splitting on a comma reads a set the deployment does not declare");

    assert!(
        matches!(&error, Error::SessionVariablePackingDisagrees { pattern, declared, written }
            if pattern == "current_setting('app.subjects')"
                && *declared == "joined by ';'"
                && *written == "joined by ','"),
        "the refusal names both packings, got: {error}"
    );
}

#[test]
fn the_membership_test_round_trips() {
    let options = set_paired();
    let postgres_source =
        format!("{DDL} SELECT project_id FROM project_members WHERE {SET_MEMBERSHIP};");

    let forward = BothCatalogs::default()
        .sql(&postgres_source)
        .expect("the document parses")
        .translate(&options)
        .expect("the membership test becomes the guarded search")
        .into_vec();
    let sqlite_query = forward.last().expect("the query is emitted").to_string();
    assert!(sqlite_query.contains("instr("), "forward emits the search, got: {sqlite_query}");

    let back = reverse(&sqlite_query, &options).expect("and the search becomes the test again");
    assert_eq!(back, format!("SELECT project_id FROM project_members WHERE {SET_MEMBERSHIP}"));
}

const LINKS_SETTING: &str = "app.link_ids";

const LINKS_FUNCTION: &str = "current_link_ids";

fn links_paired() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_session_variable(SessionVariableMapping::new(LINKS_SETTING, LINKS_FUNCTION))
        .with_deployment(deployment(
            [],
            [rows(LINKS_SETTING, &[("namespace_id", "uuid"), ("id", "uuid")])],
        ))
}

/// What the replica stores a uuid read as text in, a blob of its 16 bytes.
fn stored_uuid(text: &str) -> String {
    format!("unhex(replace(replace(replace({text}, '-', ''), '{{', ''), '}}', ''))")
}

/// `SELECT * FROM members WHERE (namespace_id, id) IN (<pairs>)`.
fn members_in(pairs: &str) -> String {
    format!("SELECT * FROM members WHERE (namespace_id, id) IN ({pairs})")
}

fn presented_pairs(namespace_read: &str, id_read: &str, source: &str) -> String {
    members_in(&format!(
        "SELECT {}, {} FROM {source}",
        stored_uuid(namespace_read),
        stored_uuid(id_read)
    ))
}

/// The forward direction's own spellings, `->>` over a quoted key and an
/// empty setting read as none, read back too.
#[test]
fn an_aliased_row_source_read_with_the_arrow_keeps_its_alias_and_its_nullif() {
    let postgres = reverse(
        &presented_pairs(
            "value ->> '$.\"namespace_id\"'",
            "link.value ->> '$.id'",
            "json_each(nullif(current_link_ids(), '')) AS link",
        ),
        &links_paired(),
    )
    .expect("both spellings read the same text");

    assert_eq!(
        postgres,
        members_in(
            "SELECT link.namespace_id, link.id FROM \
             jsonb_to_recordset(nullif(current_setting('app.link_ids', true), '')::JSONB) \
             AS link (namespace_id UUID, id UUID)"
        )
    );
}

/// A key PostgreSQL would fold is quoted, so the column still matches it.
#[test]
fn each_field_takes_the_type_and_the_key_its_declaration_gives() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new("app.grants", "current_grants"))
        .with_deployment(deployment(
            [],
            [rows("app.grants", &[("title", "text"), ("Project", "integer")])],
        ));

    let postgres = reverse(
        "SELECT * FROM docs WHERE (title, project_id) IN (SELECT value ->> '$.title', \
         CAST(value ->> '$.Project' AS INTEGER) FROM json_each(current_grants()))",
        &options,
    )
    .expect("text and integer fields have a stored reading");

    assert_eq!(
        postgres,
        "SELECT * FROM docs WHERE (title, project_id) IN (SELECT json_each.title, \
         json_each.\"Project\" FROM jsonb_to_recordset(current_setting('app.grants', true)::JSONB) \
         AS json_each (title TEXT, \"Project\" INTEGER))"
    );
}

#[test]
fn a_field_of_a_type_the_replica_cannot_read_refuses() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new("app.stamps", "current_stamps"))
        .with_deployment(deployment([], [rows("app.stamps", &[("at", "timestamptz")])]));

    let error = reverse(
        "SELECT * FROM docs WHERE title IN (SELECT value ->> '$.at' FROM \
         json_each(current_stamps()))",
        &options,
    )
    .expect_err("the replica has no stored reading of a timestamptz field");
    assert!(
        matches!(&error, Error::SessionVariableTypeUnreadable { declared, .. }
            if declared.eq_ignore_ascii_case("timestamptz")
                || declared.eq_ignore_ascii_case("timestamp with time zone")),
        "the refusal names the type, got: {error}"
    );
}

/// Each read below has no column of `jsonb_to_recordset` to land on, or
/// would land on one that answers something else.
#[test]
fn a_read_other_than_a_declared_field_in_its_stored_form_refuses() {
    let pair =
        |namespace: &str, id: &str| presented_pairs(namespace, id, "json_each(current_link_ids())");
    let field = |key: &str| format!("json_extract(value, '$.{key}')");
    for (sqlite, named) in [
        (pair("key", &field("id")), "key"),
        (pair(&field("namespace_id"), "fullkey"), "fullkey"),
        (pair(&field("namespace_id"), "json_each.type"), "type"),
        (pair("value", &field("id")), "value"),
        (pair(&field("namespace_id"), &field("kind")), "value"),
        (pair(&field("namespace_id"), "value -> '$.id'"), "value"),
        (
            members_in(&format!(
                "SELECT {}, {} FROM json_each(current_link_ids())",
                stored_uuid(&field("namespace_id")),
                field("id")
            )),
            "value",
        ),
        (
            members_in(&format!(
                "SELECT {}, {} FROM json_each(current_link_ids()) ORDER BY id LIMIT 1",
                stored_uuid(&field("namespace_id")),
                stored_uuid(&field("id"))
            )),
            "id",
        ),
        (members_in("SELECT * FROM json_each(current_link_ids())"), "*"),
        (pair(&field("namespace_id"), "json_extract(DISTINCT value, '$.id')"), "value"),
        (pair(&field("namespace_id"), "json_extract(value, '$.id', '$.kind')"), "value"),
        (pair(&field("namespace_id"), "json_extract(value, '$.' || 'id')"), "value"),
        (pair(&field("namespace_id"), "json_extract(json(value), '$.id')"), "value"),
        (pair(&field("namespace_id"), &format!("(SELECT {})", stored_uuid(&field("id")))), "value"),
    ] {
        let error = reverse(&sqlite, &links_paired())
            .expect_err("jsonb_to_recordset answers only the declared fields");
        assert!(
            error.to_string().contains(&format!("{named} ")),
            "the refusal names {named}, got: {error}"
        );
    }
}
