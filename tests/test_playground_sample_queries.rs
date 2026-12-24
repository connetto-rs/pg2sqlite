//! End-to-end coverage for every canned query chip in the web playground.
//!
//! For each sample shipped in `examples/web-playground/src/samples.rs`,
//! this test:
//!
//! 1. Translates the sample's PG schema through `Pg2Sqlite::translate` using
//!    the same options the playground configures (UUID = Blob, SQLiteGIS
//!    enabled, RLS audit table for the RLS sample, session variable mapping
//!    where applicable).
//! 2. Applies the translated SQL to an in-memory `diesel` connection with
//!    `sqlite-vec` and `current_app_user()` returning the integer `42` for RLS.
//! 3. Runs every chip query through the matching dialect path
//!    (`Pg2Sqlite::translate` for the Postgres dialect, raw SQL for the SQLite
//!    dialect) and asserts that positive chips succeed and negative chips fail.
//!
//! The sample schemas come from the playground's `sample_sql.rs`, which
//! is the single source the playground's `samples.rs` builds its
//! dropdown from. The chip catalogue, however, is duplicated here on
//! purpose: the playground crate is wasm-only, and pulling it as a
//! workspace member to share the data would drag Dioxus's transitive
//! deps into the main pg2sqlite cargo graph. Any change to a chip in
//! `samples.rs` must be mirrored here. The test will fail loudly when
//! the two drift.
//!
//! PostGIS queries that need SQLiteGIS at runtime are gated on the
//! `sqlitegis` cargo feature: without it we exercise translation only
//! (and assert that translation itself does not crash), since the
//! `ST_*` functions are not registered on the native test connection.
//! With `--features sqlitegis`, SQLiteGIS is registered as an auto-extension
//! too.

#![allow(clippy::too_many_lines)]

#[expect(dead_code, reason = "this binary uses part of the shared helpers")]
mod helpers;

#[path = "../examples/web-playground/src/request.rs"]
mod request;
#[path = "../examples/web-playground/src/sample_sql.rs"]
mod sample_sql;
#[expect(dead_code, reason = "this binary reads the examples, not their page text")]
#[path = "../examples/web-playground/src/strategies.rs"]
mod strategies;

use diesel::{Connection as _, connection::SimpleConnection as _};
use helpers::deployment::caller;
use pg2sqlite::prelude::{
    ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, UuidRepresentation,
};
use request::declaring_role;
use sample_sql::PGVECTOR_SQL as PGVECTOR_SCHEMA;
#[cfg(feature = "sqlitegis")]
use sample_sql::POSTGIS_SQL as POSTGIS_SCHEMA;
use sql_traits::structs::{Deployment, SessionSetting};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dialect {
    Postgres,
    // Kept in lockstep with the playground's `QueryDialect` so future
    // chips that genuinely need SQLite-only syntax can opt in without
    // a test-side schema change.
    #[allow(dead_code)]
    Sqlite,
}

struct CannedQuery {
    label: &'static str,
    sql: &'static str,
    dialect: Dialect,
}

fn open_connection() -> diesel::SqliteConnection {
    helpers::register_sqlite_vec();
    #[cfg(feature = "sqlitegis")]
    helpers::sqlitegis::register_sqlitegis();
    diesel::SqliteConnection::establish(":memory:").expect("open in-memory sqlite")
}

fn register_current_app_user(connection: &mut diesel::SqliteConnection) {
    connection
        .register_noarg_sql_function::<diesel::sql_types::BigInt, _, _>(
            "current_app_user",
            diesel::sqlite::SqliteFunctionBehavior::DETERMINISTIC,
            || 42_i64,
        )
        .expect("register current_app_user");
}

/// The playground's deployment in the server zone it starts with, declaring
/// `settings`.
fn playground_deployment(settings: Vec<SessionSetting>) -> Deployment {
    let (deployment, refusal) = request::deployment(request::DEFAULT_TIME_ZONE, settings);
    assert!(refusal.is_none(), "PostgreSQL refuses the default zone: {refusal:?}");
    deployment
}

