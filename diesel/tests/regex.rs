//! The registered regex matcher's `NULL` answers, its cached pattern and the
//! error it raises for a pattern `PgRegex` refuses.

use diesel::{
    prelude::*,
    sql_types::{Bool, Nullable, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite_diesel::Register;
use pg2sqlite_runtime::RegexFunctions;

#[declare_sql_function]
extern "SQL" {
    /// The matcher [`RegexFunctions::new`] names.
    fn pg_regex_match(text: Nullable<Text>, pattern: Nullable<Text>) -> Nullable<Bool>;
}

#[test]
fn regex_registered_function_preserves_nulls_and_pattern_changes() {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    RegexFunctions::new("pg_regex_match").register(&mut connection).expect("register regex");
    for (text, pattern, expected) in [
        (None, Some("^a$"), None),
        (Some("a"), None, None),
        (None, None, None),
        (Some("a"), Some("^a$"), Some(true)),
        (Some("b"), Some("^a$"), Some(false)),
        (Some("b"), Some("^b$"), Some(true)),
        (Some("a"), Some("^a$"), Some(true)),
    ] {
        let answer: Option<bool> = diesel::select(pg_regex_match(text, pattern))
            .get_result(&mut connection)
            .expect("match regex");
        assert_eq!(answer, expected);
    }
    let error = diesel::select(pg_regex_match(Some("1"), Some(r"\d")))
        .get_result::<Option<bool>>(&mut connection)
        .expect_err("unsupported regex");
    assert!(error.to_string().contains(
        &RegexFunctions::is_match("1", r"\d").expect_err("unsupported regex").to_string()
    ));
}
