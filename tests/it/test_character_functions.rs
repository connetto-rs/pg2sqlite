//! Character argument coercion at function boundaries.

use diesel::{
    prelude::*,
    sql_types::{Nullable, Text},
};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{case_fold_functions, postgres, run_translated::run_translated_with};

#[test]
fn character_function_type_mismatches_are_refused() {
    let mut connection = postgres::fresh_database();
    for (expression, rejection, translation_rejection) in [
        (
            "coalesce('a'::character(3), 1)",
            "cannot be matched",
            "Cannot resolve character argument conversions",
        ),
        (
            "abs('a'::character(3))",
            "does not exist",
            "Cannot resolve character argument conversions",
        ),
        (
            "nullif('a'::character(3), missing_character_input())",
            "does not exist",
            "Cannot resolve character argument conversions",
        ),
        ("nullif('a'::character(3), absent_column)", "does not exist", "does not exist"),
    ] {
        let error = diesel::select(diesel::dsl::sql::<Nullable<Text>>(expression))
            .get_result::<Option<String>>(&mut connection)
            .expect_err("PostgreSQL refuses the incompatible call");
        assert!(error.to_string().contains(rejection), "{expression} {error}");
        let error = Pg2Sqlite::default()
            .sql(&format!("SELECT {expression};"))
            .expect("parse character call")
            .translate(&Pg2SqliteOptions::default())
            .expect_err("unresolved character conversion");
        assert!(error.to_string().contains(translation_rejection), "{expression} {error}");
    }
}

#[test]
fn character_calls_require_the_argument_column_declarations() {
    let mut connection = postgres::fresh_database();
    postgres::apply(
        &mut connection,
        "CREATE TABLE supplied (value TEXT); INSERT INTO supplied VALUES ('a');",
    )
    .expect("PostgreSQL argument table");
    let expression = "(SELECT nullif('a'::character(3), value) FROM supplied)";
    let expected = diesel::select(diesel::dsl::sql::<Nullable<Text>>(expression))
        .get_result::<Option<String>>(&mut connection)
        .expect("PostgreSQL character comparison");
    assert_eq!(expected, None);
    let error = Pg2Sqlite::default()
        .sql("SELECT nullif('a'::character(3), value) FROM supplied")
        .expect("parse character comparison")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the argument declaration is absent");
    assert!(error.to_string().contains("without an inspectable definition"), "{error}");
}

#[test]
fn whole_row_character_calls_refuse_unresolved_conversions() {
    let mut connection = postgres::fresh_database();
    let setup = "CREATE TABLE supplied (value TEXT); INSERT INTO supplied VALUES ('x');";
    postgres::apply(&mut connection, setup).expect("PostgreSQL whole row");
    for (expression, expected) in [
        ("(SELECT concat(supplied.*, 'a'::character(3)) FROM supplied)", "(x)a  "),
        ("concat('a'::character(3), ROW(1, 2))", "a  (1,2)"),
    ] {
        let actual = diesel::select(diesel::dsl::sql::<Nullable<Text>>(expression))
            .get_result::<Option<String>>(&mut connection)
            .expect("PostgreSQL whole-row character call");
        assert_eq!(actual.as_deref(), Some(expected));
        let error = Pg2Sqlite::default()
            .sql(&format!("{setup} SELECT {expression}"))
            .expect("parse whole-row character call")
            .translate(&Pg2SqliteOptions::default())
            .expect_err("unresolved whole-row conversion");
        assert!(
            error.to_string().contains("Cannot resolve character argument conversions"),
            "{expression} {error}"
        );
    }
}

#[test]
fn character_function_arguments_match_postgres() {
    let mut connection = postgres::fresh_database();
    for expression in [
        "upper('a'::character(3))",
        "lower('A'::character(3))",
        "replace('a'::character(3), ' ', 'x')",
        "replace(' a ', ' '::character(2), 'x')",
        "substr('abc'::character(6), 2)",
        "substr('ab'::character(4), 1, 4)",
        "length(substr('ab'::character(4), 1, 4))::text",
        "octet_length(substr('ab'::character(4), 1, 4))::text",
        "trim('x' FROM 'xxa'::character(6))",
        "trim('x'::character(3) FROM 'xxa'::character(6))",
        "trim('x' FROM NULL::character(6))",
        "trim(BOTH 'x' FROM 'xxa'::character(6))",
        "trim(BOTH 'x'::character(3) FROM 'xxa'::character(6))",
        "trim(leading 'x' FROM 'xab'::character(5))",
        "trim(leading 'x'::character(3) FROM 'xab'::character(5))",
        "position('b'::character(3) IN 'abc'::character(5))::text",
        "overlay('abc'::character(5) placing 'x'::character(3) from 2)",
        "length('a'::character(3))::text",
        "char_length('a'::character(3))::text",
        "character_length('ä'::character(3))::text",
        "octet_length('a'::character(3))::text",
        "octet_length('ä'::character(3))::text",
        "concat('a'::character(3), 'x')",
        "concat_ws(' '::character(3), 'a', 'b')",
        "upper(NULL::character(3))",
        "coalesce('a'::character(3), 'b'::text)",
        "greatest('a'::character(3), 'a '::text)",
        "least('a'::character(3), 'b'::text)",
        "nullif('a'::character(3), 'a'::text)",
        "nullif('a'::text, 'a'::character(3))",
        "nullif('a'::character(3), 'a '::varchar)::text",
    ] {
        // Character casts and overload selection require PostgreSQL expression
        // syntax.
        let expected = diesel::select(diesel::dsl::sql::<Nullable<Text>>(expression))
            .get_result::<Option<String>>(&mut connection)
            .expect("PostgreSQL character function");
        assert_eq!(
            run_translated_with(
                &format!("SELECT {expression} AS value;"),
                &case_fold_functions::with_functions(Pg2SqliteOptions::default()),
            ),
            vec![expected],
            "{expression}",
        );
    }
}

#[test]
fn positional_character_arguments_follow_declared_parameter_types() {
    let mut connection = postgres::fresh_database();
    let setup = "CREATE FUNCTION surround(suffix TEXT, value TEXT DEFAULT 'x') RETURNS TEXT
                 LANGUAGE SQL IMMUTABLE AS $$ SELECT value || suffix $$;";
    postgres::apply(&mut connection, setup).expect("PostgreSQL function");
    for expression in ["surround('!', 'a'::character(3))", "surround('!'::character(3))"] {
        // Character casts require PostgreSQL expression syntax.
        let expected = diesel::select(diesel::dsl::sql::<Nullable<Text>>(expression))
            .get_result::<Option<String>>(&mut connection)
            .expect("PostgreSQL positional character argument");
        assert_eq!(
            run_translated_with(
                &format!("{setup} SELECT {expression} AS value;"),
                &case_fold_functions::with_functions(Pg2SqliteOptions::default()),
            ),
            vec![expected],
            "{expression}",
        );
    }
}
