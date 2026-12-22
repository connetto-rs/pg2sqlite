use crate::helpers::{run_translated::run_translated_default, translate::assert_refused};

/// Generated-column trigger gates follow PostgreSQL's timing and assignment
/// matrix.
#[test]
fn generated_column_update_trigger_matches_assignment_matrix() {
    for storage in ["STORED", "VIRTUAL"] {
        for timing in ["BEFORE", "AFTER"] {
            for assignments in ["b = DEFAULT, c = c", "a = 2", "a = 2, b = DEFAULT", "c = 1"] {
                let sql = format!(
                    "CREATE TABLE subject (a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) {storage}, c INTEGER);
                     CREATE TABLE audit (fired INTEGER);
                     CREATE FUNCTION record_trigger() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         INSERT INTO audit VALUES (1);
                         RETURN NEW;
                     END;
                     $$;
                     CREATE TRIGGER generated_update {timing} UPDATE OF b ON subject
                     FOR EACH ROW EXECUTE FUNCTION record_trigger();
                     INSERT INTO subject (a, c) VALUES (1, 0);
                     UPDATE subject SET {assignments};
                     SELECT count(*) FROM audit;"
                );
                if timing == "AFTER" && assignments == "b = DEFAULT, c = c" {
                    assert_refused(&sql, "cannot preserve AFTER UPDATE OF trigger");
                    continue;
                }
                let expected = if timing == "AFTER" && assignments == "c = 1" { "0" } else { "1" };
                assert_eq!(
                    run_translated_default(&sql),
                    vec![Some(expected.into())],
                    "{storage} {timing} {assignments}"
                );
            }
        }
    }
}

/// Creating and dropping a row-level `BEFORE UPDATE` trigger changes generated
/// `AFTER` gates.
#[test]
fn before_update_presence_rebuilds_generated_after_gate() {
    for storage in ["STORED", "VIRTUAL"] {
        for event in ["UPDATE", "UPDATE OF a", "UPDATE OF b", "UPDATE OF c"] {
            for condition in ["", "WHEN (FALSE)"] {
                let sql = format!(
                    "CREATE TABLE subject (a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) {storage}, c INTEGER);
                     CREATE TABLE audit (fired INTEGER);
                     CREATE TABLE before_audit (fired INTEGER);
                     CREATE FUNCTION record_after() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN INSERT INTO audit VALUES (1); RETURN NEW; END; $$;
                     CREATE FUNCTION record_before() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN INSERT INTO before_audit VALUES (1); RETURN NEW; END; $$;
                     CREATE TRIGGER generated_update AFTER UPDATE OF b ON subject
                     FOR EACH ROW EXECUTE FUNCTION record_after();
                     INSERT INTO subject (a, c) VALUES (1, 0);
                     UPDATE subject SET c = 1;
                     CREATE TRIGGER before_update BEFORE {event} ON subject
                     FOR EACH ROW {condition} EXECUTE FUNCTION record_before();
                     UPDATE subject SET c = 2;
                     DROP TRIGGER before_update ON subject;
                     UPDATE subject SET c = 3;
                     SELECT count(*) FROM audit;"
                );
                assert_eq!(
                    run_translated_default(&sql),
                    vec![Some("1".into())],
                    "{storage} {event} {condition}"
                );
            }
        }
    }
}

/// Statement triggers and disabling triggers retain their translation refusals.
#[test]
fn unsupported_trigger_states_are_refused() {
    for event in ["UPDATE", "UPDATE OF a", "UPDATE OF b", "UPDATE OF c", "INSERT"] {
        assert_refused(
            &format!(
                "CREATE TABLE subject (a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) STORED, c INTEGER);
                 CREATE FUNCTION recorder() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
                 CREATE TRIGGER before_update BEFORE {event} ON subject
                 FOR EACH STATEMENT EXECUTE FUNCTION recorder();"
            ),
            "statement trigger has no SQLite equivalent",
        );
    }
    let source =
        "CREATE TABLE subject (a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) STORED, c INTEGER);
         CREATE FUNCTION recorder() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
         CREATE TRIGGER before_update BEFORE UPDATE ON subject
         FOR EACH ROW EXECUTE FUNCTION recorder();
         ALTER TABLE subject DISABLE TRIGGER before_update;";
    assert_refused(source, "DISABLE TRIGGER");
}
