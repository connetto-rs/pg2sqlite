//! Parity for a cast to `uuid` of a computed operand, a `uuid` being stored as
//! its 16 bytes.
//!
//! PostgreSQL answers an operand of type `uuid` unchanged and parses one of
//! text. The replica has to tell the two apart, since the conversion of text
//! answers `NULL` over the 16 bytes.

use diesel::{prelude::*, sql_types::Nullable, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};
use rosetta_uuid::Uuid;

use crate::helpers::{
    catalogs::BothCatalogs, establish_connection, postgres as postgres_harness,
    translate_sql_parserdb,
};

const SCHEMA: &str = "
CREATE DOMAIN holder_id AS UUID;
CREATE TABLE ids (id INTEGER PRIMARY KEY, u UUID, v UUID, d holder_id, label TEXT, val JSONB);
CREATE FUNCTION same_holder(a UUID, b UUID) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT a = b $$;
CREATE FUNCTION either_holder(a UUID, b UUID) RETURNS UUID LANGUAGE sql STABLE AS $$ SELECT coalesce(a, b) $$;
";

const SEEDS: &str = r#"
INSERT INTO ids VALUES (1, '00112233-4455-6677-8899-aabbccddeeff', 'ffffffff-ffff-ffff-ffff-ffffffffffff', '22112233-4455-6677-8899-aabbccddeeff', '{32112233-4455-6677-8899-AABBCCDDEEFF}', '{"k": "42112233-4455-6677-8899-aabbccddeeff"}');
INSERT INTO ids VALUES (2, NULL, '12112233-4455-6677-8899-aabbccddeeff', NULL, NULL, NULL);
"#;

/// Operands PostgreSQL types as `uuid`, then operands it types as text.
const PROBES: [&str; 36] = [
    "coalesce(u, v)::uuid",
    "(coalesce(u, v))::uuid",
    "coalesce(u, '99999999-9999-9999-9999-99999999999a')::uuid",
    "coalesce(NULL, u, v)::uuid",
    "coalesce(d, u, v)::uuid",
    "coalesce(d, d)::uuid",
    "d::uuid",
    "nullif(u, v)::uuid",
    "greatest(u, v)::uuid",
    "least(u, v)::uuid",
    "coalesce(nullif(u, v), v)::uuid",
    "(CASE WHEN u IS NULL THEN v ELSE coalesce(u, v) END)::uuid",
    "(first_value(v) OVER (ORDER BY id))::uuid",
    "(lag(v) OVER (ORDER BY id))::uuid",
    "(SELECT coalesce(i.u, i.v) FROM ids i WHERE i.id = ids.id)::uuid",
    "(SELECT c.x::uuid FROM (SELECT i.id, coalesce(i.u, i.v) AS x FROM ids i) c WHERE c.id = ids.id)",
    "(WITH c AS (SELECT i.id, nullif(i.v, i.u) AS x FROM ids i) SELECT c.x::uuid FROM c WHERE c.id = ids.id)",
    "(SELECT c.x::uuid FROM (SELECT i.id, first_value(i.v) OVER (ORDER BY i.id) AS x FROM ids i) c WHERE c.id = ids.id)",
    "either_holder(coalesce(u, v), v)",
    "either_holder(nullif(u, u), coalesce(v, u))::uuid",
    "CASE WHEN same_holder(coalesce(u, v), v) THEN '99999999-9999-9999-9999-99999999999a'::uuid END",
    "CASE WHEN same_holder(v, nullif(v, u)) THEN v END",
    "CASE WHEN gen_random_uuid()::uuid IS NOT NULL THEN v END",
    "label::uuid",
    "coalesce(label, '99999999-9999-9999-9999-99999999999a')::uuid",
    "nullif(label, '')::uuid",
    "lower(label)::uuid",
    "(CASE WHEN u IS NULL THEN label ELSE trim(label) END)::uuid",
    "(SELECT c.x::uuid FROM (SELECT i.id, coalesce(i.label, i.label) AS x FROM ids i) c WHERE c.id = ids.id)",
    "coalesce('99999999-9999-9999-9999-99999999999a', NULL)::uuid",
    "(jsonb_build_object('k', label) ->> 'k')::uuid",
    "(jsonb_build_object('k', coalesce(u, v)) #>> '{k}')::uuid",
    "(val ->> 'k')::uuid",
    "(SELECT (e.value ->> 'k')::uuid FROM jsonb_array_elements('[{\"k\": \"52112233-4455-6677-8899-aabbccddeeff\"}]'::jsonb) AS e(value))",
    "(SELECT c.x::uuid FROM (SELECT i.label AS x FROM ids i WHERE i.id = 1 UNION ALL SELECT '99999999-9999-9999-9999-99999999999a' WHERE false) c)",
    "(SELECT c.x::uuid FROM (VALUES ('99999999-9999-9999-9999-99999999999a')) c(x))",
];

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob)
}

