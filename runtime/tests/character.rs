//! Character assignment coercion.

use diesel::{
    prelude::*,
    sql_types::{BigInt, Nullable, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite_runtime::{CharacterError, CharacterFunctions};

#[declare_sql_function]
extern "SQL" {
    /// Applies character assignment coercion.
    fn pg_character(value: Nullable<Text>, length: BigInt) -> Nullable<Text>;
}

#[test]
fn character_assignment_errors_preserve_postgres_sqlstates() {
    for length in [0, 10_485_761] {
        let error = CharacterFunctions::normalize("a", length).expect_err("invalid width");
        assert_eq!(error, CharacterError::InvalidLength);
        assert_eq!(error.sqlstate(), "22023");
    }
    let error = CharacterFunctions::normalize("abcd", 3).expect_err("nonspace overflow");
    assert_eq!(error, CharacterError::Overflow { length: 3 });
    assert_eq!(error.sqlstate(), "22001");
}

#[test]
fn character_assignment_rejects_negative_widths() {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    CharacterFunctions::new("pg_character").register(&mut connection).expect("register");
    let error = diesel::select(pg_character(Some("a"), -1))
        .get_result::<Option<String>>(&mut connection)
        .expect_err("negative width");
    assert!(error.to_string().contains("invalid length for type character"));
}

#[test]
fn character_assignment_preserves_postgres_values() {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    CharacterFunctions::new("pg_character").register(&mut connection).expect("register");
    for (input, length, expected) in [
        (Some("ab"), 3, Some("ab ")),
        (Some("abc   "), 3, Some("abc")),
        (Some("äö"), 3, Some("äö ")),
        (Some("äö  "), 2, Some("äö")),
        (Some(""), 1, Some(" ")),
        (None, 3, None),
    ] {
        let actual: Option<String> = diesel::select(pg_character(input, length))
            .get_result(&mut connection)
            .expect("coerce character");
        assert_eq!(actual.as_deref(), expected);
    }
    let error = diesel::select(pg_character(Some("abcd"), 3))
        .get_result::<Option<String>>(&mut connection)
        .expect_err("nonspace overflow");
    assert!(error.to_string().contains("value too long for type character(3)"));
}
