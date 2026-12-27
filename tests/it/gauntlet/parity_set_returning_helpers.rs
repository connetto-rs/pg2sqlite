//! Parity for a set-returning SQL helper called in `FROM` with a column of
//! an enclosing query or a trigger's `NEW` field, the shape of
//! asset-procedure-schema's `procedure_deviations`. The helper lists a run's
//! deviations in two arms joined by `UNION ALL`, its body names its own
//! `run` as the caller's argument does, and definer triggers and a view read
//! it. The replica has to accept and refuse the same writes and report the
//! same deviations.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{apply, fresh_database};
use sql_traits::structs::Deployment;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs, postgres as postgres_harness};
/// The views pass `m.id`, which the bodies' own `models m` must not capture.
const LINES: &str = "
CREATE TABLE models (id INTEGER PRIMARY KEY, parent_id INTEGER, depth INTEGER NOT NULL, part TEXT);
GRANT SELECT, INSERT ON models TO app;

CREATE FUNCTION deepest_part(model INTEGER) RETURNS TABLE (part TEXT)
LANGUAGE sql STABLE AS $$
    WITH line AS (SELECT m.part, m.depth FROM models m WHERE m.id = deepest_part.model OR m.parent_id = deepest_part.model)
    SELECT line.part FROM line WHERE line.part IS NOT NULL ORDER BY line.depth DESC LIMIT 1
$$;
REVOKE EXECUTE ON FUNCTION deepest_part(INTEGER) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION deepest_part(INTEGER) TO app;

CREATE FUNCTION nearest_parts(model INTEGER) RETURNS TABLE (deepest TEXT, shallowest TEXT)
LANGUAGE sql STABLE AS $$
    WITH line AS (SELECT m.part, m.depth FROM models m WHERE m.id = nearest_parts.model OR m.parent_id = nearest_parts.model)
    SELECT deep.part, shallow.part
    FROM (SELECT 1 WHERE EXISTS (SELECT 1 FROM line)) found
    LEFT JOIN (SELECT line.part FROM line WHERE line.part IS NOT NULL ORDER BY line.depth DESC LIMIT 1) deep ON TRUE
    LEFT JOIN (SELECT line.part FROM line WHERE line.part IS NOT NULL ORDER BY line.depth LIMIT 1) shallow ON TRUE
$$;
REVOKE EXECUTE ON FUNCTION nearest_parts(INTEGER) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION nearest_parts(INTEGER) TO app;

CREATE FUNCTION subtree_parts(model INTEGER) RETURNS SETOF TEXT
LANGUAGE sql STABLE AS $$
    WITH RECURSIVE tree AS (
        SELECT m.id, m.part FROM models m WHERE m.id = subtree_parts.model
        UNION ALL
        SELECT m.id, m.part FROM models m JOIN tree ON m.parent_id = tree.id WHERE m.id <> subtree_parts.model
    )
    SELECT tree.part FROM tree WHERE tree.part IS NOT NULL
$$;
REVOKE EXECUTE ON FUNCTION subtree_parts(INTEGER) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION subtree_parts(INTEGER) TO app;

CREATE VIEW model_parts AS SELECT m.id,
  (SELECT d.part FROM deepest_part(m.id) d) AS deepest,
  (SELECT n.shallowest FROM nearest_parts(m.id) n) AS shallowest,
  (SELECT string_agg(s.part, ',' ORDER BY s.part) FROM subtree_parts(m.id) AS s (part)) AS parts
FROM models m;
GRANT SELECT ON model_parts TO app;

CREATE VIEW part_pairs AS
  SELECT one.part AS first_part, two.part AS second_part, three.deepest, three.shallowest
  FROM deepest_part(1) one, deepest_part(2) two, nearest_parts(1) three;
GRANT SELECT ON part_pairs TO app;
";

diesel::table! {
    models (id) {
        id -> Integer,
        parent_id -> Nullable<Integer>,
        depth -> Integer,
        part -> Nullable<Text>,
    }
}

diesel::table! {
    model_parts (id) {
        id -> Integer,
        deepest -> Nullable<Text>,
        shallowest -> Nullable<Text>,
        parts -> Nullable<Text>,
    }
}

