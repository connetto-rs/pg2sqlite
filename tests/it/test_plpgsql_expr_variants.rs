//! Tests for PL/pgSQL transform_expr missing variant recursion (GROUP F).
//!
//! F1: Collate, Position, Ceil/Floor arms missing from catch-all
//! F2: AtTimeZone only recurses timestamp, not time_zone

use helpers::translate_sql;
use pg2sqlite::prelude::UuidRepresentation;

use crate::helpers;

/// Renamed from `plpgsql_at_time_zone_time_zone_field_transformed`, which
/// asserted only that `gen_random_uuid` was translated. The zone operand is
/// always a literal, so recursing into it changes nothing observable, but the
/// operator itself is observable and is what this now checks.
#[test]
fn plpgsql_at_time_zone_is_transformed() {
    // `NOW() AT TIME ZONE 'UTC'` and the `::TEXT` cast over the variable
    // settle only when the request's TimeZone is, so the translation runs on
    // the UTC deployment the value was measured under.
    let options =
        helpers::deployment::utc_request().with_uuid_representation(UuidRepresentation::Blob);
    let sql = r#"
        CREATE ROLE app;
        CREATE TABLE t (id BLOB PRIMARY KEY, ts TEXT);
        CREATE OR REPLACE FUNCTION tz_fn() RETURNS TRIGGER AS $$
        DECLARE
            my_ts TIMESTAMP;
        BEGIN
            my_ts := NOW() AT TIME ZONE 'UTC';
            INSERT INTO t (id, ts) VALUES (gen_random_uuid(), my_ts::TEXT);
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER tz_trigger BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tz_fn();
        "#;
    let sql_str = translate_sql(sql, &options).unwrap();
    let lower = sql_str.to_lowercase();

    assert!(
        !lower.contains("at time zone"),
        "AT TIME ZONE has no SQLite equivalent and must not survive: {sql_str}"
    );
    assert!(
        sql_str.contains("datetime(substr(strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now'), 1, 19)) || rtrim(rtrim(replace(substr(strftime('%Y-%m-%d %H:%M:%f000+00:00', 'now'), 20, 7), '+00:00', ''), '0'), '.'))"),
        "NOW() AT TIME ZONE 'UTC' should read the fraction into local text: {sql_str}"
    );
    assert!(
        !lower.contains("gen_random_uuid"),
        "gen_random_uuid should be translated in trigger with AT TIME ZONE: {sql_str}"
    );
    // Execute the emitted DDL to prove real SQLite accepts the translated
    // schema.
    let stmts = helpers::translate_pg(sql, &options).unwrap();
    helpers::apply_bare_statements(&stmts);
}
