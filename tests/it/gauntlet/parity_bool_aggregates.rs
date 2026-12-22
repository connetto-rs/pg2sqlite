//! Parity for `bool_or`, `bool_and` and `every`, over teams whose uses are all
//! true, mixed, all false, all `NULL`, true beside `NULL`, and absent.
//!
//! The probes are raw `sql_query` because the SQLite side runs the
//! translator's output text, and the aggregates, `FILTER` and `OVER` have no
//! typed form. The seed and the reads of stored rows are typed.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use super::harness::execute_ddl;
use crate::helpers::{catalogs::BothCatalogs, establish_connection, postgres as postgres_harness};

mod schema {
    diesel::table! {
        teams (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        uses (id) {
            id -> Integer,
            team -> Integer,
            flag -> Nullable<Bool>,
        }
    }
}

use schema::{teams, uses};

const SCHEMA: &str = "
CREATE TABLE teams (id INTEGER PRIMARY KEY);
CREATE TABLE uses (id INTEGER PRIMARY KEY, team INTEGER NOT NULL, flag BOOLEAN);
CREATE TABLE claims (id INTEGER PRIMARY KEY, team INTEGER NOT NULL);
CREATE TABLE marks (id INTEGER PRIMARY KEY, team INTEGER NOT NULL);

CREATE VIEW team_flags AS
    SELECT team.id, bool_or(member.flag) AS any_flag, bool_and(member.flag) AS all_flag,
        every(member.flag) AS every_flag
    FROM teams team LEFT JOIN uses member ON member.team = team.id
    GROUP BY team.id;

CREATE FUNCTION team_any(checked INTEGER) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    SELECT bool_or(flag) FROM uses WHERE team = checked
$$;

CREATE FUNCTION check_claim() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    any_flag BOOLEAN;
    last_use INTEGER;
BEGIN
    SELECT max(member.id) FILTER (WHERE member.flag IS NOT NULL), bool_or(member.flag)
        INTO last_use, any_flag FROM uses member WHERE member.team = NEW.team;
    IF any_flag THEN
        RAISE EXCEPTION 'team % has flagged use %', NEW.team, last_use USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER claims_check BEFORE INSERT ON claims
    FOR EACH ROW EXECUTE FUNCTION check_claim();

CREATE FUNCTION require_unanimous(checked INTEGER) RETURNS VOID LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        WITH per AS (
            SELECT member.team, bool_or(member.flag) AS any_flag, bool_and(member.flag) AS all_flag
            FROM uses member WHERE member.team = checked
            GROUP BY member.team
        )
        SELECT 1 FROM per WHERE per.any_flag AND NOT per.all_flag
    ) THEN
        RAISE EXCEPTION 'team % is split', checked USING ERRCODE = 'check_violation';
    END IF;
END $$;
CREATE FUNCTION check_mark() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    PERFORM require_unanimous(NEW.team);
    RETURN NEW;
END $$;
CREATE TRIGGER marks_check BEFORE INSERT ON marks
    FOR EACH ROW EXECUTE FUNCTION check_mark();
";

/// Team 1 all true, 2 mixed with a `NULL`, 3 all false, 4 all `NULL`, 5 with
/// no uses, 6 true beside a `NULL`.
const TEAMS: [i32; 6] = [1, 2, 3, 4, 5, 6];

const USES: [(i32, i32, Option<bool>); 11] = [
    (1, 1, Some(true)),
    (2, 1, Some(true)),
    (3, 2, Some(true)),
    (4, 2, Some(false)),
    (5, 2, None),
    (6, 3, Some(false)),
    (7, 3, Some(false)),
    (8, 4, None),
    (9, 4, None),
    (10, 6, None),
    (11, 6, Some(true)),
];

/// Seeds [`TEAMS`] and [`USES`] through the typed schema both engines share.
macro_rules! seed {
    ($connection:expr) => {{
        diesel::insert_into(teams::table)
            .values(TEAMS.map(|id| teams::id.eq(id)).to_vec())
            .execute($connection)
            .expect("seed teams");
        diesel::insert_into(uses::table)
            .values(
                USES.map(|(id, team, flag)| {
                    (uses::id.eq(id), uses::team.eq(team), uses::flag.eq(flag))
                })
                .to_vec(),
            )
            .execute($connection)
            .expect("seed uses");
    }};
}

/// Both engines with [`SCHEMA`] applied and seeded.
fn engines() -> (postgres_harness::ServerDatabase, SqliteConnection) {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("PostgreSQL takes the schema");
    seed!(postgres.connection());

    let translated = BothCatalogs::default()
        .sql(SCHEMA)
        .expect("parse schema")
        .translate(&Pg2SqliteOptions::default())
        .expect("translate schema");
    let mut sqlite = establish_connection();
    translated.register_functions(&mut sqlite).expect("register schema helper functions");
    let translated = translated.into_vec();
    execute_ddl(&mut sqlite, &translated);
    seed!(&mut sqlite);
    (postgres, sqlite)
}

/// The SQLite script for `probe`, with [`SCHEMA`] in scope.
fn translated_probe(probe: &str) -> pg2sqlite::script::Script {
    BothCatalogs::default()
        .sql(SCHEMA)
        .expect("parse schema")
        .sql(probe)
        .expect("parse probe")
        .translate(&Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("{probe} does not translate: {error}"))
}