diesel::table! {
    part_pairs (first_part) {
        first_part -> Nullable<Text>,
        second_part -> Nullable<Text>,
        deepest -> Nullable<Text>,
        shallowest -> Nullable<Text>,
    }
}

#[derive(Insertable)]
#[diesel(table_name = models)]
struct Model {
    id: i32,
    parent_id: Option<i32>,
    depth: i32,
    part: Option<&'static str>,
}

const MODELS: [Model; 5] = [
    Model { id: 1, parent_id: None, depth: 0, part: Some("root") },
    Model { id: 2, parent_id: Some(1), depth: 1, part: Some("arm") },
    Model { id: 3, parent_id: Some(1), depth: 1, part: None },
    Model { id: 4, parent_id: Some(2), depth: 2, part: Some("hand") },
    Model { id: 5, parent_id: None, depth: 0, part: None },
];

type ModelParts = (i32, Option<String>, Option<String>, Option<String>);

type PartPair = (Option<String>, Option<String>, Option<String>, Option<String>);

#[derive(QueryableByName, Debug, PartialEq)]
struct CalledPair {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    first_part: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    second_part: Option<String>,
}

/// Raw because the query DSL cannot read a table-valued function in `FROM`.
const CALLED_PAIR: &str = "SELECT one.part AS first_part, two.part AS second_part \
                           FROM deepest_part(1) one, deepest_part(2) two";

#[test]
fn a_parameter_read_in_a_with_query_answers_each_call_as_postgresql_does() {
    let script = BothCatalogs::default()
        .sql(&format!("CREATE ROLE app; {LINES}"))
        .expect("parse")
        .translate_to_sql(
            &Pg2SqliteOptions::default()
                .with_deployment(
                    Deployment::new("postgres", ["app"], []).expect("a valid deployment"),
                )
                .acting_as("app"),
        )
        .unwrap_or_else(|error| panic!("the schema should translate: {error}"));
    let mut replica = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut replica).expect("register helper functions");
    for statement in script.into_vec() {
        replica.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    let mut postgres = fresh_database();
    apply(postgres.connection(), LINES).expect("apply the schema on PostgreSQL");
    diesel::insert_into(models::table)
        .values(&MODELS[..])
        .execute(postgres.connection())
        .expect("seed");
    diesel::insert_into(models::table).values(&MODELS[..]).execute(&mut replica).expect("seed");
    let text = |value: &str| Some(value.to_owned());

    let on_postgres: Vec<ModelParts> = model_parts::table
        .order(model_parts::id)
        .load(postgres.connection())
        .expect("read on PostgreSQL");
    assert_eq!(
        on_postgres,
        [
            (1, text("arm"), text("root"), text("arm,hand,root")),
            (2, text("hand"), text("arm"), text("arm,hand")),
            (3, None, None, None),
            (4, text("hand"), text("hand"), text("hand")),
            (5, None, None, None),
        ],
        "PostgreSQL disagrees with the expectation"
    );
    let on_replica: Vec<ModelParts> =
        model_parts::table.order(model_parts::id).load(&mut replica).expect("read on the replica");
    assert_eq!(on_replica, on_postgres, "the replica disagrees with PostgreSQL");

    let on_postgres: Vec<PartPair> =
        part_pairs::table.load(postgres.connection()).expect("read pairs");
    assert_eq!(
        on_postgres,
        [(text("arm"), text("hand"), text("arm"), text("root"))],
        "PostgreSQL disagrees with the expectation"
    );
    let on_replica: Vec<PartPair> = part_pairs::table.load(&mut replica).expect("read pairs");
    assert_eq!(on_replica, on_postgres, "the replica disagrees with PostgreSQL");

    // Taking on another role is a session command the query DSL has no form
    // for.
    diesel::sql_query("SET ROLE app").execute(postgres.connection()).expect("act as app");
    let on_postgres: Vec<CalledPair> =
        diesel::sql_query(CALLED_PAIR).load(postgres.connection()).expect("call on PostgreSQL");
    assert_eq!(
        on_postgres,
        [CalledPair { first_part: text("arm"), second_part: text("hand") }],
        "PostgreSQL disagrees with the expectation"
    );
    let on_replica: Vec<CalledPair> =
        diesel::sql_query(CALLED_PAIR).load(&mut replica).expect("call on the replica");
    assert_eq!(on_replica, on_postgres, "the replica disagrees with PostgreSQL");
}
