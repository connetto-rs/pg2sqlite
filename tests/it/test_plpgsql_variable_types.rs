//! A PL/pgSQL variable compares as the type it is declared with.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

diesel::table! {
    /// The table whose insert fires the guarded trigger.
    log (id) {
        /// Primary key.
        id -> Integer,
    }
}

/// A trigger body that raises when `condition` holds, with `declarations`
/// in its `DECLARE` section, `seeded` stored in `t.d` and 1.50 in
/// `t.amount`.
fn guarded_log(declarations: &str, condition: &str, seeded: &str) -> String {
    guarded_script("", declarations, "", condition, seeded)
}

/// [`guarded_log`] with `preamble` defined ahead of the trigger function and
/// `statements` run before the condition is tested. The `sink` table keys on
/// `id` and holds a `NUMERIC(10,3)` `amount`.
fn guarded_script(
    preamble: &str,
    declarations: &str,
    statements: &str,
    condition: &str,
    seeded: &str,
) -> String {
    format!(
        "CREATE TABLE t (id INT PRIMARY KEY, d INTERVAL NOT NULL, amount NUMERIC(10,2) NOT NULL);
CREATE TABLE log (id INT PRIMARY KEY);
CREATE TABLE sink (id INT PRIMARY KEY, amount NUMERIC(10,3));
INSERT INTO t VALUES (1, '{seeded}', 1.50);
{preamble}
CREATE FUNCTION mark() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE {declarations}
BEGIN
  {statements}
  IF {condition} THEN
    RAISE EXCEPTION 'hit';
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER mark_log BEFORE INSERT ON log FOR EACH ROW EXECUTE FUNCTION mark();"
    )
}

/// Whether the trigger `pg` translates to raised on a `log` insert.
fn raises(pg: &str) -> bool {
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
    connection.batch_execute(&script).expect("apply the translated script");
    match diesel::insert_into(log::table).values(log::id.eq(1)).execute(&mut connection) {
        Ok(_) => false,
        Err(error) => {
            assert!(error.to_string().contains("hit"), "unexpected error: {error}");
            true
        }
    }
}

#[test]
fn numeric_assignments_preserve_value_and_round_to_the_target_scale() {
    for &(name, declarations, statements, condition) in &[
        (
            "wider column",
            "v NUMERIC(10,2) := 1.50;",
            "INSERT INTO sink VALUES (1, v);",
            "(SELECT amount FROM sink WHERE id = 1) = 1.5",
        ),
        (
            "narrower column",
            "v NUMERIC(10,3) := 2.125;",
            "UPDATE t SET amount = v WHERE id = 1;",
            "(SELECT amount FROM t WHERE id = 1) = 2.13",
        ),
        (
            "selected column",
            "v NUMERIC(10,3);",
            "SELECT amount INTO v FROM t WHERE id = 1;",
            "v = 1.5",
        ),
        (
            "column default",
            "v NUMERIC(10,3) := (SELECT amount FROM t WHERE id = 1);",
            "",
            "v = 1.5",
        ),
    ] {
        std::panic::catch_unwind(|| {
            assert!(
                raises(&guarded_script("", declarations, statements, condition, "1 day")),
                "{name}"
            );
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

#[test]
fn type_declarations_inherit_column_and_variable_types() {
    for &(name, declarations, condition, seeded, expected) in &[
        ("column greater", "v t.d%TYPE := '2 days';", "v > '10 days'", "9 days", false),
        ("column less", "v t.d%TYPE := '2 days';", "v < '10 days'", "9 days", true),
        (
            "stored less",
            "v t.d%TYPE := '10 days';",
            "(SELECT d FROM t WHERE id = 1) > v",
            "9 days",
            false,
        ),
        (
            "stored greater",
            "v t.d%TYPE := '10 days';",
            "(SELECT d FROM t WHERE id = 1) > v",
            "11 days",
            true,
        ),
        ("variable greater", "w interval; v w%TYPE := '2 days';", "v > '10 days'", "9 days", false),
        ("variable less", "w interval; v w%TYPE := '2 days';", "v < '10 days'", "9 days", true),
    ] {
        std::panic::catch_unwind(|| {
            assert_eq!(raises(&guarded_log(declarations, condition, seeded)), expected, "{name}");
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

/// A `%TYPE` naming no table, no column or no earlier variable is refused,
/// as PostgreSQL refuses the declaration.
#[test]
fn an_unresolved_type_declaration_is_refused() {
    for declarations in ["v nosuch.d%TYPE;", "v t.nosuch%TYPE;", "v w%TYPE;"] {
        let translated = Pg2Sqlite::default()
            .sql(&guarded_log(declarations, "v IS NULL", "1 day"))
            .expect("parse")
            .translate_to_sql(&Pg2SqliteOptions::default());
        let error = translated.err().unwrap_or_else(|| panic!("`{declarations}` translated"));
        assert!(error.to_string().contains("%TYPE"), "unexpected error: {error}");
    }
}
