//! PostgreSQL character types, which SQLite stores as TEXT.
//!
//! Measured on PostgreSQL 16 before implementing. A value longer than the
//! declared length is refused with `value too long for type character
//! varying(5)`, so the length is enforced and not a hint. `CHAR(3)` holding
//! `'a'` occupies three octets while `length()` reports 1, which is the blank
//! padding SQLite cannot reproduce. Bare `CHAR` is `character` with a maximum
//! length of 1. `VARCHAR(5 OCTETS)` is a syntax error, so the octet unit
//! cannot arrive from PostgreSQL.

use diesel::{RunQueryDsl, SqliteConnection};
use pg2sqlite::{
    prelude::Pg2SqliteOptions,
    warnings::{DowngradeLocation, TranslationWarning},
};

use crate::{helpers, helpers::catalogs::BothCatalogs};

#[derive(diesel::QueryableByName)]
struct ColumnInfo {
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    declared: String,
}

/// The declared SQLite type of every column of `table` but `id`.
fn declared_types(connection: &mut SqliteConnection, table: &str) -> Vec<(String, String)> {
    // A pragma has no diesel DSL form, so the column types are read as text.
    diesel::sql_query(format!(
        "SELECT name, type AS declared FROM pragma_table_info('{table}') WHERE name <> 'id'"
    ))
    .load::<ColumnInfo>(connection)
    .expect("pragma should read")
    .into_iter()
    .map(|column| (column.name, column.declared))
    .collect()
}

#[test]
fn every_character_spelling_is_stored_as_text() {
    let mut connection = helpers::apply_default(
        "CREATE TABLE names (
             id INT PRIMARY KEY,
             a CHAR,
             b CHAR(3),
             c CHARACTER,
             d CHARACTER(3),
             e VARCHAR,
             f VARCHAR(5),
             g CHARACTER VARYING,
             h CHARACTER VARYING(9)
         );",
    )
    .expect("apply");

    let declared = declared_types(&mut connection, "names");
    assert_eq!(declared.len(), 8, "every column should reach the table");
    for (name, declared) in declared {
        assert_eq!(declared, "TEXT", "{name} should be stored as TEXT");
    }
}

/// PostgreSQL refuses a value longer than the declared length, so the emitted
/// column carries a bound rather than dropping the limit.
#[test]
fn a_declared_length_is_enforced_by_the_emitted_column() {
    let mut connection = helpers::apply_default(
        "CREATE TABLE names (id INT PRIMARY KEY, short VARCHAR(5), padded CHAR(3));",
    )
    .expect("apply");

    let fits = diesel::sql_query("INSERT INTO names (id, short) VALUES (1, 'abcde')")
        .execute(&mut connection);
    assert!(fits.is_ok(), "a value of exactly the declared length fits: {fits:?}");

    let overflows = diesel::sql_query("INSERT INTO names (id, short) VALUES (2, 'abcdef')")
        .execute(&mut connection);
    assert!(overflows.is_err(), "a longer value must be refused, as PostgreSQL refuses it");

    let padded_overflows = diesel::sql_query("INSERT INTO names (id, padded) VALUES (3, 'abcd')")
        .execute(&mut connection);
    assert!(padded_overflows.is_err(), "the same bound applies to a blank padded column");
}

/// Bare `VARCHAR` has no declared length, so there is no bound to enforce and
/// any value fits. This passes before the change too.
#[test]
fn an_undeclared_length_bounds_nothing() {
    let mut connection =
        helpers::apply_default("CREATE TABLE names (id INT PRIMARY KEY, any_length VARCHAR);")
            .expect("apply");

    let inserted =
        diesel::sql_query("INSERT INTO names (id, any_length) VALUES (1, 'as long as you like')")
            .execute(&mut connection);
    assert!(inserted.is_ok(), "an unbounded column takes any length: {inserted:?}");
}

/// The warnings a translation of `pg` records.
fn warnings(pg: &str) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(pg)
        .expect("script should parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("script should translate")
        .warnings
}

#[test]
fn character_padding_warnings_identify_only_fixed_width_columns() {
    for (spellings, column, padded) in &[
        (&["CHAR", "CHAR(3)", "CHARACTER", "CHARACTER(3)"][..], "padded", true),
        (
            &["VARCHAR", "VARCHAR(5)", "CHARACTER VARYING", "CHARACTER VARYING(9)", "TEXT"][..],
            "varying",
            false,
        ),
    ] {
        for spelling in *spellings {
            let reported =
                warnings(&format!("CREATE TABLE names (id INT PRIMARY KEY, {column} {spelling});"));
            if *padded {
                assert!(
                    reported.iter().any(|warning| {
                        matches!(warning, TranslationWarning::LossyDowngrade {
                        location: DowngradeLocation::Column { table, column }, ..
                    } if table == "names" && column == "padded")
                    }),
                    "{spelling} {reported:?}"
                );
            } else {
                assert!(
                    !reported.iter().any(|warning| {
                        matches!(warning, TranslationWarning::LossyDowngrade { .. })
                    }),
                    "{spelling} {reported:?}"
                );
            }
        }
    }
}