#[derive(QueryableByName)]
struct Val {
    #[diesel(sql_type = Nullable<rosetta_uuid::diesel_impls::Uuid>)]
    val: Option<Uuid>,
}

/// The probe is an expression over arbitrary columns, which the DSL has no
/// function for, and the SQLite side runs translator output.
fn probe_query(expression: &str) -> String {
    format!("SELECT {expression} AS val FROM ids ORDER BY ids.id")
}

fn translated(source: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(source)
        .expect("parse the source")
        .translate_to_sql(&options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {source}: {error}"))
        .into_vec()
}

fn sqlite_answers(sqlite: &mut SqliteConnection, expression: &str) -> Vec<Option<Uuid>> {
    let query = translated(&format!("{SCHEMA}{};", probe_query(expression)))
        .pop()
        .expect("the probe emits a statement");
    diesel::sql_query(query.as_str())
        .load::<Val>(sqlite)
        .unwrap_or_else(|error| panic!("SQLite refused {query}: {error}"))
        .into_iter()
        .map(|row| row.val)
        .collect()
}

#[test]
fn a_computed_operand_casts_to_uuid_as_on_postgresql() {
    let mut pg = postgres_harness::fresh_database();
    postgres_harness::apply(pg.connection(), &format!("{SCHEMA}{SEEDS}"))
        .expect("apply schema and seeds to PostgreSQL");
    let mut sqlite = establish_connection();
    for statement in translated(&format!("{SCHEMA}{SEEDS}")) {
        // Translator output is a runtime string with no typed form.
        diesel::sql_query(statement.as_str()).execute(&mut sqlite).expect("seed SQLite");
    }

    let mismatches: Vec<String> = PROBES
        .iter()
        .filter_map(|expression| {
            let expected: Vec<Option<Uuid>> = diesel::sql_query(probe_query(expression))
                .load::<Val>(pg.connection())
                .unwrap_or_else(|error| panic!("PostgreSQL refused {expression}: {error}"))
                .into_iter()
                .map(|row| row.val)
                .collect();
            let actual = sqlite_answers(&mut sqlite, expression);
            (actual != expected)
                .then(|| format!("{expression}\n  postgres: {expected:?}\n  sqlite:   {actual:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

/// PostgreSQL refuses the first two, and the others leave open whether the
/// value is a uuid or text.
#[test]
fn an_operand_that_is_neither_a_settled_uuid_nor_text_is_refused() {
    let options = options().with_user_defined_functions(["registered"]);
    for expression in [
        "id::uuid",
        "coalesce(id, 1)::uuid",
        "registered(u)::uuid",
        "(SELECT c.x::uuid FROM (SELECT i.u AS x FROM ids i UNION ALL SELECT '99999999-9999-9999-9999-99999999999a') c LIMIT 1)",
    ] {
        let source = format!("{SCHEMA}{};", probe_query(expression));
        let error = translate_sql_parserdb(&source, &options)
            .expect_err(&format!("{expression} is refused"));
        assert!(error.contains("::uuid`"), "{expression}: {error}");
    }
}
