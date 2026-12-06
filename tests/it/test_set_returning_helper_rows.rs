//! A set-returning SQL helper running as its caller, called in `FROM` with a
//! column of an enclosing query, translates as the rows of its body, the
//! `parity_set_returning_helpers` gauntlet checking them against PostgreSQL.
//! A body or a call whose translation would read the arguments elsewhere
//! than PostgreSQL does is refused.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::Deployment;

use crate::helpers;

const RUNS: &str = "
CREATE ROLE postgres;
CREATE ROLE app;
CREATE TABLE runs (id INTEGER PRIMARY KEY, note TEXT, measured INTEGER NOT NULL, target INTEGER NOT NULL);
CREATE TABLE links (id INTEGER PRIMARY KEY, run_id INTEGER);
GRANT SELECT, INSERT ON runs, links TO app;
";

/// A view reading the deviations of each run.
const DEVIATING: &str = "
CREATE VIEW deviating AS SELECT run.id FROM runs run
  WHERE EXISTS (SELECT 1 FROM run_deviations(run.id));
";

/// The body of `run_deviations`, which names its own `run` as the caller's
/// argument does.
const BODY: &str = "SELECT 'measured'::text FROM runs run WHERE run.id = checked_run_id AND run.measured <> run.target";

fn options() -> Pg2SqliteOptions {
    let deployment = Deployment::new("postgres", ["app"], []).expect("a valid deployment");
    Pg2SqliteOptions::default().with_deployment(deployment).with_acting_role("app")
}

/// `run_deviations` declared with `attributes` over `body`.
fn deviations(attributes: &str, body: &str) -> String {
    format!(
        "CREATE FUNCTION run_deviations(checked_run_id INTEGER) RETURNS SETOF TEXT \
         LANGUAGE sql {attributes} AS $$ {body} $$;"
    )
}

