//! Parity for a `LANGUAGE sql` function a trigger body calls over a column of
//! the query around the call.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{Outcome, apply, fresh_database};

use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

diesel::table! {
    rules (id) {
        id -> Integer,
        kind -> Text,
    }
}
diesel::table! {
    runs (id) {
        id -> Integer,
        done -> Bool,
    }
}

const TABLES: &str = "
CREATE TABLE rules (id INTEGER PRIMARY KEY, kind TEXT NOT NULL);
CREATE TABLE runs (id INTEGER PRIMARY KEY, done BOOLEAN NOT NULL);
CREATE FUNCTION is_always(kind TEXT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE AS
  $$ SELECT kind = 'always' $$;
CREATE FUNCTION is_first(id INTEGER) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE AS
  $$ SELECT id = 1 $$;
CREATE FUNCTION same(kind TEXT) RETURNS TEXT LANGUAGE sql IMMUTABLE AS $$ SELECT kind $$;
CREATE FUNCTION holds(value TEXT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE AS
  $$ SELECT value <> 'always' $$;
CREATE FUNCTION holds(value INTEGER) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE AS
  $$ SELECT value <> 1 $$;
CREATE FUNCTION stored_always(rule INTEGER) RETURNS BOOLEAN LANGUAGE sql STABLE AS
  $$ SELECT EXISTS (SELECT 1 FROM public.rules WHERE id = rule AND kind = 'always') $$;
CREATE FUNCTION check_rules() RETURNS VOID LANGUAGE plpgsql AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM public.rules r WHERE public.is_always(r.kind)) THEN
    RAISE EXCEPTION 'broken';
  END IF;
END; $$;
";

/// The schema with a trigger running `body` once a run is done.
fn schema(body: &str) -> String {
    format!(
        "{TABLES}
CREATE FUNCTION check_run() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE broken TEXT;
BEGIN
  {body}
  RETURN NULL;
END; $$;
CREATE TRIGGER runs_rules AFTER UPDATE OF done ON runs
  FOR EACH ROW WHEN (NEW.done) EXECUTE FUNCTION check_run();"
    )
}

fn replica(source: &str) -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(source)
        .and_then(|parsed| parsed.translate_to_sql(&Pg2SqliteOptions::default()))
        .unwrap_or_else(|error| panic!("the schema should translate: {error}\n{source}"));
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        connection.batch_execute(statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// Completes a run with no rule stored, then beside each rule, answering what
/// each completion did.
macro_rules! completions {
    ($connection:expr) => {{
        let connection = $connection;
        diesel::insert_into(runs::table)
            .values((runs::id.eq(1), runs::done.eq(false)))
            .execute(connection)
            .expect("store the run");
        let mut outcomes = Vec::new();
        for rule in [None, Some((2, "never")), Some((1, "always"))] {
            if let Some((id, kind)) = rule {
                diesel::insert_into(rules::table)
                    .values((rules::id.eq(id), rules::kind.eq(kind)))
                    .execute(connection)
                    .expect("store the rule");
            }
            outcomes.push(Outcome::of(
                &diesel::update(runs::table).set(runs::done.eq(true)).execute(connection),
            ));
        }
        outcomes
    }};
}

/// Runs each of `bodies` on both engines, which refuses the completion once
/// the rule of kind `always` is stored.
fn assert_refused_beside_the_rule<const N: usize>(bodies: [String; N]) {
    for body in bodies {
        let source = schema(&body);
        let mut postgres = fresh_database();
        apply(postgres.connection(), &source)
            .unwrap_or_else(|error| panic!("PostgreSQL takes the schema: {error}\n{source}"));
        let expected = completions!(postgres.connection());
        assert_eq!(
            expected,
            [Outcome::Accepted, Outcome::Accepted, Outcome::Refused],
            "PostgreSQL\n{body}"
        );
        assert_eq!(completions!(&mut replica(&source)), expected, "{body}");
    }
}

/// `IF <condition>` raising.
fn raising(condition: &str) -> String {
    format!("IF {condition} THEN RAISE EXCEPTION 'broken'; END IF;")
}

#[test]
fn a_condition_calls_over_a_column_of_its_query() {
    assert_refused_beside_the_rule(
        [
            "EXISTS (SELECT 1 FROM public.rules r WHERE public.is_always(r.kind))",
            "EXISTS (SELECT 1 FROM public.rules WHERE public.is_always(kind))",
            "EXISTS (SELECT 1 FROM public.rules WHERE public.is_always(rules.kind))",
            "EXISTS (SELECT 1 FROM public.rules r WHERE public.is_first(r.id))",
            "EXISTS (SELECT 1 FROM public.rules r WHERE public.is_always(public.same(r.kind)))",
            "EXISTS (SELECT 1 FROM public.rules r WHERE public.stored_always(r.id))",
            // The column's type selects the overload.
            "EXISTS (SELECT 1 FROM public.rules r WHERE NOT public.holds(r.id))",
            "EXISTS (SELECT 1 FROM public.rules r WHERE NOT public.holds(r.kind))",
        ]
        .map(raising),
    );
}

#[test]
fn a_condition_calls_over_a_column_another_query_computes() {
    assert_refused_beside_the_rule(
        [
            "EXISTS (WITH w AS (SELECT r.kind AS k FROM public.rules r) \
             SELECT 1 FROM w WHERE public.is_always(w.k))",
            "EXISTS (WITH w AS (SELECT public.is_always(r.kind) AS hit FROM public.rules r) \
             SELECT 1 FROM w WHERE w.hit)",
            "EXISTS (WITH w AS (SELECT r.id AS i, r.kind AS k FROM public.rules r) \
             SELECT 1 FROM public.rules r WHERE EXISTS \
             (SELECT 1 FROM w WHERE w.i = r.id AND NOT public.holds(w.k)))",
            // The argument is a query reading the `WITH` query.
            "EXISTS (WITH w AS (SELECT r.id AS i, r.kind AS k FROM public.rules r) \
             SELECT 1 FROM public.rules r \
             WHERE NOT public.holds((SELECT w.k FROM w WHERE w.i = r.id)))",
            "EXISTS (SELECT 1 FROM (SELECT r.kind || '' AS k FROM public.rules r) d \
             WHERE public.is_always(d.k))",
            // A column of the query around the one calling.
            "EXISTS (SELECT 1 FROM public.rules r WHERE EXISTS (SELECT 1 FROM public.runs x \
             WHERE x.id = NEW.id AND public.is_always(r.kind)))",
            // Each arm reads its own relation under one alias.
            "EXISTS (SELECT 1 FROM public.runs r WHERE NOT public.holds(r.id) AND NOT r.done \
             UNION ALL SELECT 1 FROM public.rules r WHERE NOT public.holds(r.kind))",
            "EXISTS (SELECT 1 FROM public.runs x JOIN public.rules r ON public.is_always(r.kind))",
            "EXISTS (SELECT 1 FROM public.rules r GROUP BY public.is_always(r.kind) \
             HAVING bool_or(public.is_always(r.kind)))",
        ]
        .map(raising),
    );
}

#[test]
fn a_statement_calls_over_a_column_of_its_query() {
    let raise = "IF broken = 'always' THEN RAISE EXCEPTION 'broken'; END IF;";
    assert_refused_beside_the_rule([
        format!(
            "SELECT CASE WHEN public.is_always(r.kind) THEN r.kind END INTO broken \
             FROM public.rules r WHERE public.is_always(r.kind); {raise}"
        ),
        format!(
            "SELECT r.kind INTO broken FROM public.rules r \
             ORDER BY public.is_always(r.kind) DESC LIMIT 1; {raise}"
        ),
        format!(
            "broken := (SELECT max(r.kind) FROM public.rules r WHERE public.is_always(r.kind)); \
             {raise}"
        ),
        "PERFORM public.check_rules();".to_owned(),
        "PERFORM 1 FROM public.rules r WHERE public.is_always(r.kind); \
         IF FOUND THEN RAISE EXCEPTION 'broken'; END IF;"
            .to_owned(),
        // A second run under the same key breaks it.
        "INSERT INTO public.runs (id, done) SELECT NEW.id, FALSE FROM public.rules r \
         WHERE public.is_always(r.kind);"
            .to_owned(),
    ]);
}
