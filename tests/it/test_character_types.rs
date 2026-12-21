//! PostgreSQL character storage.

use diesel::{RunQueryDsl, SqliteConnection};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::{DowngradeLocation, TranslationWarning},
};

use crate::helpers;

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

/// A length is a bound, not a requirement, so a shorter value is accepted.
#[test]
fn a_shorter_value_is_still_accepted() {
    let mut connection =
        helpers::apply_default("CREATE TABLE names (id INT PRIMARY KEY, short VARCHAR(5));")
            .expect("apply");

    let inserted = diesel::sql_query("INSERT INTO names (id, short) VALUES (1, 'ab')")
        .execute(&mut connection);
    assert!(inserted.is_ok(), "a shorter value fits: {inserted:?}");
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
    Pg2Sqlite::default()
        .sql(pg)
        .expect("script should parse")
        .translate_with_report(&helpers::character_functions::with_functions(
            Pg2SqliteOptions::default(),
        ))
        .expect("script should translate")
        .warnings
}

#[test]
fn character_normalization_refuses_declared_object_collisions() {
    for verb in ["insert", "update"] {
        let script = format!(
            "CREATE TABLE names_pg2sqlite_character_{verb} (id INTEGER PRIMARY KEY);
             CREATE TABLE names (id INTEGER PRIMARY KEY, value CHARACTER(3));"
        );
        let mut connection = helpers::postgres::fresh_database();
        helpers::postgres::apply(&mut connection, &script).expect("PostgreSQL distinct tables");
        let error = Pg2Sqlite::default()
            .sql(&script)
            .expect("parse colliding names")
            .translate_with_report(&helpers::character_functions::with_functions(
                Pg2SqliteOptions::default(),
            ))
            .expect_err("normalization must preserve declared objects");
        assert!(matches!(error, pg2sqlite::errors::Error::TranslationRefusal(_)));
        assert!(error.to_string().contains("conflicts with a declared object"));
    }
}

#[test]
fn overlong_character_defaults_are_refused() {
    let script = "CREATE TABLE names (
                      id INTEGER PRIMARY KEY,
                      value CHARACTER(2) DEFAULT 'abc'
                  );
                  INSERT INTO names (id) VALUES (1);";
    let mut connection = helpers::postgres::fresh_database();
    assert!(helpers::postgres::apply(&mut connection, script).is_err());
    let error = Pg2Sqlite::default()
        .sql(script)
        .expect("parse overlong default")
        .translate_with_report(&helpers::character_functions::with_functions(
            Pg2SqliteOptions::default(),
        ))
        .expect_err("character default exceeds its declared width");
    assert!(matches!(error, pg2sqlite::errors::Error::TranslationRefusal(_)));
}

#[test]
fn padded_spellings_preserve_character_storage() {
    for spelling in ["CHAR", "CHAR(3)", "CHARACTER", "CHARACTER(3)"] {
        let reported =
            warnings(&format!("CREATE TABLE names (id INT PRIMARY KEY, padded {spelling});"));
        assert!(
            !reported.iter().any(|warning| {
                matches!(
                    warning,
                    TranslationWarning::LossyDowngrade {
                        location: DowngradeLocation::Column { table, column },
                        ..
                    } if table == "names" && column == "padded"
                )
            }),
            "{spelling} unexpectedly reports a character downgrade, got {reported:?}"
        );
    }
}

/// Guards the report from firing on a type that is not blank padded. Only
/// `CHAR` pads, so `VARCHAR` and `CHARACTER VARYING` must stay quiet, and
/// dropping a length nobody declared is not a loss either.
#[test]
fn a_varying_length_reports_no_padding_loss() {
    for spelling in ["VARCHAR", "VARCHAR(5)", "CHARACTER VARYING", "CHARACTER VARYING(9)", "TEXT"] {
        let reported =
            warnings(&format!("CREATE TABLE names (id INT PRIMARY KEY, varying {spelling});"));
        assert!(
            !reported
                .iter()
                .any(|warning| matches!(warning, TranslationWarning::LossyDowngrade { .. })),
            "{spelling} is not blank padded and must not report a downgrade, got {reported:?}"
        );
    }
}
