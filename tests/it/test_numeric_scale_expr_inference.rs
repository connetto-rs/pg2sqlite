//! Scale inference over expression shapes: B1–B6, B8.
//!
//! Fixture: `amount NUMERIC(10,2)`, six rows (1.00, 1.00, 1.00, 2.00, 2.50,
//! 1.50) unless a test declares its own.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{catalogs::BothCatalogs, run_translated::run_translated_default};

/// Setup SQL used by most tests in this file.
const SETUP: &str = "
CREATE TABLE t (
    id   INT PRIMARY KEY,
    tag  TEXT NOT NULL,
    amount NUMERIC(10,2) NOT NULL
);
INSERT INTO t VALUES
    (1, 'b', 1.00),
    (2, 'b', 1.00),
    (3, 'b', 1.00),
    (4, 'a', 2.00),
    (5, 'b', 2.50),
    (6, 'a', 1.50);
";

fn refuse(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("should refuse")
        .to_string()
}

/// PostgreSQL picks the scale of `avg` over a NUMERIC from the averaged
/// values, so every reading of one is refused, the rounded and the text one
/// included.
#[test]
fn avg_of_scaled_numeric_is_refused() {
    for probe in [
        "SELECT avg(amount) FROM t;",
        "SELECT round(avg(amount), 2) FROM t;",
        "SELECT avg(amount)::text FROM t;",
        "SELECT avg(amount) OVER () FROM t;",
    ] {
        let error = refuse(&format!("{SETUP} {probe}"));
        assert!(error.contains("averaging NUMERIC"), "{probe}: {error}");
    }
}

/// The averages the refusal leaves alone: an integer column and a NUMERIC
/// cast to a float, which the refusal names as the way out.
#[test]
fn avg_of_integer_or_float_still_answers() {
    let rows = run_translated_default(&format!(
        "{SETUP} SELECT avg(id) = 3.5 AND avg(CAST(amount AS DOUBLE PRECISION)) = 1.5 FROM t;"
    ));
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// A scaled column compared against an unscaled numeric one: PostgreSQL
/// promotes the integer, so `1.50 > 2` is false and `1.50 = 150` is false.
/// The stored minor units make both true unless the other side is brought
/// onto the same scale.
#[test]
fn a_scaled_column_compared_against_an_integer_column() {
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, amount NUMERIC(10,2), n INT);
         INSERT INTO t VALUES (1, 1.50, 2), (2, 1.50, 150);";
    assert_eq!(
        run_translated_default(&format!("{setup}\nSELECT count(*) FROM t WHERE amount > n;")),
        vec![Some("0".to_string())],
        "1.50 is greater than neither 2 nor 150"
    );
    assert_eq!(
        run_translated_default(&format!("{setup}\nSELECT count(*) FROM t WHERE amount = n;")),
        vec![Some("0".to_string())],
        "1.50 equals neither 2 nor 150"
    );
    assert_eq!(
        run_translated_default(&format!(
            "{setup}\nSELECT count(*) FROM t WHERE amount IS DISTINCT FROM n;"
        )),
        vec![Some("2".to_string())],
        "both rows differ"
    );
}

diesel::table! {
    /// The table whose insert fires the guarded trigger.
    log (id) {
        /// Primary key.
        id -> Integer,
    }
}

/// A trigger function body that raises when its condition holds, with
/// `variable` declared inside it and `seeded` stored in the compared column.
fn guarded_log(variable: &str, condition: &str, seeded: &str) -> String {
    format!(
        "CREATE TABLE t (id INT PRIMARY KEY, amount NUMERIC(10,2));
CREATE TABLE log (id INT PRIMARY KEY);
INSERT INTO t VALUES (1, {seeded});
CREATE FUNCTION mark() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE {variable} NUMERIC(10,2) := 1.50;
BEGIN
  IF {condition} THEN
    RAISE EXCEPTION 'hit';
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER mark_log BEFORE INSERT ON log FOR EACH ROW EXECUTE FUNCTION mark();"
    )
}

/// Applies what `pg` translates to, writes a `log` row, and answers the error
/// the trigger raised, or `None` when it let the write through.
fn insert_into_log(pg: &str) -> Option<String> {
    let script = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec()
        .iter()
        .map(|statement| format!("{statement};"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    connection
        .batch_execute("PRAGMA foreign_keys = ON; PRAGMA recursive_triggers = ON;")
        .expect("set the replica pragmas");
    connection.batch_execute(&script).expect("apply the translated script");
    diesel::insert_into(log::table)
        .values(log::id.eq(1))
        .execute(&mut connection)
        .err()
        .map(|error| error.to_string())
}

#[test]
fn qualified_columns_and_bare_variables_retain_their_own_scale() {
    for (name, variable, condition, amount, raises) in [
        (
            "qualified amount matches",
            "amount",
            "EXISTS (SELECT 1 FROM t WHERE t.amount = 1.50)",
            "1.50",
            true,
        ),
        (
            "qualified threshold matches",
            "threshold",
            "EXISTS (SELECT 1 FROM t WHERE t.amount = 1.50)",
            "1.50",
            true,
        ),
        (
            "qualified amount differs",
            "amount",
            "EXISTS (SELECT 1 FROM t WHERE t.amount = 1.50)",
            "2.00",
            false,
        ),
        (
            "qualified threshold differs",
            "threshold",
            "EXISTS (SELECT 1 FROM t WHERE t.amount = 1.50)",
            "2.00",
            false,
        ),
        ("bare amount matches", "amount", "amount = 1.50", "1.50", true),
    ] {
        let result = insert_into_log(&guarded_log(variable, condition, amount));
        if raises {
            let raised = result.unwrap_or_else(|| panic!("{name} must raise"));
            assert!(raised.contains("hit"), "{name} returned {raised}");
        } else {
            assert!(result.is_none(), "{name}");
        }
    }
}
