//! Explicit variable-length character casts.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::run_translated::run_translated_with;

#[test]
fn explicit_varchar_cast_truncates_literals_by_character() {
    for (expression, expected) in [
        ("'writer'::varchar(3)", Some("wri")),
        ("CAST('writer' AS character varying(3))", Some("wri")),
        ("'ab'::varchar(3)", Some("ab")),
        ("NULL::varchar(3)", None),
        ("'äöüß'::varchar(2)", Some("äö")),
        ("'writer'::varchar", Some("writer")),
        ("true::varchar(3)", Some("tru")),
    ] {
        assert_eq!(
            run_translated_with(&format!("SELECT {expression};"), &Pg2SqliteOptions::default(),),
            vec![expected.map(str::to_owned)],
            "{expression}"
        );
    }
}

#[test]
fn explicit_varchar_cast_truncates_each_column_value() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE words (id INT PRIMARY KEY, word TEXT);
             INSERT INTO words VALUES (1, 'writer'), (2, 'ab'), (3, NULL), (4, 'äöüß');
             SELECT word::varchar(3) FROM words ORDER BY id;",
            &Pg2SqliteOptions::default(),
        ),
        vec![Some("wri".to_owned()), Some("ab".to_owned()), None, Some("äöü".to_owned())]
    );
}

#[test]
fn explicit_varchar_cast_truncates_numeric_text() {
    assert_eq!(
        run_translated_with(
            "CREATE TABLE amounts (id INT PRIMARY KEY, amount NUMERIC(4, 2));
             INSERT INTO amounts VALUES (1, 12.34);
             SELECT amount::varchar(4) FROM amounts;",
            &Pg2SqliteOptions::default(),
        ),
        vec![Some("12.3".to_owned())]
    );
}
