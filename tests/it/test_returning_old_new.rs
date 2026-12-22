//! Row versions in `RETURNING` expressions.

use crate::helpers::{
    run_translated::{run_translated_default, run_translated_utc},
    translate::assert_refused,
};

/// `DELETE` has no new row.
#[test]
fn returning_old_new_delete_new() {
    assert_eq!(
        run_translated_default(
            "CREATE TABLE base (id INTEGER PRIMARY KEY, name TEXT, score INTEGER);
             INSERT INTO base VALUES (2, 'b', 6);
             DELETE FROM base RETURNING new.score;"
        ),
        vec![None],
    );
}

/// An upsert returns the written row and refuses the pre-conflict row.
#[test]
fn returning_old_new_upsert() {
    let setup = "CREATE TABLE base (id INTEGER PRIMARY KEY, name TEXT, score INTEGER);
                 INSERT INTO base VALUES (2, 'b', 6);";
    for (identifier, expected) in [(2, "9"), (3, "9")] {
        let statement = format!(
            "{setup} INSERT INTO base VALUES ({identifier}, 'b', 9)
             ON CONFLICT (id) DO UPDATE SET score = excluded.score RETURNING new.score;"
        );
        assert_eq!(run_translated_default(&statement), vec![Some(expected.to_owned())]);
    }
    for returned in ["old.score", "old.*", "old"] {
        assert_refused(
            &format!(
                "{setup} INSERT INTO base VALUES (2, 'b', 9)
                ON CONFLICT (id) DO UPDATE SET score = excluded.score RETURNING {returned};"
            ),
            "SQLite's RETURNING sees only the row after the write",
        );
    }
}

/// Row version names remain ordinary declared column names.
#[test]
fn returning_old_new_column_names() {
    for name in ["old", "new"] {
        assert_eq!(
            run_translated_default(&format!(
                "CREATE TABLE base (id INTEGER PRIMARY KEY, old INTEGER, new INTEGER);
                 INSERT INTO base VALUES (2, 70, 80);
                 UPDATE base SET id = 3 RETURNING {name};"
            )),
            vec![Some(if name == "old" { "70" } else { "80" }.to_owned())],
        );
    }
}

/// Qualified row stars preserve each version's columns.
#[test]
fn returning_old_new_stars() {
    for (statement, expected) in [
        ("INSERT INTO base VALUES (2, 'b', 6) RETURNING new.*", Some("2")),
        ("INSERT INTO base VALUES (2, 'b', 6) RETURNING old.*", None),
        ("UPDATE base SET score = 8 RETURNING new.*", Some("1")),
        ("DELETE FROM base RETURNING old.*", Some("1")),
        ("DELETE FROM base RETURNING new.*", None),
    ] {
        let rows = run_translated_default(&format!(
            "CREATE TABLE base (id INTEGER PRIMARY KEY, name TEXT, score INTEGER);
             INSERT INTO base VALUES (1, 'a', 5); {statement};"
        ));
        assert_eq!(rows, vec![expected.map(str::to_owned)]);
    }
}

/// A row version names the target column beside an auxiliary column of the same
/// name.
#[test]
fn returning_old_new_auxiliary_columns() {
    let setup = "CREATE TABLE base (id INTEGER PRIMARY KEY, score INTEGER);
                 CREATE TABLE other (id INTEGER PRIMARY KEY, score INTEGER);
                 INSERT INTO base VALUES (2, 6); INSERT INTO other VALUES (2, 33);";
    for statement in [
        "UPDATE base AS target SET score = 8 FROM other WHERE target.id = other.id RETURNING new.score",
        "DELETE FROM base AS target USING other WHERE target.id = other.id RETURNING old.score",
    ] {
        let expected = if statement.starts_with("UPDATE") { "8" } else { "6" };
        assert_eq!(
            run_translated_default(&format!("{setup} {statement};")),
            vec![Some(expected.to_owned())],
        );
    }
}

