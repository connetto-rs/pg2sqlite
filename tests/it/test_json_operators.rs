//! TDD tests for JSON operator handling (Sections 3 and 4).

#![allow(missing_docs)]

use diesel::RunQueryDsl;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

#[test]
fn test_json_access_in_trigger_body() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "
        CREATE TABLE events (id SERIAL PRIMARY KEY, payload JSONB);
        CREATE TABLE event_log (id SERIAL PRIMARY KEY, field_value TEXT);

        CREATE FUNCTION log_field() RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO event_log (field_value) VALUES (NEW.payload->>'type');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE TRIGGER log_field_trigger
        AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION log_field();
    ";

    let translated = BothCatalogs::default()
        .sql(sql)?
        .translate(&crate::helpers::jsonb_functions::with_functions(Pg2SqliteOptions::default()))?
        .into_vec();

    let mut conn = crate::helpers::establish_connection();
    for stmt in &translated {
        diesel::sql_query(stmt.to_string()).execute(&mut conn)?;
    }

    // Insert a row — trigger should fire and log the JSON field
    diesel::sql_query(r#"INSERT INTO events (id, payload) VALUES (1, '{"type":"click"}')"#)
        .execute(&mut conn)?;

    #[derive(diesel::QueryableByName)]
    struct LogRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        field_value: String,
    }

    let rows = diesel::sql_query("SELECT field_value FROM event_log").load::<LogRow>(&mut conn)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].field_value, "click");
    Ok(())
}
