//! Parity for an `INSERT` check whose subquery reads a row source with a
//! column named like a column of the checked table. PostgreSQL binds the bare
//! name to the row source, the innermost relation holding it.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation};
use rosetta_uuid::Uuid;
use sql_traits::structs::{Deployment, RowField, SessionSetting, SettingValue};
use sqlparser::ast::DataType;

use super::harness::apply_with_seed;
use crate::helpers::postgres as postgres_harness;

const SCHEMA: &str = "
CREATE TABLE shares (id INT PRIMARY KEY, link_namespace_id UUID NOT NULL, link_id UUID NOT NULL);
ALTER TABLE shares ENABLE ROW LEVEL SECURITY;
CREATE POLICY shares_read ON shares FOR SELECT USING (true);
CREATE POLICY shares_insert ON shares FOR INSERT WITH CHECK (
    (link_namespace_id, link_id) IN (
        SELECT namespace_id, id
        FROM jsonb_to_recordset(NULLIF(current_setting('app.link_ids', true), '')::jsonb)
            AS held_link(namespace_id uuid, id uuid)
    )
);
";

const NAMESPACE: &str = "00000000-0000-4000-8000-0000000000a1";
const HELD: &str = "00000000-0000-4000-8000-0000000000b1";
const UNHELD: &str = "00000000-0000-4000-8000-0000000000b2";

const LINKS: &str = r#"[{"namespace_id": "00000000-0000-4000-8000-0000000000a1", "id": "00000000-0000-4000-8000-0000000000b1"}]"#;

mod schema {
    diesel::table! {
        use diesel::sql_types::*;
        use rosetta_uuid::diesel_impls::Uuid;
        shares (id) {
            id -> Integer,
            link_namespace_id -> Uuid,
            link_id -> Uuid,
        }
    }
}

#[declare_sql_function]
extern "SQL" {
    /// PostgreSQL's `set_config`, which sets `name` to `value` for the session.
    fn set_config(
        name: diesel::sql_types::Text,
        value: diesel::sql_types::Text,
        is_local: diesel::sql_types::Bool,
    ) -> diesel::sql_types::Text;
    /// The replica's stand-in for `current_setting('app.link_ids', true)`.
    fn app_link_ids() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

fn options() -> Pg2SqliteOptions {
    let field = |name: &str| RowField { name: name.into(), data_type: DataType::Uuid };
    let links = SessionSetting::value(
        "app.link_ids",
        SettingValue::RowSet { fields: vec![field("namespace_id"), field("id")] },
    )
    .expect("a custom setting name")
    .may_be_unset();
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.link_ids", "app_link_ids"))
        .with_deployment(
            Deployment::new("authenticator", ["app"], [links]).expect("a valid deployment"),
        )
}

/// A session of the `app` role holding [`LINKS`].
fn postgres() -> PgConnection {
    let mut connection = postgres_harness::fresh_database();
    postgres_harness::apply(&mut connection, SCHEMA)
        .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
    postgres_harness::apply(&mut connection, "GRANT SELECT, INSERT ON shares TO app;")
        .unwrap_or_else(|error| panic!("PostgreSQL refused the grant: {error}"));
    for (name, value) in [("app.link_ids", LINKS), ("role", "app")] {
        diesel::select(set_config(name, value, false))
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("set {name}: {error}"));
    }
    connection
}

/// The replica, its setting reading [`LINKS`].
fn sqlite() -> SqliteConnection {
    let translated = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate(&options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    app_link_ids_utils::register_impl(&mut connection, || Some(LINKS.to_owned()))
        .expect("register app_link_ids");
    apply_with_seed(&mut connection, &translated.into_vec(), |_| {});
    connection
}

/// Inserts the share `$id` naming the link `$link_id` of [`NAMESPACE`] on
/// either engine.
macro_rules! insert {
    ($connection:expr, $id:expr, $link_id:expr) => {{
        use schema::shares;
        let uuid = |text: &str| text.parse::<Uuid>().expect("a uuid");
        diesel::insert_into(shares::table)
            .values((
                shares::id.eq($id),
                shares::link_namespace_id.eq(uuid(NAMESPACE)),
                shares::link_id.eq(uuid($link_id)),
            ))
            .execute($connection)
    }};
}

#[test]
fn a_check_binds_a_bare_name_to_the_row_source_holding_it() {
    let mut source = postgres();
    let mut replica = sqlite();
    for (id, link_id, admitted) in [(2, HELD, true), (3, UNHELD, false)] {
        let expected = insert!(&mut source, id, link_id);
        assert_eq!(expected.is_ok(), admitted, "PostgreSQL on share {id}: {expected:?}");
        let answered = insert!(&mut replica, id, link_id);
        assert_eq!(answered.is_ok(), admitted, "SQLite on share {id}: {answered:?}");
    }
}