/// The refusal translating `helper` and then `caller` over [`RUNS`].
fn refusal(helper: &str, caller: &str) -> String {
    match helpers::translate_pg(&format!("{RUNS}{helper}{caller}"), &options()) {
        Ok(script) => panic!("translated where a refusal was due:\n{}", script.join("\n")),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_volatile_helper_is_refused() {
    let error = refusal(&deviations("VOLATILE", BODY), DEVIATING);
    assert!(error.contains("run_deviations()") && error.contains("is VOLATILE"), "{error}");
}

#[test]
fn a_body_of_two_statements_is_refused() {
    let error = refusal(&deviations("STABLE", "SELECT 'a'::text; SELECT 'b'::text"), DEVIATING);
    assert!(error.contains("has a body of other than one query"), "{error}");
}

/// SQLite reads the arguments only from a select's FROM list, so a body
/// reading a parameter in a LIMIT, a VALUES list or inside one of its FROM
/// items has nowhere to read it from.
#[test]
fn a_parameter_the_selects_of_the_body_cannot_reach_is_refused() {
    let limited = refusal(
        &deviations("STABLE", "SELECT 'measured'::text FROM runs LIMIT checked_run_id"),
        DEVIATING,
    );
    assert!(limited.contains("outside the SELECT lists"), "{limited}");
    let values = refusal(
        &deviations(
            "STABLE",
            "SELECT 'measured'::text FROM runs run WHERE run.id = checked_run_id \
             UNION VALUES ((SELECT run.note FROM runs run WHERE run.id = checked_run_id))",
        ),
        DEVIATING,
    );
    assert!(values.contains("outside the SELECT lists"), "{values}");
    let derived = refusal(
        &deviations(
            "STABLE",
            "SELECT kind FROM (SELECT 'measured'::text AS kind FROM runs run \
             WHERE run.id = checked_run_id) deviation",
        ),
        DEVIATING,
    );
    assert!(derived.contains("in an item of a FROM list"), "{derived}");
    let right = refusal(
        &deviations(
            "STABLE",
            "SELECT 'linked'::text FROM runs run RIGHT JOIN links link ON link.run_id = run.id \
             WHERE link.run_id = checked_run_id",
        ),
        DEVIATING,
    );
    assert!(right.contains("joining RIGHT or FULL"), "{right}");
    let limited_with = refusal(
        &deviations(
            "STABLE",
            "WITH measured AS (SELECT run.note FROM runs run LIMIT checked_run_id) \
             SELECT measured.note FROM measured",
        ),
        DEVIATING,
    );
    assert!(limited_with.contains("outside the SELECT lists"), "{limited_with}");
}

/// SQLite resolves the names in the caller's arguments where a `WITH` query
/// reading them is read, so a body reading one inside a subquery of a select
/// with FROM items or column aliases, as the `run` and `kind` here, would
/// resolve them against those.
#[test]
fn a_with_query_reading_a_parameter_read_where_the_body_names_resolve_is_refused() {
    let measured = "WITH measured AS (SELECT run.id FROM runs run \
                    WHERE run.id = checked_run_id AND run.measured <> run.target) ";
    let beside = refusal(
        &deviations(
            "STABLE",
            &format!(
                "{measured}SELECT 'measured'::text FROM runs run \
                 WHERE EXISTS (SELECT 1 FROM measured WHERE measured.id = run.id)"
            ),
        ),
        DEVIATING,
    );
    assert!(beside.contains("reads a WITH query reading a parameter"), "{beside}");
    let aliased = refusal(
        &deviations(
            "STABLE",
            &format!(
                "{measured}SELECT deviation.kind FROM \
                 (SELECT 'measured'::text AS kind WHERE EXISTS (SELECT 1 FROM measured)) deviation"
            ),
        ),
        DEVIATING,
    );
    assert!(aliased.contains("reads a WITH query reading a parameter"), "{aliased}");
    let chained = refusal(
        &deviations(
            "STABLE",
            &format!(
                "{measured}, kinds AS (SELECT 'measured'::text AS kind \
                 FROM runs other JOIN measured ON measured.id = other.id) \
                 SELECT 'measured'::text FROM runs run WHERE EXISTS (SELECT 1 FROM kinds)"
            ),
        ),
        DEVIATING,
    );
    assert!(chained.contains("reads a WITH query reading a parameter"), "{chained}");
    let function = refusal(
        &deviations(
            "STABLE",
            &format!(
                "{measured}SELECT 'measured'::text FROM runs run, \
                 unnest(ARRAY(SELECT measured.id FROM measured)) AS element (id) \
                 WHERE element.id = run.id"
            ),
        ),
        DEVIATING,
    );
    assert!(function.contains("reads a WITH query reading a parameter"), "{function}");
}

/// Each body reads its `WITH` query where no FROM item or column alias of
/// the body is in scope, so the arguments resolve where the call stands.
#[test]
fn a_with_query_reading_a_parameter_read_out_of_the_body_names_translates() {
    let measured = "WITH measured AS (SELECT run.id FROM runs run \
                    WHERE run.id = checked_run_id AND run.measured <> run.target) ";
    for read in [
        "SELECT 'measured'::text FROM (SELECT 1 WHERE EXISTS (SELECT 1 FROM measured \
         WHERE measured.id IN (SELECT run.id FROM runs run))) found",
        "SELECT 'measured'::text FROM (measured JOIN runs run ON run.id = measured.id) \
         UNION (SELECT 'again'::text FROM measured)",
        "SELECT 'measured'::text FROM measured \
         UNION VALUES ((SELECT 'again'::text FROM measured LIMIT 1))",
    ] {
        helpers::translate_pg(
            &format!("{RUNS}{}{DEVIATING}", deviations("STABLE", &format!("{measured}{read}"))),
            &options(),
        )
        .unwrap_or_else(|error| panic!("{read} should translate: {error}"));
    }
}

/// PostgreSQL reads a call beside another FROM item `LATERAL`, written so or
/// not, so `run.id` or `id` names the `run` beside it, which a derived table
/// in SQLite cannot reach.
#[test]
fn a_call_passed_a_column_beside_another_from_item_is_refused() {
    for caller in [
        "CREATE VIEW deviations AS SELECT run.id, deviation.kind
           FROM runs run, run_deviations(run.id) AS deviation (kind);",
        "CREATE VIEW deviations AS SELECT run.id, deviation.kind
           FROM runs run, LATERAL run_deviations(run.id) AS deviation (kind);",
        "CREATE VIEW deviations AS SELECT runs.id, deviation.kind
           FROM runs, run_deviations(id) AS deviation (kind);",
        "CREATE VIEW deviations AS SELECT runs.id, deviation.kind
           FROM runs, run_deviations(runs.id) AS deviation (kind);",
    ] {
        let error = refusal(&deviations("STABLE", BODY), caller);
        assert!(
            error.contains("run_deviations()") && error.contains("LATERAL"),
            "{caller}\n{error}"
        );
    }
}

/// A `*` over a `USING` or `NATURAL` join reads one of each pair of joined
/// columns, and a `*` over a FROM item without a name has no name to read
/// it by, so neither keeps its columns once the arguments join the select.
#[test]
fn a_star_the_joined_arguments_would_change_is_refused() {
    for body in [
        "SELECT * FROM runs JOIN links USING (id) WHERE runs.id = checked_run_id",
        "SELECT * FROM runs NATURAL JOIN links WHERE runs.id = checked_run_id",
        "SELECT * FROM runs CROSS JOIN (links JOIN links other USING (run_id)) \
         WHERE runs.id = checked_run_id",
        "SELECT * FROM (SELECT run.note FROM runs run) WHERE note = checked_run_id::text",
    ] {
        let error = refusal(&deviations("STABLE", body), DEVIATING);
        assert!(error.contains("USING or NATURAL join"), "{body}\n{error}");
    }
}

/// Rows of a table's type or of a pseudo-type take the columns of a table
/// or of the caller's column list, which the inliner does not read.
#[test]
fn rows_whose_columns_the_declaration_does_not_name_are_refused() {
    for returned in ["SETOF runs", "SETOF record"] {
        let helper = format!(
            "CREATE FUNCTION run_rows(wanted INTEGER) RETURNS {returned} LANGUAGE sql STABLE \
             AS $$ SELECT * FROM runs run WHERE run.id = wanted $$;"
        );
        let error = refusal(
            &helper,
            "CREATE VIEW linked AS SELECT link.id FROM links link
               WHERE EXISTS (SELECT 1 FROM run_rows(link.run_id));",
        );
        assert!(
            error.contains("run_rows()") && error.contains("does not name"),
            "{returned}\n{error}"
        );
    }
}

/// PostgreSQL reads the FROM list of an `UPDATE` and the `USING` list of a
/// `DELETE` `LATERAL` too.
#[test]
fn a_call_passed_a_column_beside_another_item_of_a_write_is_refused() {
    for write in [
        "UPDATE links SET run_id = 0 FROM runs run, run_deviations(run.id) AS deviation (kind)
           WHERE links.run_id = run.id;",
        "DELETE FROM links USING runs run, run_deviations(run.id) AS deviation (kind)
           WHERE links.run_id = run.id;",
    ] {
        let error = refusal(&deviations("STABLE", BODY), write);
        assert!(
            error.contains("run_deviations()") && error.contains("LATERAL"),
            "{write}\n{error}"
        );
    }
}

/// A trigger's `NEW` is no item of the FROM list, so a call passed one of its
/// fields beside another item reads the row the trigger fires for.
#[test]
fn a_call_passed_a_trigger_field_beside_another_from_item_reads_the_row() {
    let source = format!(
        "{RUNS}{}
        CREATE FUNCTION check_link() RETURNS TRIGGER LANGUAGE plpgsql AS $$
        BEGIN
            IF EXISTS (SELECT 1 FROM runs run, run_deviations(NEW.run_id) AS deviation (kind)
                WHERE run.id = NEW.run_id AND run.note IS NULL) THEN
                RAISE EXCEPTION 'run % needs a note', NEW.run_id USING ERRCODE = 'check_violation';
            END IF;
            RETURN NULL;
        END;
        $$;
        CREATE TRIGGER links_check AFTER INSERT ON links FOR EACH ROW EXECUTE FUNCTION check_link();",
        deviations("STABLE", BODY)
    );
    let script = Pg2Sqlite::default()
        .sql(&source)
        .expect("parse")
        .translate_to_sql(&options())
        .unwrap_or_else(|error| panic!("the schema should translate: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
        .batch_execute("INSERT INTO runs VALUES (1, NULL, 5, 5), (2, NULL, 5, 6), (3, 'ok', 5, 6);")
        .expect("seed the replica");
    connection.batch_execute("INSERT INTO links VALUES (10, 1)").expect("a run without deviations");
    connection.batch_execute("INSERT INTO links VALUES (11, 3)").expect("a run with a note");
    let error = connection
        .batch_execute("INSERT INTO links VALUES (12, 2)")
        .expect_err("a deviating run without a note");
    assert!(error.to_string().contains("needs a note"), "{error}");
}

diesel::table! {
    deviating_linked (id) {
        id -> Integer,
    }
}

/// A column of an enclosing query is no item of the FROM list either, so
/// PostgreSQL reads a call passed one beside another item for each row of
/// that query, without `LATERAL`.
#[test]
fn a_call_passed_an_enclosing_column_beside_another_from_item_reads_that_row() {
    let source = format!(
        "{RUNS}{}
        CREATE VIEW deviating_linked AS SELECT run.id FROM runs run
          WHERE EXISTS (SELECT 1 FROM run_deviations(run.id) AS deviation (kind)
            JOIN links link ON link.run_id = run.id);
        GRANT SELECT ON deviating_linked TO app;",
        deviations("STABLE", BODY)
    );
    let script = Pg2Sqlite::default()
        .sql(&source)
        .expect("parse")
        .translate_to_sql(&options())
        .unwrap_or_else(|error| panic!("the schema should translate: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
        .batch_execute(
            "INSERT INTO runs VALUES (1, NULL, 5, 5), (2, NULL, 5, 6), (3, NULL, 5, 6);
             INSERT INTO links VALUES (10, 1), (11, 2);",
        )
        .expect("seed the replica");
    let rows: Vec<i32> = deviating_linked::table
        .select(deviating_linked::id)
        .order(deviating_linked::id)
        .load(&mut connection)
        .expect("read deviating_linked");
    assert_eq!(rows, [2]);
}

diesel::table! {
    linked_runs (id) {
        id -> Integer,
        notes -> Nullable<Text>,
        strict_count -> BigInt,
    }
}

/// A `*` over the body keeps the body's columns once the arguments join it,
/// and a `STRICT` helper passed NULL returns no row without running its body,
/// which would read every run.
#[test]
fn a_star_body_keeps_its_columns_and_a_strict_helper_skips_null() {
    let source = format!(
        "{RUNS}
        CREATE FUNCTION run_rows(wanted INTEGER)
          RETURNS TABLE (id INTEGER, note TEXT, measured INTEGER, target INTEGER)
          LANGUAGE sql STABLE AS $$ SELECT * FROM runs run WHERE run.id = wanted OR wanted IS NULL $$;
        CREATE FUNCTION strict_run_rows(wanted INTEGER)
          RETURNS TABLE (id INTEGER, note TEXT, measured INTEGER, target INTEGER)
          LANGUAGE sql STABLE STRICT AS $$ SELECT * FROM runs run WHERE run.id = wanted OR wanted IS NULL $$;
        CREATE VIEW linked_runs AS SELECT link.id,
          (SELECT string_agg(found.note, ',' ORDER BY found.id) FROM run_rows(link.run_id) AS found) AS notes,
          (SELECT count(*) FROM strict_run_rows(link.run_id)) AS strict_count
          FROM links link;
        GRANT SELECT ON linked_runs TO app;"
    );
    let script = Pg2Sqlite::default()
        .sql(&source)
        .expect("parse")
        .translate_to_sql(&options())
        .unwrap_or_else(|error| panic!("the schema should translate: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
        .batch_execute(
            "INSERT INTO runs VALUES (1, 'cold', 5, 5), (2, 'warm', 5, 6);
             INSERT INTO links VALUES (10, 2), (11, NULL);",
        )
        .expect("seed the replica");
    let rows: Vec<(i32, Option<String>, i64)> =
        linked_runs::table.order(linked_runs::id).load(&mut connection).expect("read linked_runs");
    assert_eq!(rows, [(10, Some("warm".to_owned()), 1), (11, Some("cold,warm".to_owned()), 0)]);
}

/// PostgreSQL calls a helper setting a configuration parameter without
/// inlining it, so it takes an argument answering differently per evaluation.
#[test]
fn a_helper_setting_a_parameter_is_called_with_its_argument_evaluated_once() {
    let source = format!(
        "{RUNS}{}
CREATE VIEW deviating AS SELECT run.id FROM runs run
  WHERE EXISTS (SELECT 1 FROM run_deviations(CASE WHEN random() < 2 THEN run.id END));
GRANT SELECT ON deviating TO app;",
        deviations("STABLE SET search_path = public", BODY)
    );
    let script = helpers::translate_script(&source, &options())
        .unwrap_or_else(|error| panic!("the call should translate: {error}"));
    let view = script
        .iter()
        .find(|statement| statement.starts_with("CREATE VIEW deviating "))
        .expect("the view");
    helpers::called_function(&script, view, "run_deviations");
}

diesel::table! {
    echoed_samples (id) {
        id -> Integer,
        reading -> Nullable<Double>,
        payload -> Nullable<Binary>,
    }
}

/// A called helper takes and answers real and blob values as stored.
#[test]
fn a_called_helper_passes_reals_and_blobs_through() {
    let source = "
        CREATE ROLE postgres;
        CREATE ROLE app;
        CREATE TABLE samples (id INTEGER PRIMARY KEY, reading DOUBLE PRECISION, payload BYTEA);
        GRANT SELECT, INSERT ON samples TO app;
        CREATE FUNCTION echoed(wanted_reading DOUBLE PRECISION, wanted_payload BYTEA)
          RETURNS TABLE (reading DOUBLE PRECISION, payload BYTEA)
          LANGUAGE sql STABLE SET search_path = public AS $$ SELECT wanted_reading, wanted_payload $$;
        CREATE VIEW echoed_samples AS SELECT sample.id,
          (SELECT echo.reading FROM echoed(sample.reading, sample.payload) AS echo) AS reading,
          (SELECT echo.payload FROM echoed(sample.reading, sample.payload) AS echo) AS payload
          FROM samples sample;
        GRANT SELECT ON echoed_samples TO app;";
    let script = Pg2Sqlite::default()
        .sql(source)
        .expect("parse")
        .translate_to_sql(&options())
        .unwrap_or_else(|error| panic!("the schema should translate: {error}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
        .batch_execute("INSERT INTO samples VALUES (1, 2.5, x'00ff'), (2, NULL, NULL);")
        .expect("seed the replica");
    let rows: Vec<(i32, Option<f64>, Option<Vec<u8>>)> = echoed_samples::table
        .order(echoed_samples::id)
        .load(&mut connection)
        .expect("read echoed_samples");
    assert_eq!(rows, [(1, Some(2.5), Some(vec![0x00, 0xff])), (2, None, None)]);
}

diesel::table! {
    deviating (id) {
        id -> Integer,
    }
}

/// An inlined call cannot duplicate an argument that changes between
/// evaluations.
#[test]
fn an_inlined_helper_refuses_a_changing_argument() {
    let error = refusal(
        &deviations("STABLE", BODY),
        "CREATE VIEW deviating AS SELECT run.id FROM runs run WHERE EXISTS \
         (SELECT 1 FROM run_deviations(CASE WHEN random() < 2 THEN run.id END));",
    );
    assert!(error.contains("run_deviations()"), "{error}");
    assert!(error.contains("may answer differently on each evaluation"), "{error}");
}

/// A snapshot read cannot duplicate a changing argument when its body is
/// written in place.
#[test]
fn an_insert_helper_reading_its_target_refuses_a_changing_argument() {
    let error = refusal(
        &deviations("STABLE STRICT", BODY),
        "INSERT INTO runs SELECT link.id, NULL, 1, 2 FROM links link WHERE EXISTS \
         (SELECT 1 FROM run_deviations(CASE WHEN random() < 2 THEN link.run_id END));",
    );
    assert!(error.contains("run_deviations()"), "{error}");
    assert!(error.contains("reads the table the INSERT writes"), "{error}");
    assert!(error.contains("may answer differently on each evaluation"), "{error}");
}

/// A subquery argument does not make a changing call correlated with its outer
/// row.
#[test]
fn a_helper_with_a_subquery_argument_refuses_statement_wide_random_evaluation() {
    let error = refusal(
        &deviations("STABLE STRICT", BODY),
        "CREATE VIEW deviating AS SELECT run.id FROM runs run WHERE EXISTS \
         (SELECT 1 FROM run_deviations(CASE WHEN random() < 2 \
          THEN (SELECT max(link.run_id) FROM links link) END));",
    );
    assert!(error.contains("run_deviations()"), "{error}");
    assert!(error.contains("SQLite evaluates once for the whole statement"), "{error}");
}

/// Hosted calls inside parenthesized joins retain their rows.
#[test]
fn a_hosted_helper_inside_a_nested_join_returns_matching_rows() {
    let source = format!(
        "{RUNS}{}
         CREATE VIEW deviating AS SELECT link.id FROM
           (run_deviations(2) AS deviation(kind) JOIN links link ON link.run_id = 2);
         GRANT SELECT ON deviating TO app;",
        deviations("STABLE STRICT", BODY)
    );
    let script = helpers::translate_script(&source, &options()).expect("translate nested join");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helpers");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).expect("create replica");
    }
    connection
        .batch_execute(
            "INSERT INTO runs VALUES (1, NULL, 5, 5), (2, NULL, 5, 6);
             INSERT INTO links VALUES (10, 1), (11, 2), (12, 2);",
        )
        .expect("seed replica");
    let rows: Vec<i32> = deviating::table
        .select(deviating::id)
        .order(deviating::id)
        .load(&mut connection)
        .expect("read nested join");
    assert_eq!(rows, [11, 12]);
}

/// Nested helper reads share the snapshot taken before an insert writes any
/// row.
#[test]
fn an_insert_reading_its_target_through_nested_helpers_keeps_the_original_count() {
    let source = format!(
        "{RUNS}
         CREATE FUNCTION run_counts() RETURNS SETOF BIGINT LANGUAGE sql STABLE STRICT
           AS $$ SELECT count(*) FROM runs $$;
         CREATE FUNCTION nested_counts() RETURNS SETOF BIGINT LANGUAGE sql STABLE STRICT
           AS $$ SELECT amount FROM run_counts() AS counted(amount) $$;
         CREATE VIEW deviating AS SELECT id FROM runs WHERE measured = 1;
         GRANT SELECT ON deviating TO app;
         INSERT INTO runs VALUES (1, NULL, 0, 0);
         INSERT INTO links VALUES (2, NULL), (3, NULL);
         INSERT INTO runs SELECT link.id, NULL,
           (SELECT amount FROM nested_counts() AS counted(amount)), 0 FROM links link;"
    );
    let script = helpers::translate_script(&source, &options()).expect("translate snapshot read");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helpers");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).expect("execute snapshot insert");
    }
    let rows: Vec<i32> = deviating::table
        .select(deviating::id)
        .order(deviating::id)
        .load(&mut connection)
        .expect("read inserted counts");
    assert_eq!(rows, [2, 3]);
}

/// Helpers reading another table remain callable while an insert copies their
/// rows.
#[test]
fn an_insert_reads_another_table_through_nested_helpers() {
    let source = format!(
        "{RUNS}
         CREATE FUNCTION linked_ids() RETURNS SETOF INTEGER LANGUAGE sql STABLE STRICT
           AS $$ SELECT id FROM links $$;
         CREATE FUNCTION nested_ids() RETURNS SETOF INTEGER LANGUAGE sql STABLE STRICT
           AS $$ SELECT id FROM linked_ids() AS linked(id) $$;
         CREATE VIEW deviating AS SELECT id FROM runs;
         GRANT SELECT ON deviating TO app;
         INSERT INTO links VALUES (2, NULL), (3, NULL);
         INSERT INTO runs SELECT id, NULL, 0, 0 FROM nested_ids() AS linked(id);"
    );
    let script = helpers::translate_script(&source, &options()).expect("translate nested helpers");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helpers");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).expect("execute nested helper insert");
    }
    let rows: Vec<i32> = deviating::table
        .select(deviating::id)
        .order(deviating::id)
        .load(&mut connection)
        .expect("read inserted rows");
    assert_eq!(rows, [2, 3]);
}