/// A row version star includes only the target beside auxiliary relations.
#[test]
fn returning_old_new_auxiliary_stars() {
    let setup = "CREATE TABLE base (id INTEGER PRIMARY KEY, score INTEGER);
                 CREATE TABLE other (id INTEGER PRIMARY KEY, score INTEGER);
                 INSERT INTO base VALUES (2, 6); INSERT INTO other VALUES (2, 33);";
    for statement in [
        "UPDATE base AS target SET score = 8 FROM other WHERE target.id = other.id RETURNING new.*",
        "DELETE FROM base AS target USING other WHERE target.id = other.id RETURNING old.*",
    ] {
        assert_eq!(
            run_translated_default(&format!("{setup} {statement};")),
            vec![Some("2".to_owned())],
        );
    }
}

/// Nested columns named `old` and `new` retain their local bindings.
#[test]
fn returning_old_new_nested_column_names() {
    for (name, expected) in [("old", "70"), ("new", "80")] {
        assert_eq!(
            run_translated_default(&format!(
                "CREATE TABLE base (score INTEGER);
                 CREATE TABLE other (old INTEGER, new INTEGER);
                 INSERT INTO base VALUES (6); INSERT INTO other VALUES (70, 80);
                 UPDATE base SET score = 7 RETURNING (SELECT {name} FROM other);"
            )),
            vec![Some(expected.to_owned())],
        );
    }
}

/// An insertion alias leaves the implicit new row available.
#[test]
fn returning_insert_alias() {
    assert_eq!(
        run_translated_default(
            "CREATE TABLE base (score INTEGER);
             INSERT INTO base AS inserted VALUES (6) RETURNING new.score;",
        ),
        vec![Some("6".to_owned())],
    );
}

/// A parenthesized absent row is null.
#[test]
fn returning_absent_whole_row() {
    for returned in ["(old.*)", "old"] {
        assert_eq!(
            run_translated_default(&format!(
                "CREATE TABLE base (score INTEGER);
                 INSERT INTO base VALUES (7) RETURNING {returned};"
            )),
            vec![None],
        );
    }
}

/// Available composite rows require a translation-time refusal.
#[test]
fn returning_current_whole_row() {
    for returned in ["(new.*)", "new", "row_to_json(new.*)"] {
        assert_refused(
            &format!(
                "CREATE TABLE base (score INTEGER);
                 INSERT INTO base VALUES (6);
                 UPDATE base SET score = score + 1 RETURNING {returned};"
            ),
            "whole row cannot be translated",
        );
    }
}

/// Nested queries preserve the current row and their own table bindings.
#[test]
fn returning_nested_queries() {
    for returned in [
        "(SELECT (SELECT new.score))",
        "(SELECT new.score FROM (SELECT score FROM base) AS nested)",
    ] {
        assert_eq!(
            run_translated_default(&format!(
                "CREATE TABLE base (score INTEGER); INSERT INTO base VALUES (6);
                 UPDATE base SET score = 8 RETURNING {returned};"
            )),
            vec![Some("8".to_owned())],
        );
    }
}

/// Keyword functions remain available in a returned expression.
#[test]
fn returning_keyword_function() {
    assert_eq!(
        run_translated_utc(
            "CREATE TABLE base (score INTEGER); INSERT INTO base VALUES (6);
             UPDATE base SET score = 11 RETURNING (CURRENT_DATE IS NOT NULL)::INTEGER;",
        ),
        vec![Some("1".to_owned())],
    );
}

/// Converting an absent row to `JSON` still requires row conversion support.
#[test]
fn returning_absent_row_to_json() {
    assert_refused(
        "CREATE TABLE base (score INTEGER);
         INSERT INTO base VALUES (7) RETURNING row_to_json(old.*);",
        "row_to_json() is not available",
    );
}

/// Expanding an absent row requires the target's column definitions.
#[test]
fn returning_absent_star_without_schema() {
    for returned in ["old.*", "(SELECT old.*)"] {
        crate::helpers::translate::assert_refused_parserdb(
            &format!("INSERT INTO base VALUES (7) RETURNING {returned};"),
            "requires the target table definition",
        );
    }
}

/// An unsupported `XML` input conversion is refused inside a returned query.
#[test]
fn returning_xml_source() {
    assert_refused(
        "CREATE TABLE base (score INTEGER); INSERT INTO base VALUES (6);
         UPDATE base SET score = 7
         RETURNING (SELECT new.score FROM XMLTABLE(
             '/root' PASSING XMLPARSE(DOCUMENT '<root/>')
             COLUMNS marker INTEGER PATH '1'
         ) AS expanded);",
        "xmlparse()",
    );
}