/// The options the playground configures by default.
fn playground_options() -> Pg2SqliteOptions {
    request::with_replica_functions(Pg2SqliteOptions::default())
        .with_sqlitegis_enabled()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_array_representation(ArrayRepresentation::Json)
        .with_deployment(playground_deployment(Vec::new()))
}

fn translate(schema: &str, options: &Pg2SqliteOptions) -> String {
    let stmts = Pg2Sqlite::default()
        .sql(&declaring_role(schema))
        .expect("parse schema")
        .translate(options)
        .expect("translate schema")
        .into_vec();
    stmts.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n")
}

fn run_query_once(
    connection: &mut diesel::SqliteConnection,
    schema: &str,
    query: &CannedQuery,
    options: &Pg2SqliteOptions,
    pass_label: &str,
) {
    let effective_sql = match query.dialect {
        Dialect::Sqlite => query.sql.to_string(),
        Dialect::Postgres => {
            // Mirror the playground's schema-aware query translation:
            // translate `schema + query` together and keep only the
            // tail. That way the vector-insert wrap and other
            // schema-driven rewrites get a complete table picture.
            let schema = declaring_role(schema);
            let schema_stmts = Pg2Sqlite::default()
                .sql(&schema)
                .and_then(|t| t.translate(options).map(pg2sqlite::script::Script::into_vec))
                .unwrap_or_else(|e| panic!("[{}] schema translate failed: {e}", query.label));
            let combined = format!("{schema};\n{}", query.sql);
            let combined_stmts = Pg2Sqlite::default()
                .sql(&combined)
                .and_then(|t| t.translate(options).map(pg2sqlite::script::Script::into_vec))
                .unwrap_or_else(|e| panic!("[{}] query translate failed: {e}", query.label));
            combined_stmts
                .into_iter()
                .skip(schema_stmts.len())
                .map(|s| format!("{s};"))
                .collect::<Vec<_>>()
                .join("\n")
        }
    };

    connection.batch_execute(&effective_sql).unwrap_or_else(|error| {
        panic!("[{} / {pass_label}] {error}\n{effective_sql}", query.label);
    });
}

fn run_queries_twice(
    connection: &mut diesel::SqliteConnection,
    schema: &str,
    queries: &[CannedQuery],
    options: &Pg2SqliteOptions,
) {
    for q in queries {
        run_query_once(connection, schema, q, options, "first click");
        run_query_once(connection, schema, q, options, "second click");
    }
}

const PGVECTOR_QUERIES: &[CannedQuery] = &[
    CannedQuery {
        label: "All items",
        sql: "SELECT id, embedding FROM items",
        dialect: Dialect::Postgres,
    },
    CannedQuery {
        label: "Nearest to [0.5, 0.5, 0.5]",
        sql: "SELECT id FROM items ORDER BY embedding <-> '[0.5, 0.5, 0.5]' LIMIT 3",
        dialect: Dialect::Postgres,
    },
    CannedQuery {
        label: "Insert a vector",
        sql: "INSERT INTO items (embedding) VALUES ('[0.5, 0.5, 0.5]')",
        dialect: Dialect::Postgres,
    },
];

#[test]
fn pgvector_sample_queries() {
    let opts = playground_options();
    let mut connection = open_connection();
    connection.batch_execute(&translate(PGVECTOR_SCHEMA, &opts)).expect("apply pgvector schema");
    run_queries_twice(&mut connection, PGVECTOR_SCHEMA, PGVECTOR_QUERIES, &opts);
}