#[derive(QueryableByName)]
struct PostgresFlag {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Bool>)]
    flag: Option<bool>,
}

/// Read as an integer, so a truthy value other than 1 cannot pass as true.
#[derive(QueryableByName)]
struct SqliteFlag {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
    flag: Option<i32>,
}

/// Probes over the aggregate calls themselves, answering `id` and a boolean
/// `flag`.
const CALL_PROBES: &[&str] = &[
    "SELECT 0 AS id, bool_or(flag) AS flag FROM uses WHERE team = 5",
    "SELECT 0 AS id, bool_and(flag) AS flag FROM uses WHERE team = 5",
    "SELECT 0 AS id, every(flag) AS flag FROM uses WHERE team = 5",
    "SELECT team AS id, bool_and(flag) FILTER (WHERE id <> 4) AS flag FROM uses GROUP BY team \
     ORDER BY team",
    "SELECT team AS id, bool_or(flag) FILTER (WHERE id <> 3) AS flag FROM uses GROUP BY team \
     ORDER BY team",
    "SELECT id, bool_or(flag) OVER (PARTITION BY team ORDER BY id) AS flag FROM uses ORDER BY id",
    "SELECT id, every(flag) OVER (PARTITION BY team ORDER BY id) AS flag FROM uses ORDER BY id",
    "SELECT id, bool_and(flag) FILTER (WHERE id <> 4) OVER (PARTITION BY team) AS flag FROM uses \
     ORDER BY id",
    "SELECT team AS id, bool_or(DISTINCT flag) AS flag FROM uses GROUP BY team ORDER BY team",
];

/// Probes reading the aggregates through a view, a computed or volatile
/// operand, `HAVING`, and a SQL helper.
const CONTEXT_PROBES: &[&str] = &[
    "SELECT id, any_flag AS flag FROM team_flags ORDER BY id",
    "SELECT id, all_flag AS flag FROM team_flags ORDER BY id",
    "SELECT id, every_flag AS flag FROM team_flags ORDER BY id",
    "SELECT team AS id, bool_and(id IN (1, 2, 4, 6)) AS flag FROM uses GROUP BY team ORDER BY team",
    "SELECT team AS id, bool_and(random() < 2) AS flag FROM uses GROUP BY team ORDER BY team",
    "SELECT team AS id, NOT bool_and(flag) AS flag FROM uses GROUP BY team HAVING bool_or(flag) \
     ORDER BY team",
    "SELECT id, team_any(id) AS flag FROM teams ORDER BY id",
];

/// The rows `sql` answers on PostgreSQL.
fn postgres_flags(postgres: &mut PgConnection, sql: &str) -> Vec<(i32, Option<bool>)> {
    diesel::sql_query(sql)
        .load::<PostgresFlag>(postgres)
        .unwrap_or_else(|error| panic!("PostgreSQL refused {sql}: {error}"))
        .into_iter()
        .map(|row| (row.id, row.flag))
        .collect()
}

#[test]
fn boolean_aggregates_answer_as_postgresql_does() {
    let (mut postgres, mut sqlite) = engines();
    for probe in CALL_PROBES.iter().chain(CONTEXT_PROBES) {
        let source = postgres_flags(postgres.connection(), probe);
        let translated = translated_probe(probe);
        translated.register_functions(&mut sqlite).expect("register probe helper functions");
        let translated = translated.iter().last().expect("a translated probe").to_string();
        let counterpart: Vec<(i32, Option<bool>)> = diesel::sql_query(&translated)
            .load::<SqliteFlag>(&mut sqlite)
            .unwrap_or_else(|error| panic!("SQLite refused {translated}: {error}"))
            .into_iter()
            .map(|row| {
                let flag = row.flag.map(|value| {
                    match value {
                        0 => false,
                        1 => true,
                        other => panic!("{translated} answered {other} for a boolean"),
                    }
                });
                (row.id, flag)
            })
            .collect();
        assert_eq!(counterpart, source, "{probe}\ntranslated: {translated}");
    }
}

/// The lowering reads back as the PostgreSQL aggregate, since PostgreSQL has
/// no `max` or `min` over a boolean.
#[test]
fn boolean_aggregate_lowering_reverses_to_the_aggregate() {
    let mut postgres = postgres_harness::fresh_database();
    postgres_harness::apply(postgres.connection(), SCHEMA).expect("PostgreSQL takes the schema");
    seed!(postgres.connection());
    let schema = Pg2Sqlite::default().sql(SCHEMA).unwrap().build_schema().unwrap();
    for probe in CALL_PROBES {
        let translated = translated_probe(probe);
        let translated = translated.iter().last().expect("a translated probe").to_string();
        let reversed = Pg2Sqlite::default()
            .reverse_sql(&translated, &schema, &Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{translated} does not reverse: {error}"))
            .last()
            .expect("a reversed probe")
            .to_string();
        assert_eq!(
            postgres_flags(postgres.connection(), &reversed),
            postgres_flags(postgres.connection(), probe),
            "{probe}\ntranslated: {translated}\nreversed: {reversed}"
        );
    }
}
