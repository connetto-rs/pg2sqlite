//! Tests for POSITION and SUBSTRING expression translation.
//!
//! - POSITION(substr IN str) translates to INSTR(str, substr)
//! - SUBSTRING(str FROM pos FOR len) translates to SUBSTR(str, pos, len)

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

mod overlay_schema {
    diesel::table! {
        overlay_samples (id) {
            id -> Integer,
            text_val -> Text,
        }
    }
}

use overlay_schema::overlay_samples;

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = overlay_samples)]
struct OverlaySample {
    id: i32,
    text_val: String,
}

#[derive(Debug, QueryableByName)]
struct OverlayRow {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Text)]
    out_text: String,
}

#[test]
fn overlay_replaces_explicit_or_replacement_length() {
    for (name, expression, inputs, expected) in &[
        (
            "explicit length",
            "OVERLAY(text_val PLACING 'ZZ' FROM 3 FOR 2)",
            &["abcdef", "123456"][..],
            &[(1, "abZZef"), (2, "12ZZ56")][..],
        ),
        (
            "replacement length",
            "OVERLAY(text_val PLACING 'sqlite' FROM 7)",
            &["hello world"][..],
            &[(1, "hello sqlite")][..],
        ),
    ] {
        let input = format!(
            "CREATE TABLE overlay_samples (id INTEGER PRIMARY KEY, text_val TEXT NOT NULL);
            SELECT id, {expression} AS out_text FROM overlay_samples ORDER BY id;"
        );
        let statements = helpers::translate_pg(&input, &Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{name} {error}"));
        let query = helpers::user_statement_of(&statements, "SELECT");
        assert!(!query.to_uppercase().contains("OVERLAY("), "{name} {query}");
        assert!(query.to_uppercase().contains("SUBSTR"), "{name} {query}");
        let mut connection = helpers::apply_ddl(&statements);
        let samples: Vec<_> = inputs
            .iter()
            .enumerate()
            .map(|(index, text)| {
                OverlaySample {
                    id: i32::try_from(index + 1).expect(name),
                    text_val: (*text).to_owned(),
                }
            })
            .collect();
        diesel::insert_into(overlay_samples::table)
            .values(&samples)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("{name} {error}"));
        let rows: Vec<OverlayRow> = diesel::sql_query(query)
            .load(&mut connection)
            .unwrap_or_else(|error| panic!("{name} {error}"));
        assert_eq!(rows.len(), expected.len(), "{name}");
        for (row, (identity, text)) in rows.iter().zip(*expected) {
            assert_eq!(row.id, *identity, "{name}");
            assert_eq!(row.out_text, *text, "{name}");
        }
    }
}