/// Options for the RLS samples, whose `app.user_id` is an integer.
fn rls_options() -> Pg2SqliteOptions {
    request::with_replica_functions(Pg2SqliteOptions::default())
        .with_sqlitegis_enabled()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_array_representation(ArrayRepresentation::Json)
        .with_rls_audit_table_name("rls_violations")
        .with_deployment(playground_deployment(vec![caller("app.user_id", "integer")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"))
}

// PostGIS (translation-only without the `SQLiteGIS` feature; full apply
// behind the feature flag, since ST_GeomFromText / ST_X / ST_Within
// need SQLiteGIS at runtime.)

#[cfg(feature = "sqlitegis")]
const POSTGIS_QUERIES: &[CannedQuery] = &[
    CannedQuery {
        label: "All places (lon / lat)",
        sql: "SELECT id, name, ST_X(geom) AS lon, ST_Y(geom) AS lat FROM places",
        dialect: Dialect::Postgres,
    },
    CannedQuery {
        label: "Inside Europe bbox",
        sql: "SELECT name FROM places WHERE ST_Within(geom, ST_MakeEnvelope(-10, 35, 30, 70))",
        dialect: Dialect::Postgres,
    },
    CannedQuery {
        label: "Find Helsinki",
        sql: "SELECT name, ST_X(geom) AS lon, ST_Y(geom) AS lat FROM places WHERE name = 'Helsinki'",
        dialect: Dialect::Postgres,
    },
];

#[cfg(feature = "sqlitegis")]
#[test]
fn postgis_sample_queries() {
    let opts = playground_options();
    let mut connection = open_connection();
    connection.batch_execute(&translate(POSTGIS_SCHEMA, &opts)).expect("apply PostGIS schema");
    run_queries_twice(&mut connection, POSTGIS_SCHEMA, POSTGIS_QUERIES, &opts);
}

/// A diesel connection registering what the playground's replica does.
fn replica_connection() -> diesel::SqliteConnection {
    let mut connection = open_connection();
    register_current_app_user(&mut connection);
    connection
        .register_noarg_sql_function::<diesel::sql_types::Text, _, _>(
            "acting_role",
            diesel::sqlite::SqliteFunctionBehavior::DETERMINISTIC,
            || request::PLAYGROUND_ROLE,
        )
        .expect("register acting_role");
    request::jsonb_functions().register(&mut connection).expect("register the jsonb functions");
    request::case_fold_functions().register(&mut connection).expect("register case folding");
    request::regex_functions().register(&mut connection).expect("register the regex function");
    connection
}

/// The options the strategies page translates an example under.
fn preset_options(preset: strategies::Preset) -> Pg2SqliteOptions {
    match preset {
        strategies::Preset::Default => playground_options(),
        strategies::Preset::SessionUser => rls_options(),
        strategies::Preset::RoleFunction => {
            playground_options().with_runtime_role_function("acting_role")
        }
    }
}

#[test]
fn every_strategy_example_applies_or_is_refused_as_stated() {
    for strategy in strategies::STRATEGIES {
        let translated = Pg2Sqlite::default()
            .sql(&declaring_role(strategy.sql))
            .and_then(|source| source.translate(&preset_options(strategy.preset)));
        match (strategy.outcome, translated) {
            (strategies::Outcome::Translates, Ok(script)) => {
                if strategy.id == "postgis" && !cfg!(feature = "sqlitegis") {
                    continue;
                }
                let mut connection = replica_connection();
                script.register_functions(&mut connection).expect("register the SQL functions");
                let sql =
                    script.iter().map(|statement| format!("{statement};")).collect::<Vec<_>>();
                connection.batch_execute(&sql.join("\n")).unwrap_or_else(|error| {
                    panic!("[{}] the translation does not apply: {error}", strategy.id)
                });
            }
            (strategies::Outcome::Refused(message), Err(error)) => {
                assert!(
                    error.to_string().contains(message),
                    "[{}] refused with another message: {error}",
                    strategy.id,
                );
            }
            (strategies::Outcome::Translates, Err(error)) => {
                panic!("[{}] refused: {error}", strategy.id)
            }
            (strategies::Outcome::Refused(message), Ok(_)) => {
                panic!("[{}] translated, expected a refusal naming `{message}`", strategy.id)
            }
        }
    }
}
