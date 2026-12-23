#![allow(missing_docs)]
//! Finding 1: maintenance trigger must fire when the user updates the
//! maintenance column itself and must not recurse.
//! Finding 6: non-maintenance BEFORE/AFTER triggers sharing an event and
//! timing fire in PostgreSQL's name order, and the constructs that cannot
//! share one SQLite trigger are refused by name.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

const BUMP_TAG_SCHEMA: &str = "
    CREATE TABLE mut (id INT PRIMARY KEY, tag TEXT);
    CREATE FUNCTION bump_tag() RETURNS trigger AS $$
    BEGIN
        NEW.tag := NEW.tag || '!';
        RETURN NEW;
    END;
    $$ LANGUAGE plpgsql;
    CREATE TRIGGER mut_bump BEFORE UPDATE ON mut FOR EACH ROW EXECUTE FUNCTION bump_tag();
";

fn refusal(sql: &str) -> String {
    BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("must be refused")
        .to_string()
}

const LOGGING_FUNCTIONS: &str = "
    CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT);
    CREATE TABLE t_log (seq SERIAL PRIMARY KEY, marker TEXT);
    CREATE FUNCTION log_one() RETURNS trigger AS $$
    BEGIN INSERT INTO t_log (marker) VALUES ('one'); RETURN NULL; END;
    $$ LANGUAGE plpgsql;
    CREATE FUNCTION log_two() RETURNS trigger AS $$
    BEGIN INSERT INTO t_log (marker) VALUES ('two'); RETURN NULL; END;
    $$ LANGUAGE plpgsql;
";

/// SQLite fires BEFORE triggers in no documented order, so a BEFORE slot cannot
/// record which UPDATE OF lists an UPDATE named ahead of its merged trigger.
#[test]
fn shared_before_update_triggers_with_different_columns_refused() {
    let message = refusal(&format!(
        "{LOGGING_FUNCTIONS}
         CREATE TRIGGER t_one BEFORE UPDATE OF a ON t FOR EACH ROW EXECUTE FUNCTION log_one();
         CREATE TRIGGER t_two BEFORE UPDATE OF b ON t FOR EACH ROW EXECUTE FUNCTION log_two();"
    ));
    assert!(message.contains("UPDATE OF"), "got: {message}");
}

#[test]
fn deferred_trigger_assignments_refuse_ordering_dependencies() {
    let cases: &[(&str, &str, &str)] = &[
("a_later_trigger_reading_an_assigned_field_is_refused", &format!(
        "{BUMP_TAG_SCHEMA}
         CREATE FUNCTION veto_untagged() RETURNS trigger AS $$
         BEGIN IF NEW.tag IS NULL THEN RETURN NULL; END IF; RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER mut_veto BEFORE UPDATE ON mut FOR EACH ROW EXECUTE FUNCTION veto_untagged();"
    ), "`mut_veto` reads NEW.tag, which `mut_bump` assigns"),
("a_later_writer_of_a_table_the_assignment_reads_is_refused", 
        "CREATE TABLE mut (id INT PRIMARY KEY, tag TEXT);
         CREATE TABLE mut_log (seq SERIAL PRIMARY KEY, id INT);
         CREATE FUNCTION count_tag() RETURNS trigger AS $$
         BEGIN NEW.tag := (SELECT count(*) FROM mut_log)::TEXT; RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE FUNCTION log_mut() RETURNS trigger AS $$
         BEGIN INSERT INTO mut_log (id) VALUES (NEW.id); RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER mut_count BEFORE INSERT ON mut FOR EACH ROW EXECUTE FUNCTION count_tag();
         CREATE TRIGGER mut_log BEFORE INSERT ON mut FOR EACH ROW EXECUTE FUNCTION log_mut();", "`mut_log` may write a table, and `mut_count`"),
("two_triggers_assigning_one_field_are_refused", &format!(
        "{BUMP_TAG_SCHEMA}
         CREATE FUNCTION fix_tag() RETURNS trigger AS $$
         BEGIN NEW.tag := 'fixed'; RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER mut_fix BEFORE UPDATE ON mut FOR EACH ROW EXECUTE FUNCTION fix_tag();"
    ), "`mut_bump` and `mut_fix` both assign NEW.tag")
];
    for &(name, sql, expected) in cases {
        let message = refusal(sql);
        assert!(message.contains(expected), "{name} {message}");
    }
}
